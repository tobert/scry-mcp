//! Python execution, behind the [`Executor`] interface.
//!
//! A *notebook* is a named, persistent Python namespace. The only
//! implementation, [`WorkerExecutor`], gives every notebook its own worker
//! process (`scry-mcp worker`), so interpreter state, `sys.modules`, stdout
//! and crashes are isolated by construction, and a runaway cell can always
//! be stopped: SIGINT first, then SIGKILL to the worker's process group.
//!
//! The server process never initializes Python itself.

#[cfg(test)]
pub(crate) mod hooks;
pub mod protocol;
mod spawner;
mod worker_executor;

pub use protocol::{DisplayItem, DisplayKind, MimeData};
pub use worker_executor::{REAP_TIMEOUT, WorkerConfig, WorkerExecutor};

use futures_core::future::BoxFuture;
use std::fmt;
use std::time::Duration;

/// Modules every notebook has preimported into its namespace, and (with the
/// sandbox on) the only modules `import` accepts.
pub const SAFE_MODULES: &[&str] = &[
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

/// Builtins the sandbox replaces with stubs that raise a clear error.
pub const SANDBOX_BLOCKED_BUILTINS: &[&str] =
    &["open", "exec", "eval", "compile", "input", "breakpoint"];

/// Refuse a preload binding the notebook runtime reserves: a dunder name
/// (`__builtins__` would replace the sandboxed builtins, `__name__` or
/// `__scry_post_cell__` would change how cells run). `alias` is the
/// `as` name; without one, `module`'s top-level package is bound.
pub fn check_preload_binding(module: &str, alias: Option<&str>) -> Result<(), String> {
    let binds = alias.unwrap_or_else(|| module.split('.').next().unwrap_or(module));
    if binds.len() > 4 && binds.starts_with("__") && binds.ends_with("__") {
        return Err(format!(
            "it binds {binds:?}, and dunder names are reserved for the notebook runtime \
             (binding __builtins__ would replace the sandboxed builtins)"
        ));
    }
    Ok(())
}

/// Resource limits a worker sets on itself before it starts Python.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rlimits {
    /// `RLIMIT_AS`, in bytes.
    pub address_space_bytes: Option<u64>,
    /// `RLIMIT_CPU`, in seconds (the kernel then sends SIGXCPU, which
    /// kills the worker).
    pub cpu_seconds: Option<u64>,
}

/// How to set up a notebook's namespace: the parts of a loadout a worker
/// needs (see [`crate::loadout`]). Fixed for the notebook's lifetime,
/// including restarts after its worker dies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotebookSpec {
    /// The loadout's name, for errors and the archive.
    pub loadout: String,
    /// `(module, alias)`: imported into the namespace in order before the
    /// first cell (`import module` binds its top-level package; `as alias`
    /// binds the module itself).
    pub preload: Vec<(String, Option<String>)>,
    /// With the sandbox on, the only top-level modules `import` accepts.
    /// `None`: unrestricted imports, refused while the sandbox is on.
    pub allow: Option<Vec<String>>,
    /// `(label, code)` run in the namespace after preloading, before the
    /// first cell, like a cell. The label names it in tracebacks.
    pub prelude: Option<(String, String)>,
    /// `(name, text)`: what `scry.guide(name)` shows. `scry.guide()` shows
    /// the one named after the loadout.
    pub guides: Vec<(String, String)>,
    /// Set in the worker's environment (before Python starts).
    pub env: Vec<(String, String)>,
    pub rlimits: Rlimits,
}

impl NotebookSpec {
    /// The classic whiteboard environment: [`SAFE_MODULES`] preloaded and
    /// (with the sandbox on) the only modules `import` accepts. The `svg`
    /// loadout is exactly this.
    pub fn stdlib() -> Self {
        let mut allow: Vec<String> = SAFE_MODULES.iter().map(|m| m.to_string()).collect();
        allow.sort();
        Self {
            loadout: "svg".into(),
            preload: SAFE_MODULES.iter().map(|m| (m.to_string(), None)).collect(),
            allow: Some(allow),
            prelude: None,
            guides: Vec::new(),
            env: Vec::new(),
            rlimits: Rlimits::default(),
        }
    }
}

/// One cell to execute.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub code: String,
    /// Set in the namespace (as Python objects) before the cell runs.
    pub globals: serde_json::Map<String, serde_json::Value>,
    /// After this long the cell is interrupted (SIGINT); if it doesn't stop
    /// within the executor's grace period the worker is killed.
    pub timeout: Duration,
    /// Names the cell in tracebacks (`<cell nb#3>`).
    pub label: String,
}

