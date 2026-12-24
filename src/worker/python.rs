//! The worker's Python side: interpreter setup, the notebook namespace,
//! the advisory sandbox, and running one cell.
//!
//! Everything here runs on the worker's main thread, the thread that
//! initialized Python, so SIGINT is delivered to running user code as
//! `KeyboardInterrupt`.

use super::signals;
use crate::exec::SANDBOX_BLOCKED_BUILTINS;
use crate::exec::protocol::{CellError, CellResult, DisplayItem, DisplayKind, MimeData};
use crate::inspect;
use pyo3::exceptions::{PyKeyboardInterrupt, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyModule, PyString, PyTuple};
use std::ffi::CString;

/// The worker's Python helpers (display, svg, the sandbox, running a
/// cell): see `support.py`. Compiled into a private module that cells
/// can't import.
const SUPPORT_PY: &str = include_str!("support.py");

/// How a notebook's namespace is set up (from the `Init` message).
pub struct Setup<'a> {
    pub sandbox: bool,
    pub preload: &'a [(String, Option<String>)],
    /// The import allowlist under the sandbox; `None` only without it.
    pub allow: Option<&'a [String]>,
    pub prelude: Option<&'a (String, String)>,
    pub loadout: &'a str,
    /// `(name, text)` for `scry.guide`.
    pub guides: &'a [(String, String)],
}

pub struct Notebook {
    globals: Py<PyDict>,
    support: Py<PyModule>,
}

/// `scry.measure`: (width, height, ascent). The first call in a worker loads
/// the system's fonts.
#[pyfunction]
fn _measure(
    py: Python<'_>,
    text: &str,
    size: f32,
    font: &str,
    weight: &str,
) -> PyResult<(f32, f32, f32)> {
    let m = py
        .detach(|| inspect::measure(text, size, font, weight))
        .map_err(PyValueError::new_err)?;
    Ok((m.width, m.height, m.ascent))
}

/// `scry.inspect`: one dict per drawn element.
#[pyfunction]
fn _inspect<'py>(py: Python<'py>, markup: &str) -> PyResult<Vec<Bound<'py, PyDict>>> {
    py.detach(|| inspect::inspect(markup))
        .map_err(|e| PyValueError::new_err(e.to_string()))?
        .into_iter()
        .map(|item| {
            let d = PyDict::new(py);
            d.set_item("kind", item.kind)?;
            if !item.id.is_empty() {
                d.set_item("id", item.id)?;
            }
            if let Some(text) = item.text {
                d.set_item("text", text)?;
            }
            // As f64s rounded again: f32's 0.1 is 0.10000000149 in Python.
            for (key, v) in [
                ("x", item.x),
                ("y", item.y),
                ("width", item.width),
                ("height", item.height),
            ] {
                d.set_item(key, (f64::from(v) * 100.0).round() / 100.0)?;
            }
            Ok(d)
        })
        .collect()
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

/// Build the notebook namespace: builtins (sandboxed or not), the
/// helpers, the loadout's preloads, then its prelude. Errors are the text
/// for the server (the worker stops).
pub fn create_notebook(py: Python<'_>, setup: &Setup<'_>) -> Result<Notebook, String> {
    let fail = |what: &str, e: PyErr| format!("{what}: {}", format_traceback(py, &e));
    let code = CString::new(SUPPORT_PY).expect("support.py has no NUL bytes");
    let support = PyModule::from_code(py, &code, c"scry_support.py", c"scry_support")
        .map_err(|e| fail("loading scry's support module", e))?;
    support
        .add_function(wrap_pyfunction!(_measure, &support).map_err(|e| fail("adding measure", e))?)
        .and_then(|()| support.add_function(wrap_pyfunction!(_inspect, &support)?))
        .map_err(|e| fail("adding scry's drawing functions", e))?;
    support
        .getattr("set_guides")
        .and_then(|f| f.call1((setup.loadout, setup.guides.to_vec())))
        .map_err(|e| fail("adding scry's guides", e))?;
    let globals = PyDict::new(py);
    let builtins = match (setup.sandbox, setup.allow) {
        (true, Some(allow)) => support
            .getattr("make_sandbox_builtins")
            .and_then(|f| {
                f.call1((
                    PyList::new(py, allow)?,
                    PyList::new(py, SANDBOX_BLOCKED_BUILTINS)?,
                ))
            })
            .map_err(|e| fail("building the sandbox", e))?,
        (true, None) => {
            // The server refuses this before spawning; never run open
            // imports under the sandbox.
            return Err("unrestricted imports were requested with the sandbox on".into());
        }
        (false, _) => py
            .import("builtins")
            .map_err(|e| fail("importing builtins", e))?
            .into_any(),
    };
    globals
        .set_item("__builtins__", &builtins)
        .and_then(|()| globals.set_item("__name__", "__main__"))
        .and_then(|()| {
            support
                .getattr("bind_helpers")?
                .call1((&globals,))
                .map(drop)
        })
        .map_err(|e| fail("setting up the namespace", e))?;
    let specs = PyList::empty(py);
    for (module, alias) in setup.preload {
        specs
            .append((module, alias.as_deref()))
            .map_err(|e| fail("building the preload list", e))?;
    }
    // The namespace's builtins are the sandbox: nothing the loadout runs
    // may replace them (the server refuses such preloads too; this is the
    // check on what was actually bound).
    let builtins_kept = |after: &str| -> Result<(), String> {
        let now = globals
            .get_item("__builtins__")
            .map_err(|e| fail("checking the namespace's builtins", e))?;
        match now {
            Some(b) if b.is(&builtins) => Ok(()),
            _ if !setup.sandbox => Ok(()),
            _ => Err(format!(
                "the loadout's {after} replaced the namespace's __builtins__, which would turn \
                 the sandbox off; refusing to start it"
            )),
        }
    };
    support
        .getattr("preload")
        .and_then(|f| f.call1((&globals, specs)))
        .map_err(|e| fail("preloading the loadout's modules", e))?;
    builtins_kept("preload")?;
    if let Some((label, code)) = setup.prelude {
        let error = support
            .getattr("run_prelude")
            .and_then(|f| f.call1((code, &globals, label)))
            .map_err(|e| fail("running the loadout's prelude", e))?;
        if !error.is_none() {
            let tb: String = error.extract().unwrap_or_else(|e: PyErr| e.to_string());
            return Err(format!("the loadout's prelude {label} failed:\n{tb}"));
        }
        builtins_kept(&format!("prelude {label}"))?;
    }
    flush_python_streams(py);
    Ok(Notebook {
        globals: globals.unbind(),
        support: support.unbind(),
    })
}

