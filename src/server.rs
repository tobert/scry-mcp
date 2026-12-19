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
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::schemars;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use rmcp::{tool, tool_handler, tool_router};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Deadline for each whiteboard cell.
    pub exec_timeout: Duration,
    /// Who else uses this instance; stated to models before they use it.
    pub instance: Instance,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            exec_timeout: Duration::from_secs(30),
            instance: Instance::Stdio,
        }
    }
}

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
        }
    }

    // The description is completed in `new()` with the sandbox posture and
    // timeout; this static text is only its first part.
    #[tool(name = "whiteboard", description = WHITEBOARD_DESCRIPTION)]
    async fn whiteboard(
        &self,
        Parameters(params): Parameters<WhiteboardParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let name = params.name;
        let code = params.code;
        let w = params.width.unwrap_or(800);
        let h = params.height.unwrap_or(600);
        let alt = params.alt.unwrap_or_default();

        // Validate inputs
        if let Err(msg) = validate_board_name(&name) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(msg)]));
        }
        if w == 0 || h == 0 {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "Width and height must be greater than zero",
            )]));
        }
        if w > 8192 || h > 8192 {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "Width and height must be at most 8192",
            )]));
        }
        const MAX_CODE_LEN: usize = 1_000_000; // 1 MB
        if code.len() > MAX_CODE_LEN {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Code too large ({} bytes, max {MAX_CODE_LEN})",
                code.len()
            ))]));
        }
        const MAX_ALT_LEN: usize = 2000;
        if alt.len() > MAX_ALT_LEN {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Alt text too long ({} bytes, max {MAX_ALT_LEN})",
                alt.len()
            ))]));
        }

        // Every board is a notebook with its own worker. Creating one that
        // exists is the common case, not an error.
        let is_new_board = match self.executor.create(&name).await {
            Ok(()) => true,
            Err(ExecError::AlreadyExists(_)) => false,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    e.to_string(),
                )]));
            }
        };
        if is_new_board {
            let now = Utc::now();
            self.state
                .boards
                .write()
                .await
                .entry(name.clone())
                .or_insert_with(|| Board {
                    name: name.clone(),
                    width: w,
                    height: h,
                    svg: String::new(),
                    png: Vec::new(),
                    alt: String::new(),
                    created_at: now,
                    updated_at: now,
                    history: Vec::new(),
                });
        }

        let request = RunRequest::new(code, self.options.exec_timeout)
            .with_global("WIDTH", w)
            .with_global("HEIGHT", h);
        // A client cancellation drops the run, which interrupts this cell
        // (or skips it, if still queued behind another call to the board).
        let run = tokio::select! {
            r = self.executor.run(&name, request) => r,
            _ = context.ct.cancelled() => {
                tracing::info!(board = %name, "whiteboard call cancelled by the client");
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "Cancelled by the client. If the cell was queued it will not run; if it \
                     was running it was sent SIGINT and will be killed if it ignores that.",
                )]));
            }
        };
        let result = match run {
            Ok(r) => r,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    e.to_string(),
                )]));
            }
        };
        // Said first in every response after a restart, success or not.
        let restart_note = restart_notice(&name, &result);
        let with_note = |mut parts: Vec<String>| {
            if let Some(note) = &restart_note {
                parts.insert(0, note.clone());
            }
            parts.join("\n\n")
        };

        if !result.outcome.is_ok() {
            let text = with_note(vec![failure_report(&name, &result)]);
            return Ok(CallToolResult::error(vec![ContentBlock::text(text)]));
        }

        // If no SVG was produced, return stdout-only result
        let svg_content = match result.svg.clone() {
            Some(svg) => svg,
            None => {
                let mut parts = vec![String::from(
                    "Code executed successfully but svg() was not called.",
                )];
                parts.extend(output_sections(&result));
                if let Some(board) = self.state.boards.write().await.get_mut(&name) {
                    board.updated_at = Utc::now();
                }
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    with_note(parts),
                )]));
            }
        };

        // Validate the SVG is well-formed XML before doing anything else with
        // it. This catches model mistakes (unescaped &, `--` in comments,
        // unclosed tags) with a clearer error than the renderer would give.
        if let Err(e) = render::validate_xml(&svg_content) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )]));
        }

        // Inject <desc> into the SVG so the alt text travels with the asset.
        let final_svg = if alt.is_empty() {
            svg_content
        } else {
            match render::inject_svg_desc(&svg_content, &alt) {
                Ok(s) => s,
                Err(e) => {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        e.to_string(),
                    )]));
                }
            }
        };

        // Render SVG to PNG
        let png_bytes = match render::svg_to_png(&final_svg) {
            Ok(png) => png,
            Err(e) => {
                // Render errors are also tool-level so the model can fix its SVG
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "SVG render failed: {e}"
                ))]));
            }
        };

        // Inject PNG iTXt Description chunk so the alt text rides along in
        // image metadata too (visible in `exiftool`, screen readers, etc.).
        let png_bytes = if alt.is_empty() {
            png_bytes
        } else {
            render::inject_png_itxt(&png_bytes, "Description", &alt)
        };

        let png_base64 = BASE64.encode(&png_bytes);

        // Clone bytes for file output before the board lock takes ownership
        let png_for_file = if self.state.output_dir.is_some() {
            Some(png_bytes.clone())
        } else {
            None
        };

        // Store results in board (board always exists — created in get-or-create above)
        let now = Utc::now();
        {
            let mut boards = self.state.boards.write().await;
            if let Some(board) = boards.get_mut(&name) {
                if !board.svg.is_empty() {
                    const MAX_HISTORY: usize = 50;
                    if board.history.len() >= MAX_HISTORY {
                        board.history.remove(0);
                    }
                    board.history.push(Snapshot {
                        svg: board.svg.clone(),
                        png: board.png.clone(),
                        alt: board.alt.clone(),
                        timestamp: board.updated_at,
                    });
                }
                board.svg = final_svg.clone();
                board.png = png_bytes;
                board.alt = alt.clone();
                board.width = w;
                board.height = h;
                board.updated_at = now;
            }
        }

        // Broadcast event
        let event_type = if is_new_board {
            BoardEventType::Created
        } else {
            BoardEventType::Updated
        };
        let _ = self.state.event_tx.send(BoardEvent {
            board_name: name.clone(),
            event_type,
        });

        // Write files to output_dir if configured (best-effort)
        let mut png_path = None;
        let mut svg_path = None;
        if let Some(ref dir) = self.state.output_dir {
            let safe_name = sanitize_filename(&name);
            let png_file = dir.join(format!("{safe_name}.png"));
            let svg_file = dir.join(format!("{safe_name}.svg"));
            match std::fs::write(&png_file, png_for_file.as_ref().unwrap()) {
                Ok(()) => png_path = Some(png_file),
                Err(e) => tracing::warn!("Failed to write {}: {e}", png_file.display()),
            }
            match std::fs::write(&svg_file, &final_svg) {
                Ok(()) => svg_path = Some(svg_file),
                Err(e) => tracing::warn!("Failed to write {}: {e}", svg_file.display()),
            }
        }

        // Build response
        let svg_snippet = if final_svg.len() > 200 {
            let mut end = 200;
            while end > 0 && !final_svg.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...", &final_svg[..end])
        } else {
            final_svg
        };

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

        let mut text_parts = vec![header];
        text_parts.extend(output_sections(&result));
        text_parts.push(format!("--- SVG (snippet) ---\n{svg_snippet}"));
        // Alt last so it's easy to copy/paste from the tool output.
        if !alt.is_empty() {
            text_parts.push(format!("--- Alt ---\n{alt}"));
        }

        Ok(CallToolResult::success(vec![
            ContentBlock::image(png_base64, "image/png"),
            ContentBlock::text(with_note(text_parts)),
        ]))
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
            png: Vec<u8>,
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