impl RunRequest {
    pub fn new(code: impl Into<String>, timeout: Duration) -> Self {
        Self {
            code: code.into(),
            globals: serde_json::Map::new(),
            timeout,
            label: "cell".into(),
        }
    }

    /// Name the cell in tracebacks: `<cell {label}>`.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn with_global(mut self, name: &str, value: impl Into<serde_json::Value>) -> Self {
        self.globals.insert(name.to_string(), value.into());
        self
    }
}

/// What a cell wrote to one stream. Output beyond the executor's per-stream
/// cap is dropped and counted, never silently.
#[derive(Debug, Clone, Default)]
pub struct Captured {
    /// The kept bytes, decoded as UTF-8 (invalid sequences replaced).
    pub text: String,
    /// Bytes dropped after the cap.
    pub truncated_bytes: u64,
}

impl Captured {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.truncated_bytes == 0
    }

    /// The text plus a note about truncation, for showing to a model.
    pub fn render(&self) -> String {
        if self.truncated_bytes == 0 {
            self.text.clone()
        } else {
            format!(
                "{}\n[... {} more bytes truncated]",
                self.text, self.truncated_bytes
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterruptCause {
    /// The run exceeded its timeout.
    Deadline(Duration),
    /// [`Executor::interrupt`] was called.
    Request,
    /// The caller dropped the [`Executor::run`] future (e.g. the client
    /// cancelled the request).
    Cancelled,
    /// [`Executor::shutdown`] was called.
    Shutdown,
}

impl InterruptCause {
    /// "the cell exceeded the 30s deadline", for messages.
    pub fn describe(&self) -> String {
        match self {
            InterruptCause::Deadline(t) => {
                format!("the cell exceeded the {}s deadline", t.as_secs_f64())
            }
            InterruptCause::Request => "an interrupt was requested".into(),
            InterruptCause::Cancelled => "the call was cancelled".into(),
            InterruptCause::Shutdown => "the server is shutting down".into(),
        }
    }
}

/// How a cell ended.
#[derive(Debug, Clone)]
pub enum Outcome {
    Ok,
    /// The cell raised. The notebook is alive.
    Error {
        traceback: String,
    },
    /// The cell was sent SIGINT and then finished within the grace period.
    /// The notebook is alive and keeps its state. `traceback` is the
    /// `KeyboardInterrupt` (or whatever the cell raised instead); `None` if
    /// the cell swallowed it and returned. Any `svg()` output is discarded.
    Interrupted {
        cause: InterruptCause,
        traceback: Option<String>,
    },
    /// The cell was sent SIGINT and didn't finish within the grace period,
    /// so the worker and its process group were SIGKILLed. The notebook is
    /// dead; its state is lost.
    Killed {
        cause: InterruptCause,
        grace: Duration,
        /// Whether the whole cell reached the worker. `false`: the worker
        /// had stopped reading its channel, so the cell never started (and
        /// did not "ignore" SIGINT).
        delivered: bool,
    },
    /// The worker exited on its own (`os._exit`, a segfault, the OOM killer)
    /// during the cell or just before it was delivered. The notebook is
    /// dead; its state is lost.
    Crashed {
        status: String,
    },
}

impl Outcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, Outcome::Ok)
    }

    /// The notebook's worker is gone and the next run will start fresh.
    pub fn notebook_died(&self) -> bool {
        matches!(self, Outcome::Killed { .. } | Outcome::Crashed { .. })
    }
}

/// A notebook's current Python namespace (interpreter), as the executor
/// knows it. This is persistent executor state, not part of any one run's
/// result: a caller that never saw a run's result (a cancelled call) can
/// still learn, on its next call, that the namespace changed and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace {
    /// Unique among every namespace started in this process, by any
    /// notebook: a new one each time a notebook is created or its dead
    /// worker is replaced.
    pub id: u64,
    /// Why this namespace replaced a dead worker's. `None` if the
    /// notebook was created with it.
    pub restart_reason: Option<String>,
    /// [`RunRequest::label`] of the first cell delivered to it (at least
    /// in part), if any has been: that cell, and every one after it, ran
    /// here.
    pub first_cell: Option<String>,
}