/// Run one cell. Output goes to fds 1/2 (the capture pipes); the caller
/// syncs the capture afterwards.
pub fn run_cell(
    py: Python<'_>,
    nb: &Notebook,
    id: u64,
    label: &str,
    code: &str,
    vars: &serde_json::Map<String, serde_json::Value>,
) -> CellResult {
    let globals = nb.globals.bind(py);
    let support = nb.support.bind(py);
    let filename = format!("<cell {label}>");

    let result: PyResult<Option<CellError>> = support
        .getattr("begin_cell")
        .and_then(|f| f.call0())
        .and_then(|_| support.getattr("bind_helpers")?.call1((globals,)))
        .and_then(|_| set_vars(py, globals, vars))
        .and_then(|()| {
            let run = support.getattr("run_cell")?;
            signals::begin_cell(id);
            let ran = run.call1((code, globals, &filename));
            signals::end_cell();
            let ran = ran?;
            if ran.is_none() {
                return Ok(None);
            }
            let (traceback, keyboard_interrupt): (String, bool) = ran.extract()?;
            Ok(Some(CellError {
                traceback,
                keyboard_interrupt,
            }))
        });
    // An interrupt that tripped as the cell was finishing belongs to this
    // cell; don't let it fire in our cleanup or the next cell.
    if let Err(e) = py.check_signals() {
        tracing::debug!("discarded an interrupt that arrived as the cell ended: {e}");
    }

    // Build the whole result before the final flush: formatting an exception
    // runs its __str__, and dropping it can run finalizers, and either can
    // print. That output is this cell's.
    let error = match result {
        Ok(error) => error,
        // Raised outside the cell's own code (an interrupt landing in the
        // helpers, a broken helper).
        Err(err) => {
            let error = CellError {
                keyboard_interrupt: err.is_instance_of::<PyKeyboardInterrupt>(py),
                traceback: format_traceback(py, &err),
            };
            drop(err);
            Some(error)
        }
    };
    let (outputs, notices, svg) = match collect_outputs(support) {
        Ok(collected) => collected,
        Err(e) => (
            Vec::new(),
            vec![format!(
                "scry could not collect this cell's display outputs: {}",
                format_traceback(py, &e)
            )],
            None,
        ),
    };
    let svg = if error.is_none() { svg } else { None };
    flush_python_streams(py);
    CellResult {
        svg,
        error,
        outputs,
        notices,
    }
}

/// Take the running cell's outputs, notices and svg from the support module.
fn collect_outputs(
    support: &Bound<'_, PyModule>,
) -> PyResult<(Vec<DisplayItem>, Vec<String>, Option<String>)> {
    let collected = support.getattr("end_cell")?.call0()?;
    let collected = collected.cast::<PyTuple>()?;
    let mut outputs = Vec::new();
    for item in collected.get_item(0)?.try_iter()? {
        let item = item?;
        let (kind, data): (String, Bound<'_, PyDict>) = item.extract()?;
        let kind = match kind.as_str() {
            "result" => DisplayKind::Result,
            _ => DisplayKind::Display,
        };
        let mut mimes = Vec::new();
        for (mime, value) in data.iter() {
            let mime: String = mime.extract()?;
            if let Ok(b) = value.cast::<PyBytes>() {
                mimes.push(MimeData::bytes(&mime, b.as_bytes().to_vec()));
            } else if let Ok(t) = value.cast::<PyString>() {
                mimes.push(MimeData::text(&mime, t.to_cow()?.into_owned()));
            } else {
                return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                    "{mime} data is neither str nor bytes"
                )));
            }
        }
        outputs.push(DisplayItem { kind, data: mimes });
    }
    let notices: Vec<String> = collected.get_item(1)?.extract()?;
    let svg: Option<String> = collected.get_item(2)?.extract()?;
    Ok((outputs, notices, svg))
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
