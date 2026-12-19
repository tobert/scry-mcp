//! The worker's Python side: interpreter setup, the notebook namespace,
//! the advisory sandbox, and running one cell.
//!
//! Everything here runs on the worker's main thread, the thread that
//! initialized Python, so SIGINT is delivered to running user code as
//! `KeyboardInterrupt`.

use super::signals;
use crate::exec::protocol::{CellError, CellResult};
use crate::exec::{SAFE_MODULES, SANDBOX_BLOCKED_BUILTINS};
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyModule};
use std::ffi::CString;
use std::sync::{Arc, Mutex};

/// Helpers compiled into a private module (never visible to cells).
///
/// The sandbox works on the notebook namespace only: its `__builtins__` is
/// a copy of the builtins dict whose `__import__` checks the allowlist and
/// then delegates to the real importer. Library code keeps its own module
/// globals and the real builtins, so imports *inside* libraries are never
/// filtered, and nothing process-wide (like `sys.modules`) is touched.
const SUPPORT_PY: &std::ffi::CStr = cr#"
import builtins as _builtins

def make_sandbox_builtins(allowed, blocked):
    allowed = frozenset(allowed)
    allowed_list = ", ".join(sorted(allowed))
    real_import = _builtins.__import__

    def __import__(name, globals=None, locals=None, fromlist=(), level=0):
        if level != 0:
            raise ImportError("relative imports are not available in the scry sandbox")
        if name.partition(".")[0] not in allowed:
            raise ImportError(
                f"import of '{name}' is blocked by the scry sandbox. "
                f"Allowed modules: {allowed_list}. "
                "(The sandbox is advisory; the server operator can start scry with --no-sandbox.)",
                name=name,
            )
        return real_import(name, globals, locals, fromlist, level)

    def disabled(fname):
        def stub(*args, **kwargs):
            raise PermissionError(
                f"{fname}() is disabled by the scry sandbox. "
                "(The sandbox is advisory; the server operator can start scry with --no-sandbox.)"
            )
        stub.__name__ = fname
        return stub

    ns = dict(_builtins.__dict__)
    for fname in blocked:
        ns[fname] = disabled(fname)
    ns["__import__"] = __import__
    return ns
"#;

#[pyclass]
struct SvgCallback {
    inner: Arc<Mutex<Option<String>>>,
}

#[pymethods]
impl SvgCallback {
    fn __call__(&self, content: String) {
        *self.inner.lock().unwrap() = Some(content);
    }
}

pub struct Notebook {
    globals: Py<PyDict>,
    svg: Arc<Mutex<Option<String>>>,
    svg_callback: Py<SvgCallback>,
}

/// Process-wide interpreter setup, once, right after `Python::initialize`.
pub fn init_interpreter(py: Python<'_>) -> PyResult<()> {
    // Py_InitializeEx(0) installs no signal handlers; without this SIGINT
    // would kill the worker instead of raising KeyboardInterrupt. The C-level
    // handler is then replaced by ours (see `signals`), which trips this
    // Python-level handler only for the cell the interrupt was meant for.
    let signal = py.import("signal")?;
    signal.call_method1(
        "signal",
        (
            signal.getattr("SIGINT")?,
            signal.getattr("default_int_handler")?,
        ),
    )?;
    signals::install().map_err(|e| {
        pyo3::exceptions::PyOSError::new_err(format!("installing the SIGINT handler: {e}"))
    })?;
    // Line-buffer so output streams to the server as the cell runs and
    // survives a killed worker.
    let sys = py.import("sys")?;
    for stream in ["stdout", "stderr"] {
        let kwargs = PyDict::new(py);
        kwargs.set_item("line_buffering", true)?;
        sys.getattr(stream)?
            .call_method("reconfigure", (), Some(&kwargs))?;
    }
    Ok(())
}