/// This run had to start a fresh worker because the previous one died.
#[derive(Debug, Clone)]
pub struct Restart {
    /// Why the previous worker died.
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct RunOutput {
    pub outcome: Outcome,
    pub stdout: Captured,
    pub stderr: Captured,
    /// The SVG passed to `svg()`; only set when the outcome is [`Outcome::Ok`].
    pub svg: Option<String>,
    /// What the cell displayed (`display()`, its last expression, the
    /// loadout's post-cell hook), in order. Kept for errors and interrupts
    /// too: it was shown before things went wrong.
    pub outputs: Vec<DisplayItem>,
    /// Things the worker wants the model to know (a `_repr_*_` method that
    /// raised, outputs dropped over a limit, a failing post-cell hook).
    pub notices: Vec<String>,
    /// Set when this run started a new interpreter for a dead notebook: all
    /// state from earlier runs is gone.
    pub restarted: Option<Restart>,
    pub elapsed: Duration,
}

#[derive(Debug, Clone)]
pub enum ExecError {
    /// Creating another notebook would exceed the worker cap.
    LimitReached {
        notebook: String,
        max: usize,
        existing: Vec<String>,
    },
    AlreadyExists(String),
    NoSuchNotebook(String),
    /// The request itself is unacceptable (e.g. too large). Nothing ran.
    Request(String),
    /// A worker process couldn't be started (or restarted).
    Spawn {
        notebook: String,
        message: String,
    },
    /// The worker broke the protocol or reported a fatal error. It has been
    /// killed and the notebook marked dead.
    WorkerFailed {
        notebook: String,
        message: String,
    },
    /// The notebook is being dropped: queued calls don't run, and the name
    /// (and its worker slot) is free again once its worker has stopped.
    Closing(String),
    /// [`Executor::shutdown`] was called; nothing new runs.
    ShuttingDown,
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::LimitReached {
                notebook,
                max,
                existing,
            } => write!(
                f,
                "cannot create notebook '{notebook}': the worker limit is reached \
                 ({max} notebooks, each with its own Python worker process: {}). \
                 Reuse one of those names, close one with notebook_close, or restart scry \
                 with a higher --max-workers.",
                existing.join(", ")
            ),
            ExecError::AlreadyExists(n) => write!(f, "notebook '{n}' already exists"),
            ExecError::NoSuchNotebook(n) => write!(f, "no notebook named '{n}'"),
            ExecError::Request(msg) => write!(f, "invalid execution request: {msg}"),
            ExecError::Spawn { notebook, message } => {
                write!(
                    f,
                    "failed to start a Python worker for notebook '{notebook}': {message}"
                )
            }
            ExecError::WorkerFailed { notebook, message } => write!(
                f,
                "the Python worker for notebook '{notebook}' failed: {message}. \
                 The worker was killed and its Python state is lost; the next call \
                 starts a fresh interpreter."
            ),
            ExecError::Closing(n) => write!(
                f,
                "notebook '{n}' is being dropped; its name is free again once its worker \
                 has stopped"
            ),
            ExecError::ShuttingDown => write!(f, "the Python executor is shutting down"),
        }
    }
}

impl std::error::Error for ExecError {}

/// What [`Executor::drop_notebook`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// There was no such notebook.
    Absent,
    /// Its workers are confirmed reaped; its name and slot are free.
    Released,
    /// Its worker was SIGKILLed but isn't confirmed reaped (stuck in the
    /// kernel past [`REAP_TIMEOUT`]): its name and slot stay reserved
    /// ([`ExecError::Closing`]) until a background task reaps it.
    Lingering,
}

/// What [`Executor::shutdown`] did. Each notebook is in exactly one list.
#[derive(Debug, Clone, Default)]
pub struct ShutdownReport {
    /// Notebooks whose workers are confirmed stopped and reaped (or were
    /// already dead and reaped).
    pub closed: Vec<String>,
    /// Notebooks with a worker that was SIGKILLed but is not confirmed
    /// reaped: it didn't exit within [`REAP_TIMEOUT`] (stuck in the
    /// kernel; a background task keeps waiting for it), or waiting for it
    /// failed. Their names stay reserved until it is reaped.
    pub abandoned: Vec<String>,
    /// Notebooks still busy when the time ran out, or whose worker was
    /// still being forked. Their workers die with the process
    /// (`PR_SET_PDEATHSIG`).
    pub unfinished: Vec<String>,
}

/// Runs Python cells in named notebooks.
///
/// Calls to one notebook are serialized: one cell at a time, in the order
/// the calls reach the notebook (unspecified for calls submitted at the
/// same moment). Different notebooks run in parallel.
pub trait Executor: Send + Sync {
    /// Whether notebooks run with the advisory sandbox (import allowlist,
    /// no `open`/`exec`/`eval`/...).
    fn sandboxed(&self) -> bool;

