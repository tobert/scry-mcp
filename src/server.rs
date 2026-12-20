use crate::archive::{
    Archive, BoardRef, CellEntry, CellStatus, Loaded, NewVersion, NotebookHistory, SavedVersion,
};
use crate::board::{
    AppState, Board, BoardEvent, BoardEventType, SharedState, Snapshot, validate_board_name,
};
use crate::exec::{
    ExecError, Executor, Outcome, Restart, RunOutput, RunRequest, SAFE_MODULES,
    SANDBOX_BLOCKED_BUILTINS,
};
use crate::render;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use futures_core::future::BoxFuture;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, MetaObject, ServerCapabilities, ServerConfig,
};
use rmcp::schemars;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use rmcp::{tool, tool_handler, tool_router};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WhiteboardParams {
    /// Name of the board (creates new if doesn't exist)
    pub name: String,
    /// Python code to execute. Call svg('<svg>...</svg>') to set SVG content.
    /// Variables persist across calls to the same board.
    /// Preimported: math, random, json, re, textwrap, itertools, functools,
    /// collections, colorsys, hashlib, string, dataclasses.
    /// WIDTH and HEIGHT are preset to board dimensions.
    /// What else can be imported depends on the server's sandbox setting,
    /// stated in the tool description.
    pub code: String,
    /// Board width in pixels (default 800)
    pub width: Option<u32>,
    /// Board height in pixels (default 600)
    pub height: Option<u32>,
    /// Optional alt text describing the visual. Embedded as <desc> in the SVG
    /// and as an iTXt Description chunk in the PNG. Surfaced last in the tool
    /// response for easy copy/paste. Max 2000 bytes.
    pub alt: Option<String>,
}

/// Server settings that aren't part of the board store or the executor.
#[derive(Clone)]
pub struct ServerOptions {
    /// Deadline for each whiteboard cell.
    pub exec_timeout: Duration,
    /// Who else uses this instance; stated to models before they use it.
    pub instance: Instance,
    /// Where cells and board versions are archived, if anywhere. Load what
    /// it held with [`ScryServer::restore`].
    pub archive: Option<Arc<Archive>>,
    /// Tests only: awaited at fixed points of every whiteboard call, so a
    /// test can hold one call there while another proceeds.
    #[doc(hidden)]
    pub hook: Option<Hook>,
}

impl std::fmt::Debug for ServerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerOptions")
            .field("exec_timeout", &self.exec_timeout)
            .field("instance", &self.instance)
            .field(
                "archive",
                &self.archive.as_ref().map(|a| a.root().to_path_buf()),
            )
            .field("hook", &self.hook.as_ref().map(|_| "<hook>"))
            .finish()
    }
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            exec_timeout: Duration::from_secs(30),
            instance: Instance::Stdio,
            archive: None,
            hook: None,
        }
    }
}

/// Where a whiteboard call awaits [`ServerOptions::hook`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPoint {
    /// The notebook exists (created by this call or an earlier one).
    Created,
    /// The SVG is rendered; the board is about to be updated.
    BeforePublish,
}

/// A test hook: `(point, board, code)`.
#[doc(hidden)]
pub type Hook = Arc<dyn Fn(HookPoint, &str, &str) -> BoxFuture<'static, ()> + Send + Sync>;

/// How many clients share this server's boards and Python state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instance {
    /// One client, over stdin/stdout.
    Stdio,
    /// Every client of this Unix socket shares one namespace.
    Shared { socket: PathBuf },
}

impl Instance {
    /// One or two sentences for the model: who shares this instance.
    pub fn posture(&self) -> String {
        match self {
            Instance::Stdio => "Instance: private to this client (stdio); boards and Python \
                                state are not shared with other MCP clients."
                .to_string(),
            Instance::Shared { socket } => format!(
                "Instance: SHARED. This server listens on unix socket {}, and every client \
                 connected to it uses the same boards and the same Python state: other agents \
                 can see and change what you run and draw here, and you will see theirs. Do \
                 not put private material (secrets, credentials, personal data) on this \
                 instance.",
                socket.display()
            ),
        }
    }
}

/// Whether this instance archives, and where. Stated to models before they
/// use it.
fn archive_posture(archive: Option<&Archive>) -> String {
    match archive {
        Some(a) => format!(
            "Archive: ON, in {}. Every cell (code, output, status) and every published board \
             version is written to disk there and kept; nothing is deleted automatically, so \
             anything a cell prints is retained. Archived boards are shown again after a \
             restart. Python state is never restored: after a restart, or when a board's \
             worker dies, its namespace starts empty, and that call's result says so and \
             names the board's cell log so you can re-run what you need.",
            a.root().display()
        ),
        None => "Archive: OFF. Boards, cells and Python state live in memory only and are \
                 gone when the server exits."
            .to_string(),
    }
}

/// Where outputs go besides the tool result, and how long state lives.
fn retention_posture(state: &AppState, archive: Option<&Archive>) -> String {
    let mut s = archive_posture(archive);
    if let Some(gallery) = &state.gallery {
        s.push_str(&format!(
            " Boards are viewable in the gallery: {}.",
            gallery.describe()
        ));
    }
    s
}

#[derive(Clone)]
pub struct ScryServer {
    tool_router: ToolRouter<Self>,
    state: SharedState,
    executor: Arc<dyn Executor>,
    options: ServerOptions,
    /// Shared by every clone, so every client of the instance.
    board_ops: Arc<BoardOps>,
    /// Every whiteboard call in progress (shared by every clone), so
    /// shutdown can wait for them.
    in_flight: TaskTracker,
    /// Cell numbering and namespace freshness per notebook (shared by every
    /// clone). Read and written only under the notebook's [`BoardOps`] lock.
    notebooks: Arc<Mutex<HashMap<String, NotebookState>>>,
}

/// What the server tracks about a notebook between calls.
#[derive(Debug, Clone, Copy)]
struct NotebookState {
    history: NotebookHistory,
    /// No cell has run in the current namespace yet: the next result that
    /// ran a cell says the namespace is new, if there were earlier cells.
    fresh: bool,
}

impl Default for NotebookState {
    fn default() -> Self {
        Self {
            history: NotebookHistory::default(),
            fresh: true,
        }
    }
}

/// One lock per board name, held for a whole whiteboard call. An entry
/// lives only while someone holds or waits for its lock.
#[derive(Default)]
struct BoardOps {
    locks: std::sync::Mutex<HashMap<String, BoardLock>>,
    /// Tests only: runs at the end of every guard's cleanup, after the map
    /// mutex is released, so a test can pause one cleanup there.
    #[cfg(test)]
    after_cleanup: Option<Box<dyn Fn() + Send + Sync>>,
}