pub fn create_notebook(py: Python<'_>, sandbox: bool) -> PyResult<Notebook> {
    let globals = PyDict::new(py);
    if sandbox {
        let support = PyModule::from_code(py, SUPPORT_PY, c"scry_support.py", c"scry_support")?;
        let builtins = support.getattr("make_sandbox_builtins")?.call1((
            PyList::new(py, SAFE_MODULES)?,
            PyList::new(py, SANDBOX_BLOCKED_BUILTINS)?,
        ))?;
        globals.set_item("__builtins__", builtins)?;
    } else {
        globals.set_item("__builtins__", py.import("builtins")?)?;
    }
    for name in SAFE_MODULES {
        // Stdlib; failing to import one means a broken Python install, which
        // should stop the worker rather than leave a half-built namespace.
        globals.set_item(*name, py.import(*name)?)?;
    }
    let svg = Arc::new(Mutex::new(None));
    let svg_callback = Py::new(py, SvgCallback { inner: svg.clone() })?;
    Ok(Notebook {
        globals: globals.unbind(),
        svg,
        svg_callback,
    })
}

/// Run one cell. Output goes to fds 1/2 (the capture pipes); the caller
/// syncs the capture afterwards.
pub fn run_cell(
    py: Python<'_>,
    nb: &Notebook,
    id: u64,
    code: &str,
    vars: &serde_json::Map<String, serde_json::Value>,
) -> CellResult {
    *nb.svg.lock().unwrap() = None;
    let globals = nb.globals.bind(py);

    // Re-bound every cell, so a cell that shadowed `svg` doesn't break the next.
    let result = globals
        .set_item("svg", nb.svg_callback.bind(py))
        .and_then(|()| set_vars(py, globals, vars))
        .and_then(|()| {
            let code = CString::new(code).map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("code contains a NUL byte: {e}"))
            })?;
            signals::begin_cell(id);
            let ran = py.run(&code, Some(globals), None);
            signals::end_cell();
            ran
        });
    // An interrupt that tripped as the cell was finishing belongs to this
    // cell; don't let it fire in our cleanup or the next cell.
    if let Err(e) = py.check_signals() {
        tracing::debug!("discarded an interrupt that arrived as the cell ended: {e}");
    }

    // Build the whole result before the final flush: formatting an exception
    // runs its __str__, and dropping it can run finalizers, and either can
    // print. That output is this cell's.
    let cell = match result {
        Ok(()) => CellResult {
            svg: nb.svg.lock().unwrap().take(),
            error: None,
        },
        Err(err) => {
            let error = CellError {
                keyboard_interrupt: err.is_instance_of::<PyKeyboardInterrupt>(py),
                traceback: format_traceback(py, &err),
            };
            drop(err);
            CellResult {
                svg: None,
                error: Some(error),
            }
        }
    };
    flush_python_streams(py);
    cell
}

fn set_vars(
    py: Python<'_>,
    globals: &Bound<'_, PyDict>,
    vars: &serde_json::Map<String, serde_json::Value>,
) -> PyResult<()> {
    if vars.is_empty() {
        return Ok(());
    }
    let loads = py.import("json")?.getattr("loads")?;
    for (name, value) in vars {
        globals.set_item(name, loads.call1((value.to_string(),))?)?;
    }
    Ok(())
}

/// Push Python's and C stdio's buffered output into the capture pipes.
fn flush_python_streams(py: Python<'_>) {
    match py.import("sys") {
        Ok(sys) => {
            for stream in ["stdout", "stderr"] {
                if let Err(e) = sys.getattr(stream).and_then(|s| s.call_method0("flush")) {
                    tracing::warn!("flushing sys.{stream} failed: {e}");
                }
            }
        }
        Err(e) => tracing::warn!("importing sys to flush output failed: {e}"),
    }
    // C extensions writing through stdio buffers (printf).
    unsafe { libc::fflush(std::ptr::null_mut()) };
}

/// Render a Python exception the way the interpreter would: the
/// `Traceback (most recent call last):` block (when there is one) followed by
/// `ExcType: message`. Formatting the traceback can itself fail; that failure
/// is reported alongside the original error rather than hidden.
fn format_traceback(py: Python<'_>, err: &PyErr) -> String {
    use pyo3::types::PyTracebackMethods;
    match err.traceback(py).map(|tb| tb.format()) {
        Some(Ok(frames)) => format!("{frames}{err}"),
        Some(Err(fmt_err)) => format!("{err}\n(traceback unavailable: {fmt_err})"),
        None => err.to_string(),
    }
}