    /// Start a notebook set up by `spec`. Fails with
    /// [`ExecError::AlreadyExists`] if the name is taken (alive or dead),
    /// [`ExecError::LimitReached`] at the cap, and [`ExecError::Request`]
    /// for unrestricted imports (`spec.allow == None`) under the sandbox.
    fn create_with<'a>(
        &'a self,
        notebook: &'a str,
        spec: std::sync::Arc<NotebookSpec>,
    ) -> BoxFuture<'a, Result<(), ExecError>>;

    /// [`Executor::create_with`] on [`NotebookSpec::stdlib`].
    fn create<'a>(&'a self, notebook: &'a str) -> BoxFuture<'a, Result<(), ExecError>> {
        self.create_with(notebook, std::sync::Arc::new(NotebookSpec::stdlib()))
    }

    /// The loadout a notebook holding a worker slot (starting, alive or
    /// dead, but not closing) was created with.
    fn notebook_loadout(&self, notebook: &str) -> Option<String>;

    /// The notebook's current namespace, if it holds a worker slot. It
    /// changes only while a cell call is running on the notebook, so after
    /// [`Executor::run`] returns, or after [`Executor::settle`] for a
    /// cancelled one, it describes where that cell ran (if it was
    /// delivered).
    fn namespace(&self, notebook: &str) -> Option<Namespace>;

    /// Wait until no call to [`Executor::run`] is in flight on the
    /// notebook, including one whose future was dropped (its cell is being
    /// skipped, interrupted or killed on its own). Returns at once if the
    /// notebook has no slot.
    fn settle<'a>(&'a self, notebook: &'a str) -> BoxFuture<'a, ()>;

    /// Start a worker on `spec` outside any notebook (no slot used), wait
    /// until it is ready (preloads imported, prelude run), then stop it.
    /// Returns how long startup took, or why it failed.
    fn probe(&self, spec: std::sync::Arc<NotebookSpec>) -> BoxFuture<'_, Result<Duration, String>>;

    /// Run a cell. If the notebook's worker died earlier (or while idle), a
    /// fresh one is started first and [`RunOutput::restarted`] says so.
    ///
    /// Dropping the returned future cancels this call only: a queued cell is
    /// skipped, a running one is interrupted (and killed if it ignores that).
    fn run<'a>(
        &'a self,
        notebook: &'a str,
        request: RunRequest,
    ) -> BoxFuture<'a, Result<RunOutput, ExecError>>;

    /// Interrupt the notebook's in-flight cell: SIGINT, then SIGKILL if it
    /// doesn't stop within the grace period, exactly like a deadline.
    /// Returns whether a cell was running.
    fn interrupt(&self, notebook: &str) -> Result<bool, ExecError>;

    /// Kill the notebook's worker and forget the notebook, freeing its slot.
    /// Returns whether it existed, and whether its slot is free yet.
    ///
    /// The notebook is closing from the first poll: calls queued behind it
    /// fail with [`ExecError::Closing`] instead of running, and creating the
    /// name again fails the same way until teardown is done. An in-flight
    /// cell is allowed to finish first. Teardown runs on its own: dropping
    /// this future stops the waiting, not the drop.
    ///
    /// The name and slot are released only once every worker the notebook
    /// had is confirmed reaped. If one is stuck in the kernel past
    /// [`REAP_TIMEOUT`] after SIGKILL, this returns anyway (logging an
    /// error), and the name stays reserved ([`ExecError::Closing`]) until a
    /// background task reaps it ([`Dropped::Lingering`]).
    fn drop_notebook<'a>(&'a self, notebook: &'a str) -> BoxFuture<'a, Result<Dropped, ExecError>>;

    /// Stop everything, within `within`: refuse new calls
    /// ([`ExecError::ShuttingDown`]), skip queued ones, abandon workers that
    /// are still starting or still being forked (a fork that outlasts
    /// `within` is reported unfinished; its child is killed and reaped when
    /// the fork returns), interrupt running cells (SIGINT, then SIGKILL
    /// after the grace period, as for a deadline:
    /// [`InterruptCause::Shutdown`]; the grace period is cut short to end
    /// by `within / 2`), then kill and reap every worker. Only confirmed
    /// reaps are reported closed; see [`ShutdownReport`]. Call it while the
    /// runtime is still running. Idempotent: a notebook left abandoned
    /// stays abandoned in later reports until its worker is reaped. A call
    /// while another is under way tightens it if its own `within / 2` ends
    /// sooner, and never loosens it.
    fn shutdown(&self, within: Duration) -> BoxFuture<'_, ShutdownReport>;
}