struct BoardLock {
    lock: Arc<tokio::sync::Mutex<()>>,
    /// Guards holding or waiting for `lock`. Changed only under the map
    /// mutex, so whichever guard takes it to zero removes the entry; it
    /// doesn't depend on when anyone's `Arc` is released.
    users: usize,
}

/// A lease on one board's operation lock. `Send + 'static`, so it can move
/// into blocking work that must finish before the board is released.
struct BoardOpGuard {
    ops: Arc<BoardOps>,
    name: String,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl BoardOps {
    /// Wait (FIFO) for board `name`'s lock.
    async fn lock(self: &Arc<Self>, name: &str) -> BoardOpGuard {
        let lock = {
            let mut locks = self.locks.lock().unwrap();
            let entry = locks.entry(name.to_string()).or_insert_with(|| BoardLock {
                lock: Arc::default(),
                users: 0,
            });
            entry.users += 1;
            entry.lock.clone()
        };
        // Counted and constructed before awaiting, so a waiter dropped
        // mid-wait still uncounts itself.
        let mut op = BoardOpGuard {
            ops: self.clone(),
            name: name.to_string(),
            guard: None,
        };
        op.guard = Some(lock.lock_owned().await);
        op
    }
}

impl Drop for BoardOpGuard {
    fn drop(&mut self) {
        self.guard.take();
        {
            let mut locks = self.ops.locks.lock().unwrap();
            match locks.get_mut(&self.name) {
                Some(entry) => {
                    entry.users -= 1;
                    if entry.users == 0 {
                        locks.remove(&self.name);
                    }
                }
                // Can't happen: an entry is removed only at zero users, and
                // this guard is one. Not worth a panic inside drop.
                None => tracing::error!(
                    board = %self.name,
                    "board operation lock entry vanished while still in use"
                ),
            }
        }
        #[cfg(test)]
        if let Some(hook) = &self.ops.after_cleanup {
            hook();
        }
    }
}

/// Run blocking archive work `work` while holding `lease`, a whiteboard
/// call's lease on its board. The lease moves into the blocking task and
/// comes back with the result: if the call is dropped mid-write (the client
/// went away), the board stays leased until the write is done, so the next
/// call can't write the board's next version or cell log line beside it.
/// A panic in `work` is caught and is an error like any other, so the lease
/// comes back then too.
///
/// On error, the lease is `None` only if `work` never ran (the runtime is
/// shutting down); it was released without anything being written.
async fn archive_write<T: Send + 'static>(
    lease: BoardOpGuard,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<(T, BoardOpGuard), (String, Option<BoardOpGuard>)> {
    let done = tokio::task::spawn_blocking(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        (r, lease)
    })
    .await;
    match done {
        Ok((Ok(Ok(v)), lease)) => Ok((v, lease)),
        Ok((Ok(Err(e)), lease)) => Err((format!("{e:#}"), Some(lease))),
        Ok((Err(panic), lease)) => {
            let what = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a panic with no message".to_string());
            Err((format!("the archive writer crashed: {what}"), Some(lease)))
        }
        Err(e) => Err((format!("the archive writer never ran: {e}"), None)),
    }
}

