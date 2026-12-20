use crate::board::{
    AppState, Board, BoardEvent, BoardEventType, SharedState, Snapshot, sanitize_filename,
    validate_board_name,
};
use crate::exec::{
    ExecError, Executor, Outcome, RunOutput, RunRequest, SAFE_MODULES, SANDBOX_BLOCKED_BUILTINS,
};
use crate::render;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use futures_core::future::BoxFuture;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::schemars;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use rmcp::{tool, tool_handler, tool_router};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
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
            .field("hook", &self.hook.as_ref().map(|_| "<hook>"))
            .finish()
    }
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            exec_timeout: Duration::from_secs(30),
            instance: Instance::Stdio,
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

/// Where outputs go besides the tool result, and how long state lives.
fn retention_posture(state: &AppState) -> String {
    let mut s = String::from(
        "Boards and Python state live in memory until the server exits; nothing is reloaded \
         after a restart.",
    );
    if let Some(gallery) = &state.gallery {
        s.push_str(&format!(
            " Boards are viewable in the gallery: {}.",
            gallery.describe()
        ));
    }
    if let Some(dir) = &state.output_dir {
        s.push_str(&format!(
            " Each render is also written to {} as <board>.png and <board>.svg.",
            dir.display()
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
}

/// One lock per board name, held for a whole whiteboard call (including
/// file output that outlives a dropped call). An entry lives only while
/// someone holds or waits for its lock.
#[derive(Default)]
struct BoardOps {
    locks: std::sync::Mutex<HashMap<String, BoardLock>>,
    /// Tests only: runs at the end of every guard's cleanup, after the map
    /// mutex is released, so a test can pause one cleanup there.
    #[cfg(test)]
    after_cleanup: Option<Box<dyn Fn() + Send + Sync>>,
    /// Tests only: an output-file write passes this gate once its files are
    /// written, still holding its lease.
    #[cfg(test)]
    files_written: Option<Arc<crate::exec::hooks::Gate>>,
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
            "{} {} {} Each board runs in its own Python worker process; a cell running longer \
             than {}s is interrupted (KeyboardInterrupt), and if it doesn't stop the worker is \
             killed and the board's Python state is lost (the next call says so).",
            WHITEBOARD_DESCRIPTION,
            options.instance.posture(),
            sandbox_posture(executor.sandboxed()),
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
        }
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
                history: Vec::new(),
            },
        );
        true
    }

    /// Make `rendered` the board's current image, pushing the old one to
    /// history. Called under the board's operation lock, after
    /// [`Self::ensure_board`], so the record exists.
    async fn publish(&self, name: &str, rendered: &Rendered, alt: &str, w: u32, h: u32) {
        const MAX_HISTORY: usize = 50;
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
            };
            board.history.push(old);
        }
        board.svg = Arc::from(rendered.svg.as_str());
        board.png = Arc::from(rendered.png.as_slice());
        board.alt = alt.to_string();
        board.width = w;
        board.height = h;
        board.updated_at = Utc::now();
    }

    // The description is completed in `new()` with the sandbox posture and
    // timeout; this static text is only its first part.
    #[tool(name = "whiteboard", description = WHITEBOARD_DESCRIPTION)]
    async fn whiteboard(
        &self,
        Parameters(params): Parameters<WhiteboardParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let _in_flight = self.in_flight.token();
        let name = params.name;
        let code = params.code;
        let w = params.width.unwrap_or(800);
        let h = params.height.unwrap_or(600);
        let alt = params.alt.unwrap_or_default();

        // Validate inputs
        if let Err(msg) = validate_board_name(&name) {
            return Ok(error_result(msg));
        }
        if w == 0 || h == 0 {
            return Ok(error_result("Width and height must be greater than zero"));
        }
        if w > 8192 || h > 8192 {
            return Ok(error_result("Width and height must be at most 8192"));
        }
        const MAX_CODE_LEN: usize = 1_000_000; // 1 MB
        if code.len() > MAX_CODE_LEN {
            return Ok(error_result(format!(
                "Code too large ({} bytes, max {MAX_CODE_LEN})",
                code.len()
            )));
        }
        const MAX_ALT_LEN: usize = 2000;
        if alt.len() > MAX_ALT_LEN {
            return Ok(error_result(format!(
                "Alt text too long ({} bytes, max {MAX_ALT_LEN})",
                alt.len()
            )));
        }

        // One whiteboard call per board at a time, across every client of
        // this server: create, run, render, publish and file output happen
        // under this lock, so boards change in the order cells ran and no
        // result is lost to a half-set-up board. Waiters queue FIFO. The
        // lease moves into the file write, which keeps it until the files
        // are written even if this call is dropped meanwhile.
        let ct = &context.ct;
        let board_op = tokio::select! {
            biased;
            _ = ct.cancelled() => return Ok(cancelled_before_running(&name)),
            guard = self.board_ops.lock(&name) => guard,
        };

        // Every board is a notebook with its own worker. Creating one that
        // exists is the common case, not an error. Creation runs on its own
        // (the executor detaches it), so a cancelled call stops waiting for
        // it but the notebook still finishes starting and is used next time.
        let created = tokio::select! {
            biased;
            _ = ct.cancelled() => return Ok(error_result(format!(
                "Cancelled by the client while board '{name}' was starting its Python \
                 worker. The cell did not run. The worker keeps starting and the next call \
                 to the board uses it."
            ))),
            r = self.executor.create(&name) => r,
        };
        match created {
            Ok(()) | Err(ExecError::AlreadyExists(_)) => {}
            Err(e) => return Ok(error_result(e.to_string())),
        }
        let new_record = self.ensure_board(&name, w, h).await;
        if let Some(hook) = &self.options.hook {
            hook(HookPoint::Created, &name, &code).await;
        }
        // An already-cancelled call never reaches the worker.
        if ct.is_cancelled() {
            return Ok(cancelled_before_running(&name));
        }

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
                return Ok(error_result(
                    "Cancelled by the client. If the cell had not started it will not run; \
                     if it was running it was sent SIGINT and will be killed if it ignores \
                     that.",
                ));
            }
            r = self.executor.run(&name, request) => r,
        };
        let result = match run {
            Ok(r) => r,
            Err(e) => return Ok(error_result(e.to_string())),
        };
        // From here on every response goes through `respond`, which puts
        // the restart notice first and keeps the cell's output.
        let report = CellReport {
            board: &name,
            result: &result,
        };

        if !result.outcome.is_ok() {
            return Ok(report.failure(failure_summary(&name, &result)));
        }
        let Some(svg) = result.svg.clone() else {
            if let Some(board) = self.state.boards.write().await.get_mut(&name) {
                board.updated_at = Utc::now();
            }
            return Ok(report.success(
                vec![],
                vec!["Code executed successfully but svg() was not called.".into()],
                vec![],
            ));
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
            Ok(Err(msg)) => return Ok(report.failure(msg)),
            Err(e) => {
                return Ok(report.failure(format!("SVG rendering crashed: {e}")));
            }
        };

        if let (Some(hook), Some(code)) = (&self.options.hook, &hook_code) {
            hook(HookPoint::BeforePublish, &name, code).await;
        }
        self.publish(&name, &rendered, &alt, w, h).await;
        let event_type = if new_record {
            BoardEventType::Created
        } else {
            BoardEventType::Updated
        };
        let _ = self.state.event_tx.send(BoardEvent {
            board_name: name.clone(),
            event_type,
        });
        let (png_path, svg_path) =
            write_output_files(self.state.output_dir.clone(), &name, &rendered, board_op).await;

        let mut header = format!("Board: {name}\nSize: {w}x{h}");
        if let Some(url) = self.state.board_url(&name) {
            header.push_str(&format!("\nGallery: {url}"));
        }
        if let Some(ref p) = png_path {
            header.push_str(&format!("\nPNG: {}", p.display()));
        }
        if let Some(ref p) = svg_path {
            header.push_str(&format!("\nSVG: {}", p.display()));
        }
        let mut trailer = vec![format!(
            "--- SVG (snippet) ---\n{}",
            snippet(&rendered.svg, 200)
        )];
        // Alt last so it's easy to copy/paste from the tool output.
        if !alt.is_empty() {
            trailer.push(format!("--- Alt ---\n{alt}"));
        }
        Ok(report.success(
            vec![ContentBlock::image(
                BASE64.encode(&rendered.png),
                "image/png",
            )],
            vec![header],
            trailer,
        ))
    }

    #[tool(
        name = "whiteboard_list",
        description = "List all active boards with their thumbnails, URLs, and metadata."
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
                    alt: b.alt.clone(),
                    png: b.png.clone(),
                })
                .collect()
        }; // read lock released

        let mut content = Vec::new();
        for b in board_data {
            let mut info = format!(
                "Board: {}\nSize: {}x{}\nCreated: {}\nUpdated: {}\nHistory: {} snapshots",
                b.name, b.width, b.height, b.created, b.updated, b.history_len,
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
                retention_posture(&self.state),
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

/// Plain statement that the notebook's Python state was lost, if it was.
fn restart_notice(name: &str, result: &RunOutput) -> Option<String> {
    let restart = result.restarted.as_ref()?;
    Some(format!(
        "NOTE: board '{name}' was restarted with a fresh Python interpreter because {}. \
         All Python state from earlier calls (variables, functions, imports) was lost; \
         this call ran in the new interpreter. The board's last rendered image is kept.",
        restart.reason
    ))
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
    svg: String,
    png: Vec<u8>,
}

/// Write `<board>.png` and `<board>.svg` to `dir`, if there is one (best
/// effort: failures are logged and the paths left out). `lease` is the
/// board's operation lock: it moves into the blocking write and is released
/// only when the files are written, so a call dropped while waiting here
/// can't let the board's next call write the same files concurrently.
async fn write_output_files(
    dir: Option<PathBuf>,
    name: &str,
    rendered: &Rendered,
    lease: BoardOpGuard,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let Some(dir) = dir else {
        drop(lease);
        return (None, None);
    };
    let safe_name = sanitize_filename(name);
    let png_file = dir.join(format!("{safe_name}.png"));
    let svg_file = dir.join(format!("{safe_name}.svg"));
    let (png, svg) = (rendered.png.clone(), rendered.svg.clone());
    #[cfg(test)]
    let gate = lease.ops.files_written.clone();
    let written = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let write = |path: PathBuf, bytes: &[u8]| match std::fs::write(&path, bytes) {
            Ok(()) => Some(path),
            Err(e) => {
                tracing::warn!("Failed to write {}: {e}", path.display());
                None
            }
        };
        let written = (write(png_file, &png), write(svg_file, svg.as_bytes()));
        #[cfg(test)]
        if let Some(gate) = &gate {
            gate.pass();
        }
        written
    })
    .await;
    written.unwrap_or_else(|e| {
        tracing::warn!("writing output files for board {name} crashed: {e}");
        (None, None)
    })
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
    Ok(Rendered { svg, png })
}

