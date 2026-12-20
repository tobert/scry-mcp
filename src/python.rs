use crate::error::ScryError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule};
use std::ffi::CString;
use std::sync::{Arc, Mutex};

#[pyclass]
struct SvgCallback {
    inner: Arc<Mutex<Option<String>>>,
}

#[pymethods]
impl SvgCallback {
    fn __call__(&self, content: String) -> PyResult<()> {
        *self.inner.lock().unwrap() = Some(content);
        Ok(())
    }
}

pub struct ExecResult {
    pub svg_content: Option<String>,
    pub stdout: String,
}

/// Builtins that are removed from the sandbox. These provide escape routes
/// out of the restricted environment (filesystem access, dynamic imports,
/// code generation).
const BLOCKED_BUILTINS: &[&str] = &[
    "__import__", // dynamic imports bypass sys.modules blocklist
    "open",       // direct filesystem access
    "exec",       // arbitrary code execution from strings
    "eval",       // arbitrary expression evaluation
    "compile",    // compile strings to code objects
    "input",      // reads from stdin (blocks MCP transport)
    "breakpoint", // drops into debugger (blocks)
];

/// Modules blocked by setting to None in sys.modules.
/// This prevents `from X import Y` patterns. Combined with __import__
/// removal, this closes the standard import paths.
const BLOCKED_MODULES: &[&str] = &[
    "os",
    "subprocess",
    "socket",
    "shutil",
    "pathlib",
    "importlib",
    "ctypes",
    "_ctypes",
    "multiprocessing",
    "signal",
    "threading",
    "tempfile",
    "webbrowser",
    "http",
    "urllib",
    "ftplib",
    "smtplib",
    "poplib",
    "imaplib",
    "xmlrpc",
    "code",
    "codeop",
    "pty",
    "pipes",
    "resource",
];

/// Create a new Python namespace for a board with safe stdlib imports and sandbox.
pub fn create_namespace(py: Python<'_>, width: u32, height: u32) -> PyResult<Py<PyDict>> {
    let globals = PyDict::new(py);

    // Create a sanitized builtins dict (not the module itself)
    let builtins_module = PyModule::import(py, "builtins")?;
    let builtins_dict: Bound<'_, PyDict> = builtins_module.getattr("__dict__")?.cast_into()?;
    let safe_builtins = builtins_dict.copy()?;

    // Remove dangerous builtins
    for name in BLOCKED_BUILTINS {
        let _ = safe_builtins.del_item(*name); // ignore if missing
    }

    globals.set_item("__builtins__", safe_builtins)?;

    // Pre-import safe stdlib modules
    let safe_modules = [
        "math",
        "random",
        "json",
        "re",
        "textwrap",
        "itertools",
        "functools",
        "collections",
        "colorsys",
        "hashlib",
        "string",
        "dataclasses",
    ];
    for module_name in &safe_modules {
        match PyModule::import(py, *module_name) {
            Ok(m) => {
                globals.set_item(*module_name, m)?;
            }
            Err(e) => {
                tracing::warn!("Failed to import {module_name}: {e}");
            }
        }
    }

    // Set canvas dimensions
    globals.set_item("WIDTH", width)?;
    globals.set_item("HEIGHT", height)?;

    // Block dangerous modules in sys.modules
    let sys = PyModule::import(py, "sys")?;
    let sys_modules = sys.getattr("modules")?;
    for module_name in BLOCKED_MODULES {
        sys_modules.set_item(*module_name, py.None())?;
    }

    Ok(globals.into())
}