/// One line on how Python is confined, computed from the executor's config
/// so the model is never told something untrue.
fn sandbox_posture(sandboxed: bool) -> String {
    if sandboxed {
        format!(
            "Python sandbox: ON (advisory, not a security boundary). `import` accepts only: {}. \
             {} are disabled.",
            SAFE_MODULES.join(", "),
            SANDBOX_BLOCKED_BUILTINS
                .iter()
                .map(|b| format!("{b}()"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        "Python sandbox: OFF. Code runs as unrestricted Python with the server's user \
         privileges: any installed module can be imported, and files, network and \
         subprocesses are available."
            .to_string()
    }
}

#[tool_router]
impl ScryServer {
    pub fn new(state: SharedState, executor: Arc<dyn Executor>, options: ServerOptions) -> Self {
        let mut tool_router = Self::tool_router();
        let description = format!(
            "{} {} {} {} Each board runs in its own Python worker process; a cell running \
             longer than {}s is interrupted (KeyboardInterrupt), and if it doesn't stop the \
             worker is killed and the board's Python state is lost (the next call says so). \
             Every result names its cell as `Cell: <board>#<n>`.",
            WHITEBOARD_DESCRIPTION,
            options.instance.posture(),
            sandbox_posture(executor.sandboxed()),
            archive_posture(options.archive.as_deref()),
            options.exec_timeout.as_secs(),
        );
        tool_router
            .map
            .get_mut("whiteboard")
            .expect("whiteboard tool is registered")
            .attr
            .description = Some(description.into());
        Self {
            tool_router,
            state,
            executor,
            options,
            board_ops: Arc::default(),
            in_flight: TaskTracker::new(),
            notebooks: Arc::default(),
        }
    }

    /// Load what [`Archive::open`] found: archived boards go into the board
    /// store (the gallery and `whiteboard_list` show them at once), and
    /// cell numbering continues from each notebook's log. No notebook is
    /// live until its next call, which starts a fresh namespace and says so.
    pub async fn restore(&self, loaded: Loaded) {
        let mut boards = self.state.boards.write().await;
        for board in loaded.boards {
            boards.insert(board.name.clone(), board);
        }
        drop(boards);
        let mut notebooks = self.notebooks.lock().unwrap();
        for (name, history) in loaded.notebooks {
            notebooks.insert(
                name,
                NotebookState {
                    history,
                    fresh: true,
                },
            );
        }
    }

    /// The archive, if this instance has one.
    pub fn archive(&self) -> Option<&Arc<Archive>> {
        self.options.archive.as_ref()
    }

    /// Number the next cell of `notebook`. Returns its number and the
    /// notebook's state before it.
    fn begin_cell(&self, notebook: &str) -> (u64, NotebookState) {
        let mut notebooks = self.notebooks.lock().unwrap();
        let state = notebooks.entry(notebook.to_string()).or_default();
        let before = *state;
        state.history.last_cell += 1;
        state.history.cells += 1;
        (state.history.last_cell, before)
    }

    fn set_fresh(&self, notebook: &str, fresh: bool) {
        self.notebooks
            .lock()
            .unwrap()
            .entry(notebook.to_string())
            .or_default()
            .fresh = fresh;
    }

    /// Append `entry` to the cell log (if this instance archives), and put
    /// the cell id in the result's `_meta`. `entry.duration_ms` is the
    /// executor's measure of the run when there was one; otherwise the
    /// caller sets the wall-clock time. A failed append makes the
    /// result an error that says what wasn't saved.
    ///
    /// `lease` is the call's lease on the notebook's board; it is held until
    /// the append is done, even if this call is dropped first (see
    /// [`archive_write`]). `None` only if an earlier archive write lost it,
    /// and then nothing is appended: the log's order is kept by the lease.
    async fn conclude(
        &self,
        lease: Option<BoardOpGuard>,
        mut entry: CellEntry,
        mut result: CallToolResult,
    ) -> CallToolResult {
        entry.finished_at = Utc::now();
        let mut meta = MetaObject::new();
        meta.0.insert(
            "scry/cell".into(),
            serde_json::json!({
                "id": entry.id,
                "notebook": entry.notebook,
                "cell": entry.cell,
                "status": entry.status,
            }),
        );
        result.meta = Some(meta);
        let Some(archive) = self.options.archive.clone() else {
            return result;
        };
        let id = entry.id.clone();
        let failure = match lease {
            Some(lease) => match archive_write(lease, move || archive.append_cell(&entry)).await {
                Ok(_) => return result,
                Err((e, _)) => e,
            },
            None => "the board's lease was lost when an earlier archive write for this cell \
                     never ran, so the entry could not be appended in order"
                .to_string(),
        };
        tracing::error!(cell = %id, "cell log entry NOT saved: {failure}");
        result.is_error = Some(true);
        result.content.push(ContentBlock::text(format!(
            "ARCHIVE ERROR: cell {id} ran as reported above, but its cell log entry was NOT \
             saved: {failure}"
        )));
        result
    }

    /// The whiteboard calls in progress, across every clone.
    pub fn in_flight(&self) -> TaskTracker {
        self.in_flight.clone()
    }

    /// Make sure board `name` has a record (the notebook exists by now).
    /// Returns whether this call made it.
    async fn ensure_board(&self, name: &str, w: u32, h: u32) -> bool {
        let mut boards = self.state.boards.write().await;
        if boards.contains_key(name) {
            return false;
        }
        let now = Utc::now();
        boards.insert(
            name.to_string(),
            Board {
                name: name.to_string(),
                width: w,
                height: h,
                svg: Arc::from(""),
                png: Arc::from(&[][..]),
                alt: String::new(),
                created_at: now,
                updated_at: now,
                version: 0,
                history: Vec::new(),
            },
        );
        true
    }

    /// Make `rendered` the board's current image, pushing the old one to
    /// history. Called under the board's operation lock, after
    /// [`Self::ensure_board`], so the record exists. `saved` is the
    /// archived version, if there is an archive; otherwise versions are
    /// numbered in memory. Returns the version number.
    async fn publish(
        &self,
        name: &str,
        rendered: &Rendered,
        alt: &str,
        (w, h): (u32, u32),
        saved: Option<&SavedVersion>,
        at: chrono::DateTime<Utc>,
    ) -> u64 {
        const MAX_HISTORY: usize = crate::archive::MEMORY_HISTORY;
        let mut boards = self.state.boards.write().await;
        let board = boards
            .get_mut(name)
            .expect("the board record is created before its cell runs, under the same lock");
        if !board.svg.is_empty() {
            if board.history.len() >= MAX_HISTORY {
                board.history.remove(0);
            }
            let old = Snapshot {
                svg: std::mem::replace(&mut board.svg, Arc::from("")),
                png: std::mem::replace(&mut board.png, Arc::from(&[][..])),
                alt: std::mem::take(&mut board.alt),
                timestamp: board.updated_at,
                version: board.version,
            };
            board.history.push(old);
        }
        board.svg = rendered.svg.clone();
        board.png = rendered.png.clone();
        board.alt = alt.to_string();
        board.width = w;
        board.height = h;
        board.updated_at = at;
        board.version = saved.map_or(board.version + 1, |s| s.version);
        board.version
    }

    /// Durably save `rendered` as the next version of board `name`, if this
    /// instance archives. `lease` (the call's lease on the board) is held
    /// until the save is done, even if this call is dropped first, and comes
    /// back with the result; see [`archive_write`].
    #[allow(clippy::too_many_arguments)]
    async fn archive_version(
        &self,
        lease: BoardOpGuard,
        name: &str,
        rendered: &Rendered,
        alt: &str,
        (w, h): (u32, u32),
        cell: u64,
        at: chrono::DateTime<Utc>,
    ) -> Result<(Option<SavedVersion>, BoardOpGuard), (String, Option<BoardOpGuard>)> {
        let Some(archive) = self.options.archive.clone() else {
            return Ok((None, lease));
        };
        let board_created_at = self
            .state
            .boards
            .read()
            .await
            .get(name)
            .map(|b| b.created_at)
            .expect("the board record is created before its cell runs, under the same lock");
        let (name, svg, png, alt) = (
            name.to_string(),
            rendered.svg.clone(),
            rendered.png.clone(),
            alt.to_string(),
        );
        let (saved, lease) = archive_write(lease, move || {
            archive.save_board_version(&NewVersion {
                board: &name,
                svg: &svg,
                png: &png,
                alt: &alt,
                width: w,
                height: h,
                board_created_at,
                published_at: at,
                notebook: &name,
                cell,
            })
        })
        .await?;
        Ok((Some(saved), lease))
    }

    // The description is completed in `new()` with the sandbox posture and
    // timeout; this static text is only its first part.
    #[tool(name = "whiteboard", description = WHITEBOARD_DESCRIPTION)]
    async fn whiteboard(
        &self,
        Parameters(params): Parameters<WhiteboardParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(self.whiteboard_call(params, &context.ct).await)
    }

    // `ct` is the client's cancellation of this call.
    async fn whiteboard_call(
        &self,
        params: WhiteboardParams,
        ct: &CancellationToken,
    ) -> CallToolResult {
        let _in_flight = self.in_flight.token();
        let name = params.name;
        let code = params.code;
        let w = params.width.unwrap_or(800);
        let h = params.height.unwrap_or(600);
        let alt = params.alt.unwrap_or_default();

        // Validate inputs
        if let Err(msg) = validate_board_name(&name) {
            return error_result(msg);
        }
        if w == 0 || h == 0 {
            return error_result("Width and height must be greater than zero");
        }
        if w > 8192 || h > 8192 {
            return error_result("Width and height must be at most 8192");
        }
        const MAX_CODE_LEN: usize = 1_000_000; // 1 MB
        if code.len() > MAX_CODE_LEN {
            return error_result(format!(
                "Code too large ({} bytes, max {MAX_CODE_LEN})",
                code.len()
            ));
        }
        const MAX_ALT_LEN: usize = 2000;
        if alt.len() > MAX_ALT_LEN {
            return error_result(format!(
                "Alt text too long ({} bytes, max {MAX_ALT_LEN})",
                alt.len()
            ));
        }

        // One whiteboard call per board at a time, across every client of
        // this server: create, run, render, archive, publish and the cell
        // log append happen under this lock, so boards change in the order
        // cells ran and no result is lost to a half-set-up board. Waiters
        // queue FIFO. The lease moves into each blocking archive write and
        // comes back (`archive_write`), so a call dropped mid-write keeps the
        // board until the write is done.
        let board_op = tokio::select! {
            biased;
            _ = ct.cancelled() => return cancelled_before_running(&name),
            guard = self.board_ops.lock(&name) => guard,
        };

        // Every board is a notebook with its own worker. Creating one that
        // exists is the common case, not an error. Creation runs on its own
        // (the executor detaches it), so a cancelled call stops waiting for
        // it but the notebook still finishes starting and is used next time.
        let created = tokio::select! {
            biased;
            _ = ct.cancelled() => return error_result(format!(
                "Cancelled by the client while board '{name}' was starting its Python \
                 worker. The cell did not run. The worker keeps starting and the next call \
                 to the board uses it."
            )),
            r = self.executor.create(&name) => r,
        };
        match created {
            // A new namespace: the next cell that runs is its first.
            Ok(()) => self.set_fresh(&name, true),
            Err(ExecError::AlreadyExists(_)) => {}
            Err(e) => return error_result(e.to_string()),
        }
        let new_record = self.ensure_board(&name, w, h).await;
        if let Some(hook) = &self.options.hook {
            hook(HookPoint::Created, &name, &code).await;
        }
        // An already-cancelled call never reaches the worker.
        if ct.is_cancelled() {
            return cancelled_before_running(&name);
        }

        // From here the cell has a number, and every way out goes through
        // `conclude`, which logs it.
        let (cell, before) = self.begin_cell(&name);
        let cell_id = format!("{name}#{cell}");
        let mut entry = CellEntry {
            cell,
            id: cell_id.clone(),
            notebook: name.clone(),
            code: code.clone(),
            status: CellStatus::NotRun,
            error: None,
            svg_error: None,
            archive_error: None,
            stdout: String::new(),
            stdout_truncated_bytes: 0,
            stderr: String::new(),
            stderr_truncated_bytes: 0,
            board_version: None,
            new_namespace: before.fresh,
            restart_reason: None,
            sandbox: self.executor.sandboxed(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            duration_ms: 0,
        };

        let hook_code = self.options.hook.as_ref().map(|_| code.clone());
        let request = RunRequest::new(code, self.options.exec_timeout)
            .with_global("WIDTH", w)
            .with_global("HEIGHT", h);
        // A client cancellation drops the run, which interrupts this cell
        // (or skips it, if it hasn't been delivered yet).
        let run = tokio::select! {
            biased;
            _ = ct.cancelled() => {
                tracing::info!(board = %name, "whiteboard call cancelled by the client");
                let msg = "Cancelled by the client. If the cell had not started it will not run; \
                           if it was running it was sent SIGINT and will be killed if it ignores \
                           that.";
                entry.status = CellStatus::Cancelled;
                entry.error = Some(format!("{msg} Its output was not captured."));
                entry.duration_ms = wall_ms(entry.started_at);
                return self
                    .conclude(Some(board_op), entry, error_result(format!("Cell: {cell_id}\n\n{msg}")))
                    .await;
            }
            r = self.executor.run(&name, request) => r,
        };
        let result = match run {
            Ok(r) => r,
            Err(e) => {
                entry.status = match e {
                    ExecError::WorkerFailed { .. } => CellStatus::WorkerFailed,
                    _ => CellStatus::NotRun,
                };
                entry.error = Some(e.to_string());
                entry.duration_ms = wall_ms(entry.started_at);
                return self
                    .conclude(
                        Some(board_op),
                        entry,
                        error_result(format!("Cell: {cell_id}\n\n{e}")),
                    )
                    .await;
            }
        };
        entry.status = CellStatus::of(&result.outcome);
        entry.set_output(&result.stdout, &result.stderr);
        entry.duration_ms = result.elapsed.as_millis() as u64;
        entry.restart_reason = result.restarted.as_ref().map(|r| r.reason.clone());
        entry.new_namespace = before.fresh || result.restarted.is_some();
        // A cell ran in this namespace; if it died, the next one is new.
        self.set_fresh(&name, result.outcome.notebook_died());
        // From here on every response goes through `CellReport`, which puts
        // the cell id and any new-namespace notice first and keeps the
        // cell's output.
        let notice = namespace_notice(
            &name,
            result.restarted.as_ref(),
            before,
            self.options.archive.as_deref(),
        );
        let report = CellReport {
            cell: &cell_id,
            notice,
            result: &result,
        };

        if !result.outcome.is_ok() {
            let summary = failure_summary(&name, &result);
            entry.error = Some(summary.clone());
            return self
                .conclude(Some(board_op), entry, report.failure(summary))
                .await;
        }
        let Some(svg) = result.svg.clone() else {
            if let Some(board) = self.state.boards.write().await.get_mut(&name) {
                board.updated_at = Utc::now();
            }
            let ok = report.success(
                vec![],
                vec!["Code executed successfully but svg() was not called.".into()],
                vec![],
            );
            return self.conclude(Some(board_op), entry, ok).await;
        };

        // Validation, <desc>, rasterizing and PNG metadata are CPU-bound:
        // off the async threads. (resvg has no complexity budget of its own;
        // the 8192px cap bounds the pixmap, not the work. See README.)
        let rendered = {
            let alt = alt.clone();
            tokio::task::spawn_blocking(move || render_board(svg, &alt)).await
        };
        let rendered = match rendered {
            Ok(Ok(r)) => r,
            Ok(Err(msg)) => {
                entry.svg_error = Some(msg.clone());
                return self
                    .conclude(Some(board_op), entry, report.failure(msg))
                    .await;
            }
            Err(e) => {
                let msg = format!("SVG rendering crashed: {e}");
                entry.svg_error = Some(msg.clone());
                return self
                    .conclude(Some(board_op), entry, report.failure(msg))
                    .await;
            }
        };

        if let (Some(hook), Some(code)) = (&self.options.hook, &hook_code) {
            hook(HookPoint::BeforePublish, &name, code).await;
        }
        // Write-through: the version is durable before anyone sees it, and
        // a board never shows what the archive doesn't have.
        let at = Utc::now();
        let (saved, board_op) = match self
            .archive_version(board_op, &name, &rendered, &alt, (w, h), cell, at)
            .await
        {
            Ok(saved) => saved,
            Err((e, board_op)) => {
                tracing::error!(board = %name, "board version NOT saved: {e}");
                let msg = format!(
                    "ARCHIVE ERROR: the cell ran and its SVG rendered, but saving it as a new \
                     version of board '{name}' failed: {e}. The new image was NOT saved and the \
                     board was NOT updated; it still shows its previous image."
                );
                entry.archive_error = Some(msg.clone());
                return self.conclude(board_op, entry, report.failure(msg)).await;
            }
        };
        let version = self
            .publish(&name, &rendered, &alt, (w, h), saved.as_ref(), at)
            .await;
        entry.board_version = Some(BoardRef {
            board: name.clone(),
            version,
        });
        let event_type = if new_record {
            BoardEventType::Created
        } else {
            BoardEventType::Updated
        };
        let _ = self.state.event_tx.send(BoardEvent {
            board_name: name.clone(),
            event_type,
        });

        let mut header = format!("Board: {name}\nVersion: {version}\nSize: {w}x{h}");
        if let Some(url) = self.state.board_url(&name) {
            header.push_str(&format!("\nGallery: {url}"));
        }
        if let Some(saved) = &saved {
            header.push_str(&format!(
                "\nPNG: {}\nSVG: {}",
                saved.png.display(),
                saved.svg.display()
            ));
        }
        let mut trailer = vec![format!(
            "--- SVG (snippet) ---\n{}",
            snippet(&rendered.svg, 200)
        )];
        // Alt last so it's easy to copy/paste from the tool output.
        if !alt.is_empty() {
            trailer.push(format!("--- Alt ---\n{alt}"));
        }
        let ok = report.success(
            vec![ContentBlock::image(
                BASE64.encode(&rendered.png),
                "image/png",
            )],
            vec![header],
            trailer,
        );
        self.conclude(Some(board_op), entry, ok).await
    }

    #[tool(
        name = "whiteboard_list",
        description = "List all boards (including those loaded from the archive after a \
                       restart) with their thumbnails, versions, URLs, and metadata."
    )]
    async fn whiteboard_list(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        // Collect data under read lock, release before base64 encoding
        struct BoardSummary {
            name: String,
            url: Option<String>,
            width: u32,
            height: u32,
            created: String,
            updated: String,
            history_len: usize,
            version: u64,
            alt: String,
            png: Arc<[u8]>,
        }

        let board_data: Vec<BoardSummary> = {
            let boards = self.state.boards.read().await;
            if boards.is_empty() {
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    "No boards yet. Use the whiteboard tool to create one.",
                )]));
            }
            let mut list: Vec<_> = boards.values().collect();
            list.sort_by_key(|b| b.created_at);
            list.into_iter()
                .map(|b| BoardSummary {
                    name: b.name.clone(),
                    url: self.state.board_url(&b.name),
                    width: b.width,
                    height: b.height,
                    created: b.created_at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
                    updated: b.updated_at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
                    history_len: b.history.len(),
                    version: b.version,
                    alt: b.alt.clone(),
                    png: b.png.clone(),
                })
                .collect()
        }; // read lock released

        let mut content = Vec::new();
        for b in board_data {
            let mut info = format!(
                "Board: {}\nVersion: {}\nSize: {}x{}\nCreated: {}\nUpdated: {}\nHistory: {} \
                 earlier versions in memory",
                b.name, b.version, b.width, b.height, b.created, b.updated, b.history_len,
            );
            if let Some(ref url) = b.url {
                info.push_str(&format!("\nGallery: {url}"));
            }
            if !b.alt.is_empty() {
                info.push_str(&format!("\nAlt: {}", b.alt));
            }
            content.push(ContentBlock::text(info));
            if !b.png.is_empty() {
                content.push(ContentBlock::image(BASE64.encode(&b.png), "image/png"));
            }
        }

        Ok(CallToolResult::success(content))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ScryServer {
    fn get_info(&self) -> ServerConfig {
        let server_info = Implementation::new("scry-mcp", env!("CARGO_PKG_VERSION"))
            .with_title("Scry — Computational Scrying Glass")
            .with_description(
                "MCP server for generating SVG visuals via Python code with live web gallery",
            );
        // No protocol version pin: rmcp negotiates across
        // `supported_protocol_versions()` (all KNOWN_VERSIONS), answering
        // `initialize` for 2025-11-25 and older and `server/discover` for
        // 2026-07-28. See tests/mcp_in_process.rs.
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(server_info)
            .with_instructions(format!(
                "Scry: computational scrying glass. Use 'whiteboard' to execute Python code \
                 that generates SVG visuals. Call svg('<svg>...</svg>') in your code to render. \
                 Variables persist per board; each board has its own Python worker process. \
                 Cells are interrupted after {}s.\n\n{}\n{}\n{}",
                self.options.exec_timeout.as_secs(),
                self.options.instance.posture(),
                sandbox_posture(self.executor.sandboxed()),
                retention_posture(&self.state, self.options.archive.as_deref()),
            ))
    }
}