/// Every response after a cell ran is built here, so none of them can drop
/// the restart notice (always first) or what the cell printed.
struct CellReport<'a> {
    board: &'a str,
    result: &'a RunOutput,
}

impl CellReport<'_> {
    fn text(&self, lead: Vec<String>, trailer: Vec<String>) -> String {
        let mut parts: Vec<String> = restart_notice(self.board, self.result)
            .into_iter()
            .collect();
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

    /// The notice, the cell's output, then what went wrong, so the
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
    use crate::exec::hooks::Gate;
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
    fn report_puts_the_restart_notice_first_and_keeps_output() {
        let mut result = output(Outcome::Ok);
        result.restarted = Some(crate::exec::Restart {
            reason: "it crashed".into(),
        });
        result.stdout.text = "printed".into();
        let report = CellReport {
            board: "b",
            result: &result,
        };
        let r = report.failure("SVG render failed: boom".into());
        let v = serde_json::to_value(&r).unwrap();
        let text = v["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("NOTE: board 'b' was restarted"), "{text}");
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

    /// Opens the gate when dropped, so a failing test can't leave a
    /// blocking-pool thread parked in it (the runtime couldn't shut down).
    struct OpenOnDrop(Arc<Gate>);
    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// A whiteboard call dropped while its output files are being written
    /// must not release the board before the write finishes, or the next
    /// call's write could race it. The write parks at a gate once both files
    /// are written, still inside its blocking task: the board must be leased
    /// then, whenever the lease would otherwise have gone (with the dropped
    /// future, before the write, between the files), and free once the gate
    /// opens. No timing: the check is one poll of a lock that is free or not.
    #[tokio::test]
    async fn a_dropped_call_keeps_its_board_until_its_files_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(gate.clone());
        let ops = Arc::new(BoardOps {
            files_written: Some(gate.clone()),
            ..BoardOps::default()
        });
        let lease = ops.lock("b").await;
        let rendered = Rendered {
            svg: "<svg/>".into(),
            png: vec![1, 2, 3],
        };
        let mut write = Box::pin(write_output_files(
            Some(dir.path().to_path_buf()),
            "b",
            &rendered,
            lease,
        ));
        assert!(
            futures_poll_once(&mut write).await.is_none(),
            "the write can't finish before the gate opens"
        );
        drop(write);

        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while !gate.reached() {
            assert!(
                tokio::time::Instant::now() < end,
                "the write never reached the gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(std::fs::read(dir.path().join("b.png")).unwrap(), [1, 2, 3]);
        assert_eq!(std::fs::read(dir.path().join("b.svg")).unwrap(), b"<svg/>");
        let mut next = Box::pin(ops.lock("b"));
        assert!(
            futures_poll_once(&mut next).await.is_none(),
            "the board was released while its file write was still running"
        );

        gate.release();
        let next = tokio::time::timeout(Duration::from_secs(10), next).await;
        assert!(next.is_ok(), "the board is free once the write is done");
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