/// The error text for a cell that didn't succeed. Output comes first, then
/// what happened, so the explanation is never buried.
fn failure_report(name: &str, result: &RunOutput) -> String {
    let mut parts = output_sections(result);
    let summary = match &result.outcome {
        Outcome::Ok => unreachable!("failure_report is only called for failures"),
        Outcome::Error { traceback } => {
            if parts.is_empty() {
                return format!("Python error: {traceback}");
            }
            format!("--- error ---\n{traceback}")
        }
        Outcome::Interrupted { cause, traceback } => {
            let mut s = format!(
                "Execution interrupted: {} and the cell was stopped with SIGINT \
                 (KeyboardInterrupt). Board '{name}' is still alive and keeps its Python \
                 state, including anything the cell changed before it stopped.",
                cause.describe()
            );
            if let Some(tb) = traceback {
                s.push_str(&format!("\n--- error ---\n{tb}"));
            }
            s
        }
        Outcome::Killed { cause, grace } => format!(
            "Execution killed: {} and the cell did not stop within {}s of SIGINT, so its \
             worker process group was killed (SIGKILL). Board '{name}' lost all of its \
             Python state; the next call starts a fresh interpreter.",
            cause.describe(),
            grace.as_secs_f64()
        ),
        Outcome::Crashed { status } => format!(
            "The Python worker for board '{name}' exited unexpectedly ({status}). All of \
             the board's Python state is lost; the next call starts a fresh interpreter."
        ),
    };
    parts.push(summary);
    parts.join("\n")
}