const WHITEBOARD_DESCRIPTION: &str = "Execute Python code to generate SVG visuals on a named board. Call svg('<svg>...</svg>') in your code to set the board's SVG content, which gets rendered to PNG automatically. Variables persist between calls to the same board. Optional `alt` parameter provides accessible text — embedded as <desc> in the SVG and as iTXt metadata in the PNG, and surfaced last in tool output for easy copy/paste. Returns the rendered PNG image and, when a gallery runs, where to view the board.";

/// `--- stdout ---` / `--- stderr ---` sections for whatever the cell wrote.
fn output_sections(result: &RunOutput) -> Vec<String> {
    let mut parts = Vec::new();
    if !result.stdout.is_empty() {
        parts.push(format!("--- stdout ---\n{}", result.stdout.render()));
    }
    if !result.stderr.is_empty() {
        parts.push(format!("--- stderr ---\n{}", result.stderr.render()));
    }
    parts
}

/// Plain statement that this cell ran in a new, empty namespace, when the
/// model might expect otherwise: the worker died and was restarted, or the
/// notebook had cells before (in an earlier scry process) and this is its
/// first in this one. Points at the archived cells, if there are any.
fn namespace_notice(
    name: &str,
    restarted: Option<&Restart>,
    before: NotebookState,
    archive: Option<&Archive>,
) -> Option<String> {
    let earlier = before.history.cells;
    let archived = match archive {
        Some(a) if earlier > 0 => format!(
            " Its {earlier} earlier cell(s), with their code and output, are archived in {} \
             (one JSON object per line; `code` is each cell's source); re-run what you need.",
            a.cell_log_path(name).display()
        ),
        Some(_) => String::new(),
        None => " This instance has no archive, so earlier cells are not kept.".into(),
    };
    if let Some(restart) = restarted {
        return Some(format!(
            "NOTE: board '{name}' was restarted with a fresh Python interpreter because {}. \
             All Python state from earlier calls (variables, functions, imports) was lost; \
             this call ran in the new interpreter. The board's last rendered image is \
             kept.{archived}",
            restart.reason
        ));
    }
    if before.fresh && earlier > 0 {
        return Some(format!(
            "NOTE: board '{name}' has a new, empty Python namespace: scry was restarted since \
             its last cell, and Python state is never restored. This call ran in the new \
             interpreter. The board's last rendered image is kept.{archived}"
        ));
    }
    None
}