/// Execute Python code in a board's namespace, capturing SVG output and stdout.
pub fn execute_python(
    py: Python<'_>,
    namespace: &Py<PyDict>,
    code: &str,
    width: u32,
    height: u32,
) -> Result<ExecResult, ScryError> {
    let globals = namespace.bind(py);

    // Update dimensions in case they changed
    globals.set_item("WIDTH", width).map_err(ScryError::from)?;
    globals
        .set_item("HEIGHT", height)
        .map_err(ScryError::from)?;

    // Create SVG callback
    let svg_storage: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let callback = Py::new(
        py,
        SvgCallback {
            inner: Arc::clone(&svg_storage),
        },
    )
    .map_err(ScryError::from)?;
    globals.set_item("svg", callback).map_err(ScryError::from)?;

    // Redirect stdout to capture prints
    let io_module = PyModule::import(py, "io").map_err(ScryError::from)?;
    let string_io = io_module.getattr("StringIO").map_err(ScryError::from)?;
    let captured_out = string_io.call0().map_err(ScryError::from)?;
    let sys = PyModule::import(py, "sys").map_err(ScryError::from)?;
    let old_stdout = sys.getattr("stdout").map_err(ScryError::from)?;
    sys.setattr("stdout", &captured_out)
        .map_err(ScryError::from)?;

    // Convert code to CString for py.run
    let c_code = CString::new(code)
        .map_err(|e| ScryError::Python(format!("Code contains null byte: {e}")))?;

    // Execute user code
    let exec_result = py.run(&c_code, Some(globals), None);

    // Restore stdout
    let _ = sys.setattr("stdout", old_stdout);

    // Capture stdout content
    let stdout: String = captured_out
        .call_method0("getvalue")
        .and_then(|v| v.extract())
        .unwrap_or_default();

    // Check execution result
    match exec_result {
        Ok(()) => {
            let svg_content = svg_storage.lock().unwrap().take();
            Ok(ExecResult {
                svg_content,
                stdout,
            })
        }
        Err(py_err) => {
            // Format the traceback for the model to see: frames with line
            // numbers, then `ExcType: message`, like Python itself prints.
            let traceback = format_traceback(py, &py_err);
            let mut msg = String::new();
            if !stdout.is_empty() {
                msg.push_str("--- stdout ---\n");
                msg.push_str(&stdout);
                msg.push_str("\n--- error ---\n");
            }
            msg.push_str(&traceback);
            Err(ScryError::Python(msg))
        }
    }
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

/// Run Python code in a blocking context, suitable for calling from async code.
pub async fn run_python(
    namespace: Py<PyDict>,
    code: String,
    width: u32,
    height: u32,
) -> Result<(ExecResult, Py<PyDict>), ScryError> {
    tokio::task::spawn_blocking(move || {
        Python::attach(|py| {
            let result = execute_python(py, &namespace, &code, width, height)?;
            Ok((result, namespace))
        })
    })
    .await
    .map_err(|e| ScryError::Python(format!("Task join error: {e}")))?
}

/// Create a new namespace in a blocking context.
pub async fn create_namespace_async(width: u32, height: u32) -> Result<Py<PyDict>, ScryError> {
    tokio::task::spawn_blocking(move || {
        Python::attach(|py| create_namespace(py, width, height).map_err(ScryError::from))
    })
    .await
    .map_err(|e| ScryError::Python(format!("Task join error: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interpreter is process-global and `execute_python` swaps the
    /// process-global `sys.stdout`, so tests executing Python on parallel
    /// threads can steal each other's output. Every test here runs through
    /// [`with_py`], which holds this lock. Phase 1 (worker processes) removes
    /// the shared interpreter and this lock.
    static PY_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Serialize on [`PY_TEST_LOCK`], then attach to the interpreter. The
    /// lock is taken before the GIL so a waiter never holds the GIL.
    fn with_py<R>(f: impl FnOnce(Python<'_>) -> R) -> R {
        // A failed test poisons the lock; the next test still needs it.
        let _guard = PY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Python::attach(f)
    }

    #[test]
    fn test_sandbox_blocks_import() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "import os", 800, 600);
            assert!(result.is_err(), "import os should fail in sandbox");
        });
    }

    #[test]
    fn test_sandbox_blocks_dunder_import() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "__import__('os')", 800, 600);
            assert!(result.is_err(), "__import__ should not be available");
        });
    }

    #[test]
    fn test_sandbox_blocks_open() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "open('/etc/passwd')", 800, 600);
            assert!(result.is_err(), "open() should not be available");
        });
    }

    #[test]
    fn test_sandbox_blocks_exec() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "exec('x = 1')", 800, 600);
            assert!(result.is_err(), "exec() should not be available");
        });
    }

    #[test]
    fn test_sandbox_blocks_eval() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "eval('1+1')", 800, 600);
            assert!(result.is_err(), "eval() should not be available");
        });
    }

    #[test]
    fn test_sandbox_blocks_subprocess() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "import subprocess", 800, 600);
            assert!(result.is_err(), "import subprocess should fail");
        });
    }

    #[test]
    fn test_safe_modules_available() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "x = math.sqrt(16)\nprint(x)", 800, 600);
            assert!(
                result.is_ok(),
                "math should be available: {:?}",
                result.err()
            );
            let r = result.unwrap();
            assert!(
                r.stdout.contains("4.0"),
                "should print 4.0, got: {}",
                r.stdout
            );
        });
    }

    #[test]
    fn test_svg_callback() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "svg('<svg></svg>')", 800, 600).unwrap();
            assert_eq!(result.svg_content, Some("<svg></svg>".to_string()));
        });
    }

    #[test]
    fn test_namespace_persistence() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            execute_python(py, &ns, "counter = 1", 800, 600).unwrap();
            let result = execute_python(py, &ns, "counter += 1\nprint(counter)", 800, 600).unwrap();
            assert!(
                result.stdout.contains('2'),
                "counter should be 2, got: {}",
                result.stdout
            );
        });
    }

    #[test]
    fn test_stdout_capture() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let result = execute_python(py, &ns, "print('hello world')", 800, 600).unwrap();
            assert_eq!(result.stdout.trim(), "hello world");
        });
    }

    #[test]
    fn test_error_includes_traceback_with_line_numbers() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let code = "def boom():\n    raise ValueError('nope')\n\nboom()\n";
            let err = execute_python(py, &ns, code, 800, 600)
                .err()
                .expect("raising code should fail")
                .to_string();
            assert!(err.contains("Traceback (most recent call last):"), "{err}");
            assert!(err.contains("line 2, in boom"), "{err}");
            assert!(err.trim_end().ends_with("ValueError: nope"), "{err}");
        });
    }

    #[test]
    fn test_error_keeps_stdout_before_traceback() {
        with_py(|py| {
            let ns = create_namespace(py, 800, 600).unwrap();
            let err = execute_python(py, &ns, "print('before')\n1/0", 800, 600)
                .err()
                .expect("division by zero should fail")
                .to_string();
            let out = err.find("before").expect("stdout kept");
            let tb = err.find("Traceback").expect("traceback present");
            assert!(out < tb, "stdout precedes traceback: {err}");
            assert!(err.contains("ZeroDivisionError"), "{err}");
        });
    }
}