/// Milliseconds since `started`, for cells the executor didn't time.
fn wall_ms(started: chrono::DateTime<Utc>) -> u64 {
    (Utc::now() - started).num_milliseconds().max(0) as u64
}

/// A tool error with one text block.
fn error_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text.into())])
}

fn cancelled_before_running(name: &str) -> CallToolResult {
    error_result(format!(
        "Cancelled by the client before the cell ran on board '{name}'. Nothing ran."
    ))
}

/// The first `max` bytes of `s` (on a char boundary), with `...` if cut.
fn snippet(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// A rendered board: the final SVG (with `<desc>`) and its PNG.
struct Rendered {
    svg: Arc<str>,
    png: Arc<[u8]>,
}

/// Validate, add alt text, and rasterize. Blocking; errors are the text for
/// the model.
fn render_board(svg: String, alt: &str) -> Result<Rendered, String> {
    // Well-formed XML first: catches model mistakes (unescaped &, `--` in
    // comments, unclosed tags) with a clearer error than the renderer's.
    render::validate_xml(&svg).map_err(|e| e.to_string())?;
    // <desc> in the SVG and iTXt in the PNG, so alt text travels with both.
    let svg = if alt.is_empty() {
        svg
    } else {
        render::inject_svg_desc(&svg, alt).map_err(|e| e.to_string())?
    };
    let png = render::svg_to_png(&svg).map_err(|e| format!("SVG render failed: {e}"))?;
    let png = if alt.is_empty() {
        png
    } else {
        render::inject_png_itxt(&png, "Description", alt)
    };
    Ok(Rendered {
        svg: Arc::from(svg),
        png: Arc::from(png),
    })
}

/// Every response after a cell ran is built here, so none of them can drop
/// the cell id (always first), the new-namespace notice (right after it) or
/// what the cell printed.
struct CellReport<'a> {
    cell: &'a str,
    notice: Option<String>,
    result: &'a RunOutput,
}

impl CellReport<'_> {
    fn text(&self, lead: Vec<String>, trailer: Vec<String>) -> String {
        let mut parts = vec![format!("Cell: {}", self.cell)];
        parts.extend(self.notice.clone());
        parts.extend(lead);
        parts.extend(output_sections(self.result));
        parts.extend(trailer);
        parts.join("\n\n")
    }

    /// `blocks` (e.g. the image), then one text block: notice, `lead`, the
    /// cell's output, `trailer`.
    fn success(
        &self,
        mut blocks: Vec<ContentBlock>,
        lead: Vec<String>,
        trailer: Vec<String>,
    ) -> CallToolResult {
        blocks.push(ContentBlock::text(self.text(lead, trailer)));
        CallToolResult::success(blocks)
    }

    /// The id, the notice, the cell's output, then what went wrong, so the
    /// explanation is never buried.
    fn failure(&self, summary: String) -> CallToolResult {
        error_result(self.text(vec![], vec![summary]))
    }
}

/// What happened to a cell that didn't succeed.
fn failure_summary(name: &str, result: &RunOutput) -> String {
    match &result.outcome {
        Outcome::Ok => unreachable!("failure_summary is only called for failures"),
        Outcome::Error { traceback } => format!("--- error ---\n{traceback}"),
        Outcome::Interrupted { cause, traceback } => {
            let ending = match traceback {
                Some(_) => "The cell stopped with the error below.",
                None => "The cell caught the interrupt and returned normally.",
            };
            let mut s = format!(
                "Execution interrupted: an interrupt was requested because {} (SIGINT, \
                 raising KeyboardInterrupt in the cell). {ending} Any svg() output was \
                 discarded. Board '{name}' is still alive and keeps its Python state, \
                 including anything the cell changed before and after the interrupt.",
                cause.describe()
            );
            if let Some(tb) = traceback {
                s.push_str(&format!("\n--- error ---\n{tb}"));
            }
            s
        }
        Outcome::Killed {
            cause,
            grace,
            delivered: true,
        } => format!(
            "Execution killed: {}; the cell was sent SIGINT and did not stop within {}s, \
             so its worker process group was killed (SIGKILL). Board '{name}' lost all of \
             its Python state; the next call starts a fresh interpreter.",
            cause.describe(),
            grace.as_secs_f64()
        ),
        Outcome::Killed {
            cause,
            grace,
            delivered: false,
        } => format!(
            "Execution killed: {} while the cell was still being sent to its worker, which \
             had stopped reading; it was sent SIGINT and still took no more of the cell \
             within {}s, so its worker process group was killed (SIGKILL). The cell never \
             started. Board '{name}' lost all of its Python state; the next call starts a \
             fresh interpreter.",
            cause.describe(),
            grace.as_secs_f64()
        ),
        Outcome::Crashed { status } => format!(
            "The Python worker for board '{name}' exited unexpectedly ({status}). All of \
             the board's Python state is lost; the next call starts a fresh interpreter."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{Captured, InterruptCause};

    fn output(outcome: Outcome) -> RunOutput {
        RunOutput {
            outcome,
            stdout: Captured::default(),
            stderr: Captured::default(),
            svg: None,
            restarted: None,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn undelivered_kill_does_not_blame_the_cell() {
        let text = failure_summary(
            "b",
            &output(Outcome::Killed {
                cause: InterruptCause::Deadline(Duration::from_secs(3)),
                grace: Duration::from_secs(1),
                delivered: false,
            }),
        );
        assert!(text.contains("still being sent to its worker"), "{text}");
        assert!(text.contains("never started"), "{text}");
        assert!(!text.contains("ignored"), "{text}");
        assert!(!text.contains("did not stop"), "{text}");
    }

    #[test]
    fn delivered_kill_says_the_cell_did_not_stop() {
        let text = failure_summary(
            "b",
            &output(Outcome::Killed {
                cause: InterruptCause::Request,
                grace: Duration::from_secs(2),
                delivered: true,
            }),
        );
        assert!(text.contains("an interrupt was requested"), "{text}");
        assert!(text.contains("did not stop within 2s"), "{text}");
        assert!(text.contains("lost all of its Python state"), "{text}");
    }

    #[test]
    fn interrupted_with_a_traceback_includes_it() {
        let text = failure_summary(
            "b",
            &output(Outcome::Interrupted {
                cause: InterruptCause::Cancelled,
                traceback: Some("Traceback ...\nValueError: raised instead".into()),
            }),
        );
        assert!(text.contains("an interrupt was requested because the call was cancelled"));
        assert!(text.contains("stopped with the error below"), "{text}");
        assert!(text.contains("ValueError: raised instead"), "{text}");
        assert!(text.contains("svg() output was discarded"), "{text}");
        assert!(!text.contains("returned normally"), "{text}");
    }

    #[test]
    fn report_puts_the_cell_and_restart_notice_first_and_keeps_output() {
        let mut result = output(Outcome::Ok);
        result.restarted = Some(crate::exec::Restart {
            reason: "it crashed".into(),
        });
        result.stdout.text = "printed".into();
        let report = CellReport {
            cell: "b#4",
            notice: namespace_notice(
                "b",
                result.restarted.as_ref(),
                NotebookState::default(),
                None,
            ),
            result: &result,
        };
        let r = report.failure("SVG render failed: boom".into());
        let v = serde_json::to_value(&r).unwrap();
        let text = v["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("Cell: b#4\n\nNOTE: board 'b' was restarted"),
            "{text}"
        );
        assert!(text.contains("no archive"), "{text}");
        assert!(text.contains("--- stdout ---\nprinted"), "{text}");
        assert!(text.ends_with("SVG render failed: boom"), "{text}");
        assert_eq!(v["isError"], true);
    }

    #[tokio::test]
    async fn board_op_entries_are_removed_when_nobody_holds_them() {
        let ops = Arc::new(BoardOps::default());
        let a = ops.lock("x").await;
        let waiter = {
            let ops = ops.clone();
            tokio::spawn(async move { drop(ops.lock("x").await) })
        };
        tokio::task::yield_now().await;
        drop(a);
        waiter.await.unwrap();
        assert!(ops.locks.lock().unwrap().is_empty());
        // A waiter dropped while waiting cleans up too.
        let a = ops.lock("y").await;
        let mut waiting = Box::pin(ops.lock("y"));
        assert!(futures_poll_once(&mut waiting).await.is_none());
        drop(waiting);
        drop(a);
        assert!(ops.locks.lock().unwrap().is_empty());
    }

    thread_local! {
        /// Marks the thread whose guard cleanup the hook should pause.
        static PAUSE_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Two guards for one board dropping on different threads, with the
    /// first paused after its cleanup decision until the second has
    /// finished: the entry must still go away. (Counting Arc references
    /// left it behind: each cleanup saw the other's reference.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_guard_drops_remove_the_entry() {
        let (b_done_tx, b_done_rx) = std::sync::mpsc::channel::<()>();
        let b_done_rx = std::sync::Mutex::new(b_done_rx);
        let ops = Arc::new(BoardOps {
            after_cleanup: Some(Box::new(move || {
                if PAUSE_HERE.with(|p| p.get()) {
                    let _ = b_done_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                }
            })),
            ..BoardOps::default()
        });

        let a = ops.lock("x").await;
        let (registered_tx, registered_rx) = tokio::sync::oneshot::channel();
        let b = tokio::spawn({
            let ops = ops.clone();
            async move {
                let mut waiting = Box::pin(ops.lock("x"));
                assert!(
                    futures_poll_once(&mut waiting).await.is_none(),
                    "a holds it"
                );
                registered_tx.send(()).unwrap();
                let b = waiting.await;
                drop(b);
                b_done_tx.send(()).unwrap();
            }
        });
        registered_rx.await.unwrap();
        // A's cleanup on a thread of its own, paused after its decision.
        tokio::task::spawn_blocking(move || {
            PAUSE_HERE.with(|p| p.set(true));
            drop(a);
            PAUSE_HERE.with(|p| p.set(false));
        })
        .await
        .unwrap();
        b.await.unwrap();
        assert!(
            ops.locks.lock().unwrap().is_empty(),
            "an entry outlived every holder"
        );
    }

    // --- a dropped call keeps its board until its archive writes finish ----------

    use crate::archive::{ArchiveHold, Held};
    use crate::exec::hooks::Gate;
    use std::collections::HashSet;

    /// Runs no Python: a cell's code is the SVG it draws.
    #[derive(Default)]
    struct EchoExecutor {
        notebooks: Mutex<HashSet<String>>,
    }

    impl Executor for EchoExecutor {
        fn sandboxed(&self) -> bool {
            true
        }
        fn create<'a>(&'a self, notebook: &'a str) -> BoxFuture<'a, Result<(), ExecError>> {
            let new = self.notebooks.lock().unwrap().insert(notebook.to_string());
            Box::pin(async move {
                if new {
                    Ok(())
                } else {
                    Err(ExecError::AlreadyExists(notebook.to_string()))
                }
            })
        }
        fn run<'a>(
            &'a self,
            _notebook: &'a str,
            request: RunRequest,
        ) -> BoxFuture<'a, Result<RunOutput, ExecError>> {
            Box::pin(async move {
                let mut out = output(Outcome::Ok);
                out.svg = Some(request.code);
                Ok(out)
            })
        }
        fn interrupt(&self, _notebook: &str) -> Result<bool, ExecError> {
            Ok(false)
        }
        fn drop_notebook<'a>(
            &'a self,
            _notebook: &'a str,
        ) -> BoxFuture<'a, Result<bool, ExecError>> {
            Box::pin(async { Ok(false) })
        }
        fn shutdown(&self, _within: Duration) -> BoxFuture<'_, crate::exec::ShutdownReport> {
            Box::pin(async { crate::exec::ShutdownReport::default() })
        }
    }

    /// A server on a fresh archive whose first write to reach `at` does
    /// what `held` says.
    fn held_server(at: ArchiveHold, held: Held) -> (tempfile::TempDir, ScryServer) {
        let tmp = tempfile::tempdir().unwrap();
        let (archive, _) = Archive::open(&tmp.path().join("state")).expect("open archive");
        *archive.hold.lock().unwrap() = Some((at, held));
        let options = ServerOptions {
            archive: Some(Arc::new(archive)),
            ..ServerOptions::default()
        };
        let server = ScryServer::new(
            AppState::new(None),
            Arc::new(EchoExecutor::default()),
            options,
        );
        (tmp, server)
    }

    fn drawing(label: &str) -> WhiteboardParams {
        WhiteboardParams {
            name: "b".into(),
            code: format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><title>{label}</title></svg>"#
            ),
            width: Some(4),
            height: Some(4),
            alt: None,
        }
    }

    fn spawn_call(
        server: &ScryServer,
        params: WhiteboardParams,
    ) -> tokio::task::JoinHandle<CallToolResult> {
        let server = server.clone();
        tokio::spawn(async move {
            server
                .whiteboard_call(params, &CancellationToken::new())
                .await
        })
    }

    fn text_of(r: &CallToolResult) -> String {
        let v = serde_json::to_value(r).unwrap();
        v["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Opens the gate when dropped, so a failing test fails instead of
    /// hanging: the runtime waits for blocked writers when it shuts down.
    struct ReleaseOnDrop(Arc<Gate>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    async fn wait_reached(gate: &Gate) {
        let reached = tokio::time::timeout(Duration::from_secs(10), async {
            while !gate.reached() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(reached.is_ok(), "no write reached the hold");
    }

    /// Call A is dropped (its task aborted) while it writes, then B starts on
    /// the same board. B must not finish until A's write does. Returns B's
    /// result.
    async fn drop_a_mid_write_then_run_b(server: &ScryServer, gate: &Gate) -> CallToolResult {
        let a = spawn_call(server, drawing("CALL_A"));
        wait_reached(gate).await;
        a.abort();
        assert!(a.await.unwrap_err().is_cancelled(), "A was dropped");
        let b = spawn_call(server, drawing("CALL_B"));
        // Give B every chance to overtake A's write.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !b.is_finished(),
            "B ran while dropped call A was still writing to the archive"
        );
        gate.release();
        let b = tokio::time::timeout(Duration::from_secs(10), b)
            .await
            .expect("B finishes once A's write is done")
            .unwrap();
        assert!(
            server.board_ops.locks.lock().unwrap().is_empty(),
            "a lease outlived its call"
        );
        b
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_call_keeps_its_board_until_its_version_is_saved() {
        let gate = Arc::new(Gate::default());
        let (tmp, server) = held_server(ArchiveHold::SaveVersion, Held::Gate(gate.clone()));
        let _release = ReleaseOnDrop(gate.clone());
        let b = drop_a_mid_write_then_run_b(&server, &gate).await;
        let text = text_of(&b);
        assert_eq!(b.is_error, Some(false), "{text}");
        assert!(text.contains("Version: 2"), "{text}");
        let dir = tmp.path().join("state/boards/b");
        for (v, label) in [(1, "CALL_A"), (2, "CALL_B")] {
            let svg = std::fs::read_to_string(dir.join(format!("v{v:06}.svg"))).unwrap();
            assert!(svg.contains(label), "version {v} is {label}: {svg}");
            assert!(dir.join(format!("v{v:06}.json")).exists(), "v{v} committed");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_call_keeps_its_board_until_its_cell_is_logged() {
        let gate = Arc::new(Gate::default());
        let (_tmp, server) = held_server(ArchiveHold::AppendCell, Held::Gate(gate.clone()));
        let _release = ReleaseOnDrop(gate.clone());
        let b = drop_a_mid_write_then_run_b(&server, &gate).await;
        assert_eq!(b.is_error, Some(false), "{}", text_of(&b));
        let log = std::fs::read_to_string(server.archive().unwrap().cell_log_path("b")).unwrap();
        let cells: Vec<u64> = log
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["cell"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(cells, vec![1, 2], "the log is in cell order: {log}");
    }

    /// A writer that panics fails the call with a clear message and still
    /// gives the board back, for both kinds of write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crashed_archive_writer_fails_the_call_and_frees_the_board() {
        for (at, says) in [
            (
                ArchiveHold::SaveVersion,
                "saving it as a new version of board 'b' failed: the archive writer crashed",
            ),
            (
                ArchiveHold::AppendCell,
                "its cell log entry was NOT saved: the archive writer crashed",
            ),
        ] {
            let (_tmp, server) = held_server(at, Held::Panic);
            let r = spawn_call(&server, drawing("CRASH")).await.unwrap();
            let text = text_of(&r);
            assert_eq!(r.is_error, Some(true), "{at:?}: {text}");
            assert!(text.contains("ARCHIVE ERROR"), "{at:?}: {text}");
            assert!(text.contains(says), "{at:?}: {text}");
            assert!(
                text.contains("test hold: the archive writer panics"),
                "{at:?}: the panic's message is reported: {text}"
            );
            assert!(
                server.board_ops.locks.lock().unwrap().is_empty(),
                "{at:?}: the lease outlived the failed call"
            );
            let next = tokio::time::timeout(
                Duration::from_secs(10),
                spawn_call(&server, drawing("NEXT")),
            )
            .await
            .expect("the board is free after a failed write")
            .unwrap();
            assert_eq!(next.is_error, Some(false), "{at:?}: {}", text_of(&next));
        }
    }

    async fn futures_poll_once<F: std::future::Future + Unpin>(f: &mut F) -> Option<F::Output> {
        use std::task::Poll;
        std::future::poll_fn(|cx| match std::pin::Pin::new(&mut *f).poll(cx) {
            Poll::Ready(v) => Poll::Ready(Some(v)),
            Poll::Pending => Poll::Ready(None),
        })
        .await
    }
}
