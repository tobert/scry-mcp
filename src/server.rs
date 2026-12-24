//! The MCP tools: `scry_cell` (a cell in a notebook), `whiteboard_write` (a
//! cell that publishes an SVG board), `notebook_close`, and in [`boards`]
//! `whiteboard_view`, `whiteboard_list` and `whiteboard_delete`.
//!
//! Every notebook is bound to a loadout ([`crate::loadout`]) when it is
//! created, and runs in its own worker process ([`crate::exec`]). Both cell
//! tools go through [`ScryServer::execute`]: one per-notebook lock from
//! binding to the cell log, outputs and board versions written through to
//! the archive before anyone sees them, and every response for a numbered
//! cell built by [`report::CellReport`] and logged by
//! [`ScryServer::conclude`].

mod boards;
mod report;

pub use boards::{DeleteParams, ViewParams};
pub use report::{BoardInfo, CellInfo, OutputInfo, PythonResult, Truncated};

use crate::archive::{
    Archive, BoardRef, CellEntry, CellStatus, Loaded, NewVersion, NotebookHistory, SavedVersion,
};
use crate::board::{
    AppState, Board, BoardEvent, BoardEventType, SharedState, Snapshot, Source, validate_board_name,
};
use crate::display::{self, Budget, Output, Usage};
use crate::exec::{Dropped, ExecError, Executor, Namespace, RunRequest, SANDBOX_BLOCKED_BUILTINS};
use crate::loadout::{LoadoutSet, Status};
use crate::render;
use crate::skills::{Skills, guide_uri};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use futures_core::future::BoxFuture;
use report::{CellReport, Reset, error_result, failure_summary, namespace_notice};
use rmcp::handler::server::tool::{ToolCallContext, ToolRouter};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetSkillRequestParams,
    GetSkillResult, Implementation, ListResourcesResult, ListSkillsResult, MetaObject,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities,
    ServerConfig, ToolAnnotations,
};
use rmcp::schemars;
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use rmcp::{tool, tool_handler, tool_router};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WhiteboardParams {
    /// Board name; also its notebook, so `scry_cell` shares its variables.
    pub name: String,
    // Its description is set in `ScryServer::new`.
    pub code: String,
    /// WIDTH in the cell (default 800).
    pub width: Option<u32>,
    /// HEIGHT in the cell (default 600).
    pub height: Option<u32>,
    /// Alt text, stored in the SVG and PNG. At most 2000 bytes.
    pub alt: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct PythonParams {
    /// Notebook name.
    pub notebook: String,
    /// Python. End the last line with `;` to hide its value.
    pub code: String,
    // `loadout` and `timeout_s`: schemas set in `ScryServer::new`.
    pub loadout: Option<String>,
    pub timeout_s: Option<u64>,
    /// Start over in a fresh namespace first.
    pub restart: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct NotebookCloseParams {
    /// Notebook name.
    pub notebook: String,
}

/// Longest `timeout_s` a `scry_cell` call may ask for.
pub const MAX_TIMEOUT_S: u64 = 3600;

/// Server settings that aren't part of the board store or the executor.
#[derive(Clone)]
pub struct ServerOptions {
    /// Deadline for each cell (`scry_cell` may ask for another).
    pub exec_timeout: Duration,
    /// Who else uses this instance; stated to models before they use it.
    pub instance: Instance,
    /// Where cells and board versions are archived, if anywhere. Load what
    /// it held with [`ScryServer::restore`].
    pub archive: Option<Arc<Archive>>,
    /// Every loadout, probed or not.
    pub loadouts: Arc<LoadoutSet>,
    /// The loadout of a new notebook when a call names none (and always for
    /// `whiteboard_write`). Must be in `loadouts`.
    pub default_loadout: String,
    /// Tests only: awaited at fixed points of every cell call, so a test
    /// can hold one call there while another proceeds.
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
            .field("loadouts", &self.loadouts)
            .field("default_loadout", &self.default_loadout)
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
            loadouts: Arc::new(LoadoutSet::builtin()),
            default_loadout: crate::loadout::DEFAULT_LOADOUT.to_string(),
            hook: None,
        }
    }
}

/// Where a cell call awaits [`ServerOptions::hook`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPoint {
    /// The notebook exists (created by this call or an earlier one).
    Created,
    /// The SVG is rendered; the board is about to be updated.
    BeforePublish,
    /// The board's new version is saved in the archive (if there is one)
    /// and not yet published.
    Archived,
    /// A deletion is recorded in the archive (if there is one) and the
    /// board is not yet removed from memory.
    Deleting,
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
            "Archive: ON, in {}. Every cell (code, output, status), everything a cell displays, \
             and every published board version is written to disk there and kept; nothing is \
             deleted automatically, so anything a cell prints is retained. Archived boards are \
             shown again after a restart, except deleted ones. Python state is never restored: after a restart, or \
             when a notebook's worker dies, its namespace starts empty, and that call's result \
             says so and names its cell log so you can re-run what you need.",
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

/// One line on how Python is confined, computed from the executor's
/// config and the default loadout, so the model is never told something
/// untrue.
fn sandbox_posture(sandboxed: bool, loadouts: &LoadoutSet, default: &str) -> String {
    if sandboxed {
        let allow = loadouts
            .get(default)
            .map(|l| {
                // Declared order first (the `svg` loadout's reads like the
                // classic whiteboard list), then preloaded extras.
                let mut names: Vec<String> = l.allow.clone();
                for p in &l.preload {
                    if !names.iter().any(|n| n == p.top_level()) {
                        names.push(p.top_level().to_string());
                    }
                }
                names.join(", ")
            })
            .unwrap_or_default();
        format!(
            "Python sandbox: ON (advisory, not a security boundary). `import` accepts only the \
             notebook's loadout allowlist (the default loadout {default} allows: {allow}). {} \
             are disabled. Loadouts with unrestricted imports are refused. Allowed modules \
             can still write files and reach the network (numpy and pandas file and URL I/O, \
             for example), with the server's user privileges, so treat a cell as able to \
             change files and contact other systems.",
            SANDBOX_BLOCKED_BUILTINS
                .iter()
                .map(|b| format!("{b}()"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        "Python sandbox: OFF. Code runs as unrestricted Python with the server's user \
         privileges in every loadout: any installed module can be imported, and files, \
         network and subprocesses are available."
            .to_string()
    }
}

/// The first sentence of a loadout description.
fn first_sentence(s: &str) -> &str {
    match s.find(". ") {
        Some(i) => &s[..=i],
        None => s,
    }
}

/// `name (default): description [UNAVAILABLE: why] | ...`.
fn loadout_list(loadouts: &LoadoutSet, sandboxed: bool, default: &str) -> String {
    loadouts
        .iter()
        .map(|l| {
            let mut s = l.name.clone();
            if l.name == default {
                s.push_str(" (default)");
            }
            s.push_str(&format!(": {}", first_sentence(&l.description)));
            match loadouts.status(&l.name, sandboxed) {
                Some(Status::Unavailable(why)) => s.push_str(&format!(" UNAVAILABLE: {why}.")),
                Some(Status::Unchecked) => s.push_str(" (not checked at startup)"),
                _ => {}
            }
            s
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Drop what costs a model context and tells it nothing: `$schema`, titles,
/// numeric formats and zero minimums; for `input` schemas also the `null`
/// of an optional parameter.
fn compact_schema(schema: &mut serde_json::Map<String, serde_json::Value>, input: bool) {
    use serde_json::Value;
    fn walk(map: &mut serde_json::Map<String, Value>, input: bool) {
        // Keys of `properties` and `$defs` are names, not keywords.
        for (key, value) in map.iter_mut() {
            match value {
                Value::Object(named) if key == "properties" || key == "$defs" => {
                    for schema in named.values_mut().filter_map(Value::as_object_mut) {
                        walk(schema, input);
                    }
                }
                Value::Object(inner) => walk(inner, input),
                Value::Array(items) => {
                    for inner in items.iter_mut().filter_map(Value::as_object_mut) {
                        walk(inner, input);
                    }
                }
                _ => {}
            }
        }
        map.remove("$schema");
        map.remove("title");
        map.remove("format");
        if map.get("minimum").and_then(Value::as_u64) == Some(0) {
            map.remove("minimum");
        }
        if input
            && let Some(Value::Array(types)) = map.get("type")
            && let [only] = &types.iter().filter(|t| *t != "null").collect::<Vec<_>>()[..]
        {
            let only = (*only).clone();
            map.insert("type".into(), only);
        }
    }
    walk(schema, input);
}

/// Replace one parameter's schema in `tool`'s input schema.
fn set_property(
    router: &mut ToolRouter<ScryServer>,
    tool: &str,
    property: &str,
    schema: serde_json::Value,
) {
    let attr = &mut router
        .map
        .get_mut(tool)
        .unwrap_or_else(|| panic!("the {tool} tool is registered"))
        .attr;
    Arc::make_mut(&mut attr.input_schema)
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
        .unwrap_or_else(|| panic!("{tool}'s input schema has properties"))
        .insert(property.into(), schema);
}

#[derive(Clone)]
pub struct ScryServer {
    tool_router: ToolRouter<Self>,
    state: SharedState,
    executor: Arc<dyn Executor>,
    options: ServerOptions,
    instructions: Arc<str>,
    skills: Arc<Skills>,
    /// What `scry.guide` offers in every notebook.
    guides: Arc<[(String, String)]>,
    /// Shared by every clone, so every client of the instance.
    board_ops: Arc<BoardOps>,
    /// Every tool call in progress that touches a notebook (shared by every
    /// clone), so shutdown can wait for them.
    in_flight: TaskTracker,
    /// Cell numbering and namespace freshness per notebook (shared by every
    /// clone). Read and written only under the notebook's [`BoardOps`] lock.
    notebooks: Arc<Mutex<HashMap<String, NotebookState>>>,
}

/// Why this server created a notebook's latest namespace (its worker),
/// for the notice that tells the model its state is gone. A namespace that
/// replaced a dead worker carries its own reason
/// ([`Namespace::restart_reason`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fresh {
    /// Nothing has run in this server process yet.
    Start,
    /// `notebook_close` stopped its worker.
    Closed,
    /// A call asked for `restart: true`.
    Requested,
}

/// What the server tracks about a notebook between calls. Namespaces are
/// the executor's ([`Executor::namespace`], persistent across runs); the
/// server compares them with what it has seen and what it has told the
/// model, so a change seen only by a cancelled call is still reported.
#[derive(Debug, Clone, Copy)]
struct NotebookState {
    history: NotebookHistory,
    /// Why the latest namespace this server created was created.
    why: Fresh,
    /// The latest namespace a cell is known to have run in (been
    /// delivered to, however it ended).
    ran_in: Option<u64>,
    /// Cells ran in some namespace before `ran_in`: in this process, or
    /// in an earlier one (restored from the archive). Its state is gone.
    ran_before: bool,
    /// The namespace the last answered result (not cancelled) ran in: what
    /// the model knows about. A namespace it doesn't know about gets a
    /// notice in the next answered result.
    told: Option<u64>,
}

impl Default for NotebookState {
    fn default() -> Self {
        Self {
            history: NotebookHistory::default(),
            why: Fresh::Start,
            ran_in: None,
            ran_before: false,
            told: None,
        }
    }
}

/// Where a numbered cell ran, as far as the log and the model are told.
#[derive(Debug, Default)]
struct NamespaceReport {
    /// The cell was the first to run in its namespace.
    new_namespace: bool,
    /// Why its namespace replaced a dead worker's, if it was the first.
    restart_reason: Option<String>,
    /// For the model, if its namespace isn't the one it last knew.
    notice: Option<String>,
    /// To commit if the result reaches the model.
    ack: Option<Ack>,
}

/// A namespace a result described, to mark as told once the result is
/// delivered ([`ScryServer::acknowledge`]).
#[derive(Debug, Clone, Copy)]
struct Ack(u64);

/// What the numbered part of a cell call hands back to the call: the
/// result, the acknowledgement to commit if it is delivered, and the
/// call's lease, held until then.
struct Finished {
    result: CallToolResult,
    ack: Option<Ack>,
    lease: Option<BoardOpGuard>,
}

/// One lock per notebook (board) name, held for a whole tool call. An
/// entry lives only while someone holds or waits for its lock.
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

/// Run blocking archive work `work` while holding `lease`, a cell call's
/// lease on its notebook. The lease moves into the blocking task and comes
/// back with the result: if the call is dropped mid-write (the client went
/// away), the notebook stays leased until the write is done, so the next
/// call can't write the board's next version, its outputs or its cell log
/// line beside it. A panic in `work` is caught and is an error like any
/// other, so the lease comes back then too.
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

/// What `scry_cell` used to be called. Still accepted, but not listed: in a
/// shell that runs MCP tools as commands it names the host's interpreter.
const OLD_CELL_TOOL: &str = "python";

/// Which tool a cell came from: shapes the response and the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Whiteboard,
    Python,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Whiteboard => "whiteboard_write",
            Tool::Python => "scry_cell",
        }
    }

    /// What its messages call the notebook.
    fn noun(self) -> &'static str {
        match self {
            Tool::Whiteboard => "board",
            Tool::Python => "notebook",
        }
    }
}

/// One cell call, from either tool.
struct CellCall {
    tool: Tool,
    notebook: String,
    code: String,
    loadout: Option<String>,
    restart: bool,
    timeout: Duration,
    /// `whiteboard_write`'s canvas: `WIDTH`/`HEIGHT` in the cell. The board's size
    /// is the published image's, whatever these are.
    canvas: Option<(u32, u32)>,
    alt: String,
}

/// The board a cell published.
struct Published {
    rendered: Rendered,
    version: u64,
    size: (u32, u32),
    saved: Option<SavedVersion>,
    /// Its PNG, to be fitted to the inline budget.
    image: Output,
}

#[tool_router]
impl ScryServer {
    pub fn new(state: SharedState, executor: Arc<dyn Executor>, options: ServerOptions) -> Self {
        assert!(
            options.loadouts.get(&options.default_loadout).is_some(),
            "the default loadout {:?} is not among the loadouts",
            options.default_loadout
        );
        let sandboxed = executor.sandboxed();
        let loadouts = &options.loadouts;
        let default = &options.default_loadout;
        let timeout = options.exec_timeout.as_secs();
        let archived = options.archive.is_some();
        // The posture is stated once, in the instructions; a tool repeats
        // only the warning that matters before touching a shared instance.
        let shared = match options.instance {
            Instance::Shared { .. } => {
                " SHARED instance: other clients see and can change boards; no secrets."
            }
            Instance::Stdio => "",
        };
        let mut tool_router = Self::tool_router() + Self::board_tool_router();

        // Destructive and open-world whatever the sandbox says: it is
        // advisory, and allowed libraries can still write files and reach
        // the network (numpy/pandas file and URL I/O, io in `plot`).
        let effects = ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(false)
            .open_world(true);
        let reads = ToolAnnotations::new().read_only(true).open_world(false);
        // Destroys something once; asking again changes nothing more.
        let removes = ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(true)
            .open_world(false);

        let close_keeps = if archived {
            "its board and archive stay"
        } else {
            "its board stays"
        };
        let delete_keeps = if archived {
            "Its archived versions are kept, and drawing on the name again brings it back."
        } else {
            "There is no archive here, so its images are lost."
        };
        let tools = [
            (
                "notebook_close",
                "Close a notebook",
                format!(
                    "Stop a scry notebook's Python worker to free its slot. Its variables are lost; \
                     {close_keeps}."
                ),
                removes.clone(),
            ),
            (
                "scry_cell",
                "Run Python",
                "Run Python in a persistent scry notebook; the last expression and display() output \
                 come back, and only svg(markup) publishes to the board of the same name. \
                 scry.guide() returns the loadout's guide."
                    .to_string(),
                effects.clone(),
            ),
            (
                "whiteboard_delete",
                "Delete a board",
                format!("Remove a scry board from the list and gallery. {delete_keeps}"),
                removes,
            ),
            (
                "whiteboard_list",
                "List boards",
                "List scry boards, one line each, most recently updated first.".to_string(),
                reads.clone(),
            ),
            (
                "whiteboard_view",
                "View a board",
                "Look at a scry board without running anything: its image, version, size and alt."
                    .to_string(),
                reads,
            ),
            (
                "whiteboard_write",
                "Draw on a board",
                "Draw a diagram, chart or picture on a scry whiteboard: Python that calls \
                 svg(markup). Returns the rendered PNG. The board takes the SVG's own size, so put \
                 WIDTH and HEIGHT on its root. For a guide, run scry.guide() with scry_cell."
                    .to_string(),
                effects,
            ),
        ];
        for (name, title, description, annotations) in tools {
            let tool = &mut tool_router
                .map
                .get_mut(name)
                .unwrap_or_else(|| panic!("the {name} tool is registered"))
                .attr;
            tool.title = Some(title.into());
            tool.description = Some(format!("{description}{shared}").into());
            tool.annotations = Some(annotations);
            compact_schema(Arc::make_mut(&mut tool.input_schema), true);
        }

        // What a new board has preimported is the default loadout's, which
        // depends on configuration (--default-loadout, user loadouts).
        let preimported = loadouts
            .get(default)
            .map(|l| {
                let binds: Vec<&str> = l.preload.iter().map(|p| p.binds()).collect();
                if binds.is_empty() {
                    "nothing".to_string()
                } else {
                    binds.join(", ")
                }
            })
            .expect("the default loadout exists (checked above)");
        set_property(
            &mut tool_router,
            "whiteboard_write",
            "code",
            serde_json::json!({
                "type": "string",
                "description": format!(
                    "Python that calls svg(markup). Variables persist per board. A new board has \
                     preimported ({default} loadout): {preimported}."
                ),
            }),
        );
        // The loadout parameter lists what can be used here.
        let choices = loadouts
            .names()
            .iter()
            .map(|name| match loadouts.status(name, sandboxed) {
                Some(Status::Unavailable(_)) => format!("{name} (unavailable)"),
                _ => name.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        set_property(
            &mut tool_router,
            "scry_cell",
            "loadout",
            serde_json::json!({
                "type": "string",
                "enum": loadouts.usable_names(sandboxed),
                "description": format!(
                    "Preloaded modules for a new notebook, default {default}: {choices}."
                ),
            }),
        );
        set_property(
            &mut tool_router,
            "scry_cell",
            "timeout_s",
            serde_json::json!({
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_TIMEOUT_S,
                "description": format!("Seconds before the cell is interrupted (default {timeout})."),
            }),
        );
        let py = &mut tool_router
            .map
            .get_mut("scry_cell")
            .expect("the scry_cell tool is registered")
            .attr;
        let mut output =
            (*rmcp::handler::server::common::schema_for_output::<PythonResult>()).clone();
        compact_schema(&mut output, false);
        py.output_schema = Some(Arc::new(output));

        let skills = Skills::new(loadouts, sandboxed);
        let guides = loadouts.guides(sandboxed).into();
        // Not offered if the default loadout can't run.
        let uri = guide_uri(default);
        let resource = match skills.read(&uri) {
            Ok(_) => format!(", also served as the skill and resource {uri}"),
            Err(_) => String::new(),
        };
        // Only what a model needs before its first call; the guides hold
        // the rest. Clients may not show any of this, so the tool
        // descriptions have to lead to the guides on their own.
        let instructions = format!(
            "Scry is a whiteboard and scratch space.\n\
             - Draw: `whiteboard_write` runs Python that calls svg(markup) and returns the \
             rendered PNG. Write to the same name to revise; `whiteboard_view` shows earlier \
             versions.\n\
             - Compute: `scry_cell` runs Python in a named notebook whose variables persist. A \
             board is the notebook of the same name, so they share variables. Cells are \
             interrupted after {timeout}s (`scry_cell` takes timeout_s).\n\
             - Learn: scry.guide() in a `scry_cell` cell returns its loadout's guide{resource}. \
             Read it before your first drawing: it covers sizing text and fixing layouts.\n\
             Loadouts: {}\n\n{}\n{}\n{}",
            loadout_list(loadouts, sandboxed, default),
            options.instance.posture(),
            sandbox_posture(sandboxed, loadouts, default),
            retention_posture(&state, options.archive.as_deref()),
        );
        Self {
            tool_router,
            state,
            executor,
            options,
            instructions: instructions.into(),
            skills: skills.into(),
            guides,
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
        self.state.deleted.lock().unwrap().extend(loaded.deleted);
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
                    // Those cells ran in a process that is gone.
                    ran_before: history.cells > 0,
                    ..NotebookState::default()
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

    /// Stop `notebook`'s worker because of `why` (a close, or a requested
    /// restart), and record `why` for the next namespace. Runs as a task
    /// of its own that owns the call's lease: the executor's teardown goes
    /// on if the call is dropped, and so does the record of why, before
    /// the next call on the notebook gets in. The lease comes back if the
    /// call is still there.
    async fn drop_notebook_for(
        &self,
        notebook: &str,
        why: Fresh,
        lease: BoardOpGuard,
    ) -> (Result<Dropped, ExecError>, BoardOpGuard) {
        let server = self.clone();
        let name = notebook.to_string();
        let task = self.in_flight.spawn(async move {
            let dropped = server.executor.drop_notebook(&name).await;
            if dropped.is_ok() {
                server.mark_fresh(&name, why);
            }
            (dropped, lease)
        });
        match task.await {
            Ok(r) => r,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => panic!("a notebook's teardown task was cancelled: {e}"),
        }
    }

    /// The notebook's namespace is gone, because of `why`; the next one
    /// this server creates is new for that reason.
    fn mark_fresh(&self, notebook: &str, why: Fresh) {
        self.notebooks
            .lock()
            .unwrap()
            .entry(notebook.to_string())
            .or_default()
            .why = why;
    }

    /// Where cell `cell_id` ran, from the executor's namespace `ns` as it
    /// is after the cell's run (or, for a cancelled cell, after it
    /// settled). `answered`: the result is meant for the model (the cell
    /// wasn't cancelled), so it gets the notice and an acknowledgement to
    /// commit ([`Self::acknowledge`]) if it is delivered. Nothing here marks
    /// the model as told: the call may still be dropped or cancelled before
    /// its result goes back. `earlier` is how many cells the notebook had
    /// before this one.
    fn observe_namespace(
        &self,
        noun: &str,
        name: &str,
        cell_id: &str,
        ns: Option<Namespace>,
        answered: bool,
        earlier: u64,
    ) -> NamespaceReport {
        // Gone from the executor (it is shutting down): nothing to say.
        let Some(ns) = ns else {
            return NamespaceReport::default();
        };
        let Some(first) = ns.first_cell.as_deref() else {
            // Nothing has run in it, this cell included: nothing to tell yet.
            return NamespaceReport::default();
        };
        let new_namespace = first == cell_id;
        let mut notebooks = self.notebooks.lock().unwrap();
        let state = notebooks.entry(name.to_string()).or_default();
        if state.ran_in != Some(ns.id) {
            state.ran_before |= state.ran_in.is_some();
            state.ran_in = Some(ns.id);
        }
        let mut notice = None;
        let mut ack = None;
        if answered {
            if state.told != Some(ns.id) && (ns.restart_reason.is_some() || state.ran_before) {
                let reset = match &ns.restart_reason {
                    Some(reason) => Reset::Died(reason),
                    None => Reset::Fresh(state.why),
                };
                let since = (!new_namespace).then_some(first);
                notice = Some(namespace_notice(
                    noun,
                    name,
                    reset,
                    since,
                    earlier,
                    self.options.archive.as_deref(),
                ));
            }
            ack = Some(Ack(ns.id));
        }
        NamespaceReport {
            new_namespace,
            restart_reason: if new_namespace {
                ns.restart_reason.clone()
            } else {
                None
            },
            notice,
            ack,
        }
    }

    /// The model has the result that described namespace `ack`: later
    /// results in it need no notice. Called by [`Self::execute`] only when
    /// it hands a result to a live (not cancelled) request, under the
    /// call's lease, so no other cell on the notebook can come between.
    fn acknowledge(&self, notebook: &str, Ack(id): Ack) {
        self.notebooks
            .lock()
            .unwrap()
            .entry(notebook.to_string())
            .or_default()
            .told = Some(id);
    }

    /// Append `entry` to the cell log (if this instance archives), and put
    /// the cell id in the result's `_meta`. `entry.duration_ms` is the
    /// executor's measure of the run when there was one; otherwise the
    /// caller sets the wall-clock time. A failed append makes the
    /// result an error that says what wasn't saved.
    ///
    /// `lease` is the call's lease on the notebook; it is held until the
    /// append is done, even if this call is dropped first (see
    /// [`archive_write`]). `None` only if an earlier archive write lost it,
    /// and then nothing is appended: the log's order is kept by the lease.
    async fn conclude(
        &self,
        lease: Option<BoardOpGuard>,
        mut entry: CellEntry,
        mut result: CallToolResult,
    ) -> (CallToolResult, Option<BoardOpGuard>) {
        entry.finished_at = Utc::now();
        let mut meta = MetaObject::new();
        meta.0.insert(
            "scry/cell".into(),
            serde_json::json!({
                "id": entry.id,
                "notebook": entry.notebook,
                "cell": entry.cell,
                "status": entry.status,
                "loadout": entry.loadout,
            }),
        );
        result.meta = Some(meta);
        let Some(archive) = self.options.archive.clone() else {
            return (result, lease);
        };
        let id = entry.id.clone();
        let (failure, lease) = match lease {
            Some(lease) => match archive_write(lease, move || archive.append_cell(&entry)).await {
                Ok((_, lease)) => return (result, Some(lease)),
                Err(failed) => failed,
            },
            None => (
                "the notebook's lease was lost when an earlier archive write for this cell \
                 never ran, so the entry could not be appended in order"
                    .to_string(),
                None,
            ),
        };
        tracing::error!(cell = %id, "cell log entry NOT saved: {failure}");
        result.is_error = Some(true);
        let msg = format!(
            "ARCHIVE ERROR: cell {id} ran as reported above, but its cell log entry was NOT \
             saved: {failure}"
        );
        if let Some(notices) = result
            .structured_content
            .as_mut()
            .and_then(|sc| sc.get_mut("notices"))
            .and_then(|n| n.as_array_mut())
        {
            notices.push(msg.clone().into());
        }
        result.content.push(ContentBlock::text(msg));
        (result, lease)
    }

    /// The tool calls in progress, across every clone.
    pub fn in_flight(&self) -> TaskTracker {
        self.in_flight.clone()
    }

    /// Make `rendered` the board's current image, pushing the old one to
    /// history; the first publish creates the board (there is no board
    /// record until then). Called under the board's operation lock. `saved`
    /// is the archived version, if there is an archive; otherwise versions
    /// are numbered in memory. Returns the version number and whether this
    /// created the board.
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        name: &str,
        rendered: &Rendered,
        alt: &str,
        (w, h): (u32, u32),
        saved: Option<&SavedVersion>,
        at: chrono::DateTime<Utc>,
        source: Source,
    ) -> (u64, bool) {
        const MAX_HISTORY: usize = crate::archive::MEMORY_HISTORY;
        let mut boards = self.state.boards.write().await;
        // Writing to a deleted board's name continues its numbering.
        let earlier = self.state.deleted.lock().unwrap().remove(name);
        let (board, created) = match boards.entry(name.to_string()) {
            Entry::Vacant(slot) => {
                let board = slot.insert(Board {
                    name: name.to_string(),
                    width: w,
                    height: h,
                    svg: rendered.svg.clone(),
                    png: rendered.png.clone(),
                    alt: alt.to_string(),
                    created_at: at,
                    updated_at: at,
                    version: earlier.unwrap_or(0),
                    source: Some(source),
                    history: Vec::new(),
                });
                (board, true)
            }
            Entry::Occupied(slot) => {
                let board = slot.into_mut();
                if board.history.len() >= MAX_HISTORY {
                    board.history.remove(0);
                }
                let old = Snapshot {
                    svg: std::mem::replace(&mut board.svg, rendered.svg.clone()),
                    png: std::mem::replace(&mut board.png, rendered.png.clone()),
                    alt: std::mem::replace(&mut board.alt, alt.to_string()),
                    timestamp: board.updated_at,
                    version: board.version,
                    // With an archive, older versions' code is in the log.
                    source: board.source.take().filter(|_| saved.is_none()),
                };
                board.source = Some(source);
                board.history.push(old);
                board.width = w;
                board.height = h;
                board.updated_at = at;
                (board, false)
            }
        };
        board.version = saved.map_or(board.version + 1, |s| s.version);
        (board.version, created)
    }

    /// Durably save `rendered` as the next version of board `name`, if this
    /// instance archives. `lease` (the call's lease on the notebook) is held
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
    ) -> Result<(Option<SavedVersion>, BoardOpGuard), (SaveFailure, Option<BoardOpGuard>)> {
        let Some(archive) = self.options.archive.clone() else {
            return Ok((None, lease));
        };
        let board_created_at = self
            .state
            .boards
            .read()
            .await
            .get(name)
            // A board's first version: [`Self::publish`] creates it with
            // the same `at`, under the same lock.
            .map_or(at, |b| b.created_at);
        let (name, svg, png, alt) = (
            name.to_string(),
            rendered.svg.clone(),
            rendered.png.clone(),
            alt.to_string(),
        );
        let (saved, lease) = archive_write(lease, move || {
            let saved = archive.save_board_version(&NewVersion {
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
            });
            // Written but maybe not durable is not "not saved".
            match saved {
                Ok(saved) => Ok(Ok(saved)),
                Err(e) => match e.downcast::<crate::archive::Unsynced>() {
                    Ok(unsynced) => Ok(Err(unsynced)),
                    Err(e) => Err(e),
                },
            }
        })
        .await
        .map_err(|(e, lease)| (SaveFailure::NotSaved(e), lease))?;
        match saved {
            Ok(saved) => Ok((Some(saved), lease)),
            Err(e) => {
                let failure = SaveFailure::Unsynced(e.version, e.to_string());
                Err((failure, Some(lease)))
            }
        }
    }

    /// Validate, render and archive what a cell displayed. Returns the
    /// outputs (not yet fitted to the inline budget), if saving them failed,
    /// why, and the call's lease on the notebook, which is held until the
    /// save is done (see [`archive_write`]; `None` if it was lost).
    async fn prepare_outputs(
        &self,
        lease: BoardOpGuard,
        notebook: &str,
        cell: u64,
        items: Vec<crate::exec::DisplayItem>,
    ) -> (Vec<Output>, Option<String>, Option<BoardOpGuard>) {
        if items.is_empty() {
            return (Vec::new(), None, Some(lease));
        }
        let prepared = tokio::task::spawn_blocking(move || display::prepare(cell, items)).await;
        let mut outputs = match prepared {
            Ok(o) => o,
            Err(e) => {
                return (
                    Vec::new(),
                    Some(format!("preparing the cell's display outputs crashed: {e}")),
                    Some(lease),
                );
            }
        };
        let Some(archive) = self.options.archive.clone() else {
            return (outputs, None, Some(lease));
        };
        let files: Vec<(String, Vec<u8>)> = outputs
            .iter()
            .map(|o| (o.file.clone(), o.data.clone()))
            .collect();
        let name = notebook.to_string();
        let saved = archive_write(lease, move || {
            let refs: Vec<(String, &[u8])> = files
                .iter()
                .map(|(n, b)| (n.clone(), b.as_slice()))
                .collect();
            archive.save_outputs(&name, &refs)
        })
        .await;
        let (failure, lease) = match saved {
            Ok((paths, lease)) => {
                for (o, p) in outputs.iter_mut().zip(paths) {
                    o.archive_path = Some(p);
                }
                return (outputs, None, Some(lease));
            }
            Err(failed) => failed,
        };
        tracing::error!(notebook, cell, "display outputs NOT saved: {failure}");
        (
            outputs,
            Some(format!(
                "ARCHIVE ERROR: saving the cell's display outputs failed: {failure}. The cell \
                 log does not reference any of them; they are shown here only."
            )),
            lease,
        )
    }

    /// Fit the board image (first) and the display images into one
    /// result's inline budget.
    async fn fit_inline(
        &self,
        board: Option<Output>,
        outputs: Vec<Output>,
    ) -> (Option<Output>, Vec<Output>) {
        let fitted = tokio::task::spawn_blocking(move || {
            let mut used = Usage::default();
            let budget = Budget::default();
            let mut board = board;
            if let Some(b) = board.as_mut() {
                display::fit_image(b, budget, &mut used);
            }
            let mut outputs = outputs;
            display::apply_budget(&mut outputs, budget, &mut used);
            (board, outputs)
        })
        .await;
        match fitted {
            Ok(f) => f,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => panic!("fitting images to the inline budget was cancelled: {e}"),
        }
    }

    /// Run one cell for `whiteboard_write` or `scry_cell`. See the module docs.
    async fn execute(&self, call: CellCall, ct: &CancellationToken) -> CallToolResult {
        let _in_flight = self.in_flight.token();
        let tool = call.tool;
        let noun = tool.noun();
        let name = call.notebook.clone();

        // One call per notebook at a time, across every client of this
        // server: bind, create, run, render, publish and log happen under
        // this lock, so boards change in the order cells ran and no result
        // is lost to a half-set-up notebook. Waiters queue FIFO.
        // The lease moves into each blocking archive write and comes back
        // (`archive_write`), so a call dropped mid-write keeps the notebook
        // until the write is done.
        let mut board_op = tokio::select! {
            biased;
            _ = ct.cancelled() => return cancelled_before_running(noun, &name),
            guard = self.board_ops.lock(&name) => guard,
        };

        // The loadout: the notebook's own, if it has a worker; else the one
        // asked for, or the default. Checked before a restart stops anything.
        let bound = self.executor.notebook_loadout(&name);
        let loadout = match (&bound, &call.loadout, call.restart) {
            (Some(b), Some(asked), false) if b != asked => {
                return error_result(format!(
                    "{noun} '{name}' is bound to loadout '{b}' (chosen when it was created), \
                     and this call asked for '{asked}'. Nothing ran. Use another notebook \
                     name, or pass restart: true to start '{name}' over on '{asked}' (its \
                     Python state is lost; its archive is kept)."
                ));
            }
            (_, Some(asked), _) => asked.clone(),
            (Some(b), None, _) => b.clone(),
            (None, None, _) => self.options.default_loadout.clone(),
        };
        let needs_create = bound.is_none() || call.restart;
        if needs_create {
            if self.options.loadouts.get(&loadout).is_none() {
                return error_result(format!(
                    "unknown loadout '{loadout}'. Loadouts here: {}. Nothing ran.",
                    self.options.loadouts.names().join(", ")
                ));
            }
            if let Some(Status::Unavailable(why)) = self
                .options
                .loadouts
                .status(&loadout, self.executor.sandboxed())
            {
                return error_result(format!(
                    "loadout '{loadout}' is unavailable: {why}. Nothing ran."
                ));
            }
        }
        let mut lead = Vec::new();
        if call.restart {
            if bound.is_some() {
                let (dropped, lease) = self
                    .drop_notebook_for(&name, Fresh::Requested, board_op)
                    .await;
                board_op = lease;
                if let Err(e) = dropped {
                    return error_result(format!("could not restart {noun} '{name}': {e}"));
                }
            } else {
                self.mark_fresh(&name, Fresh::Requested);
            }
            lead.push(match &bound {
                Some(old) if *old != loadout => format!(
                    "Restarted as requested: a fresh namespace on loadout '{loadout}' (it was \
                     on '{old}')."
                ),
                Some(_) => {
                    format!("Restarted as requested: a fresh namespace on loadout '{loadout}'.")
                }
                None => format!(
                    "Restart requested, but '{name}' had no live worker; this is a fresh \
                     namespace on loadout '{loadout}'."
                ),
            });
        }
        if needs_create {
            let l = self
                .options
                .loadouts
                .get(&loadout)
                .expect("checked above")
                .clone();
            let mut spec = l.spec();
            spec.guides = self.guides.to_vec();
            // Creation runs on its own (the executor detaches it), so a
            // cancelled call stops waiting for it but the notebook still
            // finishes starting and is used next time.
            let created = tokio::select! {
                biased;
                _ = ct.cancelled() => return error_result(format!(
                    "Cancelled by the client while {noun} '{name}' was starting its Python \
                     worker. The cell did not run. The worker keeps starting and the next call \
                     to the {noun} uses it."
                )),
                r = self.executor.create_with(&name, Arc::new(spec)) => r,
            };
            if let Err(e) = created {
                return error_result(e.to_string());
            }
            if tool == Tool::Python && !call.restart {
                let binds: Vec<&str> = l.preload.iter().map(|p| p.binds()).collect();
                lead.push(format!(
                    "Loadout: {loadout} (new notebook; preloaded: {})",
                    if binds.is_empty() {
                        "nothing".to_string()
                    } else {
                        binds.join(", ")
                    }
                ));
            }
        } else if tool == Tool::Python {
            lead.push(format!("Loadout: {loadout}"));
        }
        if let Some(hook) = &self.options.hook {
            hook(HookPoint::Created, &name, &call.code).await;
        }
        // An already-cancelled call never reaches the worker.
        if ct.is_cancelled() {
            return cancelled_before_running(noun, &name);
        }

        // The numbered part runs in a task of its own that owns the lease:
        // if this call is dropped (not just cancelled), `stop` fires and the
        // cell is cancelled, and the task still finishes what it started
        // (publishing a saved version, logging the cell) before the
        // notebook is free again.
        let stop = ct.child_token();
        let _stop_when_dropped = stop.clone().drop_guard();
        let name = call.notebook.clone();
        let numbered = Numbered {
            call,
            loadout,
            lead,
            lease: board_op,
            ct: ct.clone(),
            stop,
        };
        let server = self.clone();
        let task = self
            .in_flight
            .spawn(async move { server.run_numbered(numbered).await });
        let finished = match task.await {
            Ok(f) => f,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => panic!("a cell's task was cancelled: {e}"),
        };
        // The result reaches a live request only from here: acknowledge
        // what it told the model now, and only now, then let the next call
        // on the notebook in. If this call was dropped instead, the task's
        // `Finished` (and the lease in it) is dropped without this; if it
        // was cancelled, the client won't read the result.
        if let Some(ack) = finished.ack
            && !ct.is_cancelled()
        {
            self.acknowledge(&name, ack);
        }
        drop(finished.lease);
        finished.result
    }

    /// The numbered part of [`Self::execute`]: run the cell, then publish,
    /// archive and log what it did. Runs detached (see `execute`), so it
    /// always finishes once started. Returns the lease rather than
    /// releasing it, with what the result told the model, so `execute`
    /// can acknowledge that only if it delivers the result.
    async fn run_numbered(&self, numbered: Numbered) -> Finished {
        let Numbered {
            call,
            loadout,
            lead,
            lease: board_op,
            ct,
            stop,
        } = numbered;
        let tool = call.tool;
        let noun = tool.noun();
        let name = call.notebook.clone();
        // From here the cell has a number, and every way out goes through
        // `conclude`, which logs it.
        let (cell, before) = self.begin_cell(&name);
        let earlier = before.history.cells;
        let cell_id = format!("{name}#{cell}");
        let mut entry = CellEntry {
            cell,
            id: cell_id.clone(),
            notebook: name.clone(),
            code: call.code.clone(),
            status: CellStatus::NotRun,
            error: None,
            svg_error: None,
            archive_error: None,
            stdout: String::new(),
            stdout_truncated_bytes: 0,
            stderr: String::new(),
            stderr_truncated_bytes: 0,
            board_version: None,
            new_namespace: false,
            restart_reason: None,
            sandbox: self.executor.sandboxed(),
            loadout: Some(loadout.clone()),
            tool: Some(tool.name().into()),
            outputs: Vec::new(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            duration_ms: 0,
        };

        let hook_code = self.options.hook.as_ref().map(|_| call.code.clone());
        let code: Arc<str> = call.code.as_str().into();
        let mut request = RunRequest::new(call.code, call.timeout).with_label(&cell_id);
        if let Some((w, h)) = call.canvas {
            request = request.with_global("WIDTH", w).with_global("HEIGHT", h);
        }
        // A client cancellation (or a dropped call) drops the run, which
        // interrupts this cell (or skips it, if it hasn't been delivered yet).
        let run = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                let msg = if ct.is_cancelled() {
                    tracing::info!(notebook = %name, "{} call cancelled by the client", tool.name());
                    "Cancelled by the client. If the cell had not started it will not run; if it \
                     was running it was sent SIGINT and will be killed if it ignores that."
                } else {
                    tracing::warn!(notebook = %name, "{} call dropped while its cell ran", tool.name());
                    "The call was dropped (its client went away, or the server is stopping) \
                     before the cell finished. If the cell had not started it will not run; if \
                     it was running it was sent SIGINT and will be killed if it ignores that."
                };
                // Wait until the cell is skipped, interrupted or killed, so
                // the log says where it ran; the model is told next time.
                self.executor.settle(&name).await;
                let ns = self.observe_namespace(
                    noun,
                    &name,
                    &cell_id,
                    self.executor.namespace(&name),
                    false,
                    earlier,
                );
                entry.new_namespace = ns.new_namespace;
                entry.restart_reason = ns.restart_reason;
                entry.status = CellStatus::Cancelled;
                entry.error = Some(format!("{msg} Its output was not captured."));
                entry.duration_ms = wall_ms(entry.started_at);
                let r = unrun(tool, &entry, &format!("Cell: {cell_id}\n\n{msg}"));
                let (result, lease) = self.conclude(Some(board_op), entry, r).await;
                return Finished { result, ack: None, lease };
            }
            r = self.executor.run(&name, request) => r,
        };
        let ns = self.observe_namespace(
            noun,
            &name,
            &cell_id,
            self.executor.namespace(&name),
            true,
            earlier,
        );
        entry.new_namespace = ns.new_namespace;
        entry.restart_reason = ns.restart_reason;
        let result = match run {
            Ok(r) => r,
            Err(e) => {
                entry.status = match e {
                    ExecError::WorkerFailed { .. } => CellStatus::WorkerFailed,
                    _ => CellStatus::NotRun,
                };
                entry.error = Some(e.to_string());
                entry.duration_ms = wall_ms(entry.started_at);
                let mut text = vec![format!("Cell: {cell_id}")];
                text.extend(ns.notice.clone());
                text.push(e.to_string());
                let mut r = unrun(tool, &entry, &text.join("\n\n"));
                if let (Some(notice), Some(sc)) = (ns.notice, r.structured_content.as_mut()) {
                    sc["notices"] = serde_json::json!([notice]);
                }
                let (result, lease) = self.conclude(Some(board_op), entry, r).await;
                return Finished {
                    result,
                    ack: ns.ack,
                    lease,
                };
            }
        };
        entry.status = CellStatus::of(&result.outcome);
        entry.set_output(&result.stdout, &result.stderr);
        entry.duration_ms = result.elapsed.as_millis() as u64;
        let notice = ns.notice;
        let ns_ack = ns.ack;

        // What the cell displayed: validated, rendered, archived.
        let (outputs, outputs_archive_error, mut lease) = self
            .prepare_outputs(board_op, &name, cell, result.outputs.clone())
            .await;
        let mut notices = result.notices.clone();
        if let Some(e) = &outputs_archive_error {
            entry.archive_error = Some(e.clone());
            notices.push(e.clone());
        }

        // The board, if the cell succeeded and called svg().
        let mut board_failure = None;
        let mut published = None;
        if let (true, Some(svg)) = (result.outcome.is_ok(), result.svg.clone()) {
            let target = BoardTarget {
                name: &name,
                alt: &call.alt,
                cell,
                code,
                hook_code: hook_code.as_deref(),
            };
            let board = match lease.take() {
                Some(held) => {
                    let (board, held) = self.publish_board(held, target, svg).await;
                    lease = held;
                    board
                }
                // The outputs write never ran (the runtime is stopping):
                // publishing now could race the next call.
                None => Err(BoardFailure::Archive(format!(
                    "ARCHIVE ERROR: the cell ran, but its board was NOT published: the \
                     notebook's lease was lost when saving its display outputs never ran, so \
                     board '{name}' could not be updated in order."
                ))),
            };
            match board {
                Ok(p) => {
                    entry.board_version = Some(BoardRef {
                        board: name.clone(),
                        version: p.version,
                    });
                    notices.extend(p.rendered.notes.iter().cloned());
                    published = Some(p);
                }
                Err(BoardFailure::Svg(msg)) => {
                    entry.svg_error = Some(msg.clone());
                    board_failure = Some(msg);
                }
                Err(failure @ (BoardFailure::Archive(_) | BoardFailure::Unsynced(..))) => {
                    let msg = match failure {
                        BoardFailure::Unsynced(version, msg) => {
                            // A restart may show it: say which cell drew it.
                            entry.board_version = Some(BoardRef {
                                board: name.clone(),
                                version,
                            });
                            msg
                        }
                        BoardFailure::Archive(msg) | BoardFailure::Svg(msg) => msg,
                    };
                    // Keep an outputs failure logged above, too.
                    entry.archive_error = Some(match entry.archive_error.take() {
                        Some(earlier) => format!("{earlier}\n{msg}"),
                        None => msg.clone(),
                    });
                    board_failure = Some(msg);
                }
            }
        }

        let (board_image, outputs) = self
            .fit_inline(published.as_ref().map(|p| p.image.clone()), outputs)
            .await;
        entry.outputs = outputs.iter().map(report::output_ref).collect();
        let report = CellReport {
            cell: &cell_id,
            notice,
            result: &result,
            outputs: &outputs,
            images_before: usize::from(board_image.as_ref().is_some_and(|b| b.inline)),
            notices,
        };
        let failure = if !result.outcome.is_ok() {
            let summary = failure_summary(noun, &name, &result);
            entry.error = Some(summary.clone());
            Some(summary)
        } else {
            board_failure
        };
        let mut response = match tool {
            Tool::Whiteboard => self.whiteboard_response(
                &name,
                &report,
                published.as_ref(),
                board_image,
                &call.alt,
                failure,
            ),
            Tool::Python => {
                let board_info = published
                    .as_ref()
                    .map(|p| self.board_info(&name, p, board_image.as_ref()));
                let board_block = board_image
                    .as_ref()
                    .filter(|b| b.inline)
                    .map(|b| ContentBlock::image(BASE64.encode(b.inline_bytes()), "image/png"));
                let trailer = board_info.iter().map(board_text).collect();
                let mut r = report.python(lead, trailer, board_block, failure.as_deref());
                r.structured_content = Some(
                    serde_json::to_value(PythonResult {
                        cell: CellInfo {
                            id: cell_id.clone(),
                            notebook: name.clone(),
                            n: cell,
                            status: entry.status,
                            loadout: loadout.clone(),
                        },
                        new_namespace: entry.new_namespace,
                        stdout: result.stdout.text.clone(),
                        stderr: result.stderr.text.clone(),
                        truncated: Truncated {
                            stdout_bytes: result.stdout.truncated_bytes,
                            stderr_bytes: result.stderr.truncated_bytes,
                        },
                        result: report::result_text(&outputs),
                        outputs: outputs.iter().map(OutputInfo::of).collect(),
                        board: board_info,
                        error: failure.clone(),
                        // The namespace notice first, as in the text.
                        notices: report
                            .notice
                            .iter()
                            .chain(&report.notices)
                            .cloned()
                            .collect(),
                        duration_ms: entry.duration_ms,
                    })
                    .expect("python results serialize"),
                );
                r
            }
        };
        if outputs_archive_error.is_some() {
            response.is_error = Some(true);
        }
        let (result, lease) = self.conclude(lease, entry, response).await;
        Finished {
            result,
            ack: ns_ack,
            lease,
        }
    }

    /// Render, archive and publish the cell's SVG as a board. `lease` (the
    /// call's lease on the notebook) comes back with the result, `None` only
    /// if an archive write lost it; see [`archive_write`].
    async fn publish_board(
        &self,
        lease: BoardOpGuard,
        target: BoardTarget<'_>,
        svg: String,
    ) -> (Result<Published, BoardFailure>, Option<BoardOpGuard>) {
        let name = target.name;
        // Validation, <desc>, rasterizing and PNG metadata are CPU-bound:
        // off the async threads. (resvg has no complexity budget of its own;
        // the 8192px cap bounds the pixmap, not the work. See docs/notebooks.md.)
        let rendered = {
            let alt = target.alt.to_string();
            tokio::task::spawn_blocking(move || render_board(svg, &alt)).await
        };
        let rendered = match rendered {
            Ok(Ok(r)) => r,
            Ok(Err(msg)) => return (Err(BoardFailure::Svg(msg)), Some(lease)),
            Err(e) => {
                return (
                    Err(BoardFailure::Svg(format!("SVG rendering crashed: {e}"))),
                    Some(lease),
                );
            }
        };
        let size = display::image_dimensions(&rendered.png, "image/png")
            .expect("our own renderer writes valid PNG");
        if let (Some(hook), Some(code)) = (&self.options.hook, target.hook_code) {
            hook(HookPoint::BeforePublish, name, code).await;
        }
        // Write-through: the version is durable before anyone sees it, and
        // a board never shows what the archive doesn't have.
        let at = Utc::now();
        let (saved, lease) = match self
            .archive_version(lease, name, &rendered, target.alt, size, target.cell, at)
            .await
        {
            Ok(saved) => saved,
            Err((SaveFailure::NotSaved(e), lease)) => {
                tracing::error!(board = %name, "board version NOT saved: {e}");
                let msg = format!(
                    "ARCHIVE ERROR: the cell ran and its SVG rendered, but saving it as a new \
                     version of board '{name}' failed: {e}. The new image was NOT saved and the \
                     board was NOT updated."
                );
                return (Err(BoardFailure::Archive(msg)), lease);
            }
            Err((SaveFailure::Unsynced(version, e), lease)) => {
                tracing::error!(board = %name, "board version written but not synced: {e}");
                let msg = format!(
                    "ARCHIVE ERROR: the cell ran and its SVG rendered, and saving it as a new \
                     version of board '{name}' did not complete: {e}. The board was NOT \
                     updated here, but the version is on disk and may appear after a restart."
                );
                return (Err(BoardFailure::Unsynced(version, msg)), lease);
            }
        };
        if let (Some(hook), Some(code)) = (&self.options.hook, target.hook_code) {
            hook(HookPoint::Archived, name, code).await;
        }
        let (version, created) = self
            .publish(
                name,
                &rendered,
                target.alt,
                size,
                saved.as_ref(),
                at,
                Source {
                    cell: target.cell,
                    code: target.code,
                },
            )
            .await;
        let event_type = if created {
            BoardEventType::Created
        } else {
            BoardEventType::Updated
        };
        let _ = self.state.event_tx.send(BoardEvent {
            board_name: name.to_string(),
            event_type,
        });
        let image = Output::board_png(
            rendered.png.to_vec(),
            size,
            saved.as_ref().map(|s| s.png.clone()),
        );
        (
            Ok(Published {
                rendered,
                version,
                size,
                saved,
                image,
            }),
            Some(lease),
        )
    }

    /// The gallery link to the version `p` saved; only archived versions
    /// are served there.
    fn permalink(&self, name: &str, p: &Published) -> Option<String> {
        let saved = p.saved.as_ref()?;
        self.state.version_url(name, saved.version)
    }

    fn board_info(&self, name: &str, p: &Published, image: Option<&Output>) -> BoardInfo {
        BoardInfo {
            name: name.to_string(),
            version: p.version,
            width: p.size.0,
            height: p.size.1,
            svg_path: p.saved.as_ref().map(|s| s.svg.display().to_string()),
            png_path: p.saved.as_ref().map(|s| s.png.display().to_string()),
            gallery: self.state.board_url(name),
            permalink: self.permalink(name, p),
            inline: image.is_some_and(|i| i.inline),
            note: image.and_then(|i| i.note.clone()),
        }
    }

    /// `whiteboard_write`'s response: the board image, then the display images,
    /// then the text (header, output, displays, alt last).
    fn whiteboard_response(
        &self,
        name: &str,
        report: &CellReport<'_>,
        published: Option<&Published>,
        board_image: Option<Output>,
        alt: &str,
        failure: Option<String>,
    ) -> CallToolResult {
        if let Some(summary) = failure {
            return report.failure(summary);
        }
        let Some(p) = published else {
            return report.success(
                vec![],
                vec!["Code executed successfully but svg() was not called.".into()],
                vec![],
            );
        };
        let (w, h) = p.size;
        let mut header = format!("Board: {name}\nVersion: {}\nSize: {w}x{h}", p.version);
        if let Some(url) = self.state.board_url(name) {
            header.push_str(&format!("\nGallery: {url}"));
        }
        if let Some(url) = self.permalink(name, p) {
            header.push_str(&format!("\nPermalink: {url}"));
        }
        if let Some(saved) = &p.saved {
            header.push_str(&format!(
                "\nPNG: {}\nSVG: {}",
                saved.png.display(),
                saved.svg.display()
            ));
        }
        let mut blocks = Vec::new();
        if let Some(img) = &board_image {
            if img.inline {
                blocks.push(ContentBlock::image(
                    BASE64.encode(img.inline_bytes()),
                    "image/png",
                ));
            }
            if let Some(note) = &img.note {
                header.push_str(&format!("\nImage: {note}"));
            }
        }
        let mut trailer = Vec::new();
        // Alt last so it's easy to copy/paste from the tool output.
        if !alt.is_empty() {
            trailer.push(format!("--- Alt ---\n{alt}"));
        }
        report.success(blocks, vec![header], trailer)
    }

    // Descriptions, schemas and annotations are set in `new()`.
    #[tool(name = "whiteboard_write")]
    async fn whiteboard_write(
        &self,
        Parameters(params): Parameters<WhiteboardParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let w = params.width.unwrap_or(800);
        let h = params.height.unwrap_or(600);
        let alt = params.alt.unwrap_or_default();
        if let Err(msg) = validate_board_name(&params.name) {
            return Ok(error_result(msg));
        }
        if w == 0 || h == 0 {
            return Ok(error_result("Width and height must be greater than zero"));
        }
        if w > 8192 || h > 8192 {
            return Ok(error_result("Width and height must be at most 8192"));
        }
        if let Err(msg) = check_code(&params.code) {
            return Ok(error_result(msg));
        }
        const MAX_ALT_LEN: usize = 2000;
        if alt.len() > MAX_ALT_LEN {
            return Ok(error_result(format!(
                "Alt text too long ({} bytes, max {MAX_ALT_LEN})",
                alt.len()
            )));
        }
        let call = CellCall {
            tool: Tool::Whiteboard,
            notebook: params.name,
            code: params.code,
            loadout: None,
            restart: false,
            timeout: self.options.exec_timeout,
            canvas: Some((w, h)),
            alt,
        };
        Ok(self.execute(call, &context.ct).await)
    }

    #[tool(name = "scry_cell")]
    async fn scry_cell(
        &self,
        Parameters(params): Parameters<PythonParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        if let Err(msg) = validate_board_name(&params.notebook) {
            return Ok(error_result(msg.replacen("Board name", "Notebook name", 1)));
        }
        if let Err(msg) = check_code(&params.code) {
            return Ok(error_result(msg));
        }
        let timeout = match params.timeout_s {
            None => self.options.exec_timeout,
            Some(s) if (1..=MAX_TIMEOUT_S).contains(&s) => Duration::from_secs(s),
            Some(s) => {
                return Ok(error_result(format!(
                    "timeout_s must be between 1 and {MAX_TIMEOUT_S} seconds (got {s})"
                )));
            }
        };
        let call = CellCall {
            tool: Tool::Python,
            notebook: params.notebook,
            code: params.code,
            loadout: params.loadout,
            restart: params.restart.unwrap_or(false),
            timeout,
            canvas: None,
            alt: String::new(),
        };
        Ok(self.execute(call, &context.ct).await)
    }

    #[tool(name = "notebook_close")]
    async fn notebook_close(
        &self,
        Parameters(params): Parameters<NotebookCloseParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(self.close_notebook(params.notebook, &context.ct).await)
    }

    // `ct` is the client's cancellation of the call.
    async fn close_notebook(&self, name: String, ct: &CancellationToken) -> CallToolResult {
        let _in_flight = self.in_flight.token();
        let op = tokio::select! {
            biased;
            _ = ct.cancelled() => return error_result(format!(
                "Cancelled by the client before notebook '{name}' was closed. Nothing changed."
            )),
            guard = self.board_ops.lock(&name) => guard,
        };
        let Some(loadout) = self.executor.notebook_loadout(&name) else {
            let earlier = self
                .notebooks
                .lock()
                .unwrap()
                .get(&name)
                .map_or(0, |s| s.history.cells);
            let mut msg = format!("no live notebook named '{name}': nothing to close.");
            if earlier > 0 {
                msg.push_str(&format!(
                    " It has {earlier} earlier cell(s), but no worker in this server process."
                ));
            }
            return error_result(msg);
        };
        let (dropped, _op) = self.drop_notebook_for(&name, Fresh::Closed, op).await;
        let dropped = match dropped {
            Ok(d) => d,
            Err(e) => return error_result(format!("could not close notebook '{name}': {e}")),
        };
        let kept = match self.archive() {
            Some(a) => format!(
                "Its archive is kept: cell log {}, outputs in {}.",
                a.cell_log_path(&name).display(),
                a.outputs_dir_path(&name).display()
            ),
            None => "This instance has no archive.".to_string(),
        };
        let board = if self.state.boards.read().await.contains_key(&name) {
            " Its board stays in the board list and gallery."
        } else {
            ""
        };
        let stopped = match dropped {
            Dropped::Released => {
                tracing::info!(notebook = %name, "notebook closed");
                "its worker was stopped and its slot freed; its Python state is gone. ".to_string()
            }
            Dropped::Lingering => {
                tracing::warn!(notebook = %name, "notebook closed; its worker lingers");
                format!(
                    "its worker was killed (SIGKILL) and its Python state is gone, but the \
                     process is not confirmed gone yet (stuck in the kernel). Its name and \
                     worker slot stay reserved until it is: until then, calls to '{name}' fail \
                     saying it is being dropped, and the slot doesn't count as free. "
                )
            }
            // Gone between the check above and the drop (another close,
            // or shutdown): nothing of it is left.
            Dropped::Absent => {
                "its worker was already gone; its Python state is gone. ".to_string()
            }
        };
        CallToolResult::success(vec![ContentBlock::text(format!(
            "Closed notebook '{name}' (loadout {loadout}): {stopped}{kept}{board} The next \
             call to '{name}' starts a fresh namespace."
        ))])
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ScryServer {
    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name == OLD_CELL_TOOL {
            request.name = Tool::Python.name().into();
        }
        let call = ToolCallContext::new(self, request, context);
        self.tool_router.call(call).await
    }

    fn get_info(&self) -> ServerConfig {
        let server_info = Implementation::new("scry-mcp", env!("CARGO_PKG_VERSION"))
            .with_title("Scry — Computational Scrying Glass")
            .with_description(
                "MCP server running Python notebooks on loadouts of preloaded modules, with SVG \
                 boards, an archive and a read-only web gallery",
            );
        // No protocol version pin: rmcp negotiates across
        // `supported_protocol_versions()` (all KNOWN_VERSIONS), answering
        // `initialize` for 2025-11-25 and older and `server/discover` for
        // 2026-07-28. See tests/mcp_in_process.rs.
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_skills()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(server_info)
            .with_instructions(self.instructions.to_string())
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(ListSkillsResult::with_all_items(self.skills.list()))
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        self.skills.get(&request.uri)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(self.skills.resources()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.skills.read(&request.uri).map(Into::into)
    }
}

/// What [`ScryServer::execute`] hands to the task that runs the numbered
/// part of a cell call.
struct Numbered {
    call: CellCall,
    loadout: String,
    /// Lines for the start of the result (loadout, restart).
    lead: Vec<String>,
    /// The call's lease on the notebook.
    lease: BoardOpGuard,
    /// The client's cancellation of the call.
    ct: CancellationToken,
    /// Fires on `ct`, or when the call is dropped.
    stop: CancellationToken,
}

/// Where and how [`ScryServer::publish_board`] publishes.
struct BoardTarget<'a> {
    name: &'a str,
    alt: &'a str,
    cell: u64,
    code: Arc<str>,
    hook_code: Option<&'a str>,
}

/// Why [`ScryServer::archive_version`] failed.
enum SaveFailure {
    /// Nothing was committed.
    NotSaved(String),
    /// Committed (on disk) but not synced: it may appear after a restart.
    Unsynced(u64, String),
}

/// Why a board wasn't published.
enum BoardFailure {
    /// The SVG was rejected (malformed, unrenderable).
    Svg(String),
    /// The archive couldn't save it.
    Archive(String),
    /// The archive has this version, but it may not be durable.
    Unsynced(u64, String),
}

/// The response for a numbered cell that produced no output: an error
/// with `text`, plus `structuredContent` for `scry_cell`.
fn unrun(tool: Tool, entry: &CellEntry, text: &str) -> CallToolResult {
    let mut r = error_result(text);
    if tool == Tool::Python {
        r.structured_content = Some(
            serde_json::to_value(PythonResult {
                cell: CellInfo {
                    id: entry.id.clone(),
                    notebook: entry.notebook.clone(),
                    n: entry.cell,
                    status: entry.status,
                    loadout: entry.loadout.clone().unwrap_or_default(),
                },
                new_namespace: entry.new_namespace,
                stdout: String::new(),
                stderr: String::new(),
                truncated: Truncated::default(),
                result: None,
                outputs: Vec::new(),
                board: None,
                error: entry.error.clone(),
                notices: Vec::new(),
                duration_ms: entry.duration_ms,
            })
            .expect("python results serialize"),
        );
    }
    r
}

/// Code size limit shared by both cell tools.
fn check_code(code: &str) -> Result<(), String> {
    const MAX_CODE_LEN: usize = 1_000_000; // 1 MB
    if code.len() > MAX_CODE_LEN {
        return Err(format!(
            "Code too large ({} bytes, max {MAX_CODE_LEN})",
            code.len()
        ));
    }
    Ok(())
}

/// The `--- board ---` section of a `scry_cell` result.
fn board_text(b: &BoardInfo) -> String {
    let mut s = format!(
        "--- board ---\nBoard: {}\nVersion: {}\nSize: {}x{}",
        b.name, b.version, b.width, b.height
    );
    if let Some(url) = &b.gallery {
        s.push_str(&format!("\nGallery: {url}"));
    }
    if let Some(url) = &b.permalink {
        s.push_str(&format!("\nPermalink: {url}"));
    }
    if let (Some(png), Some(svg)) = (&b.png_path, &b.svg_path) {
        s.push_str(&format!("\nPNG: {png}\nSVG: {svg}"));
    }
    if b.inline {
        s.push_str("\nShown: image 1 below");
    }
    if let Some(note) = &b.note {
        s.push_str(&format!("\nImage: {note}"));
    }
    s
}

/// Milliseconds since `started`, for cells the executor didn't time.
fn wall_ms(started: chrono::DateTime<Utc>) -> u64 {
    (Utc::now() - started).num_milliseconds().max(0) as u64
}

fn cancelled_before_running(noun: &str, name: &str) -> CallToolResult {
    error_result(format!(
        "Cancelled by the client before the cell ran on {noun} '{name}'. Nothing ran."
    ))
}

/// A rendered board: the final SVG (with `<desc>`) and its PNG.
struct Rendered {
    svg: Arc<str>,
    png: Arc<[u8]>,
    /// What was drawn differently than asked, for the model.
    notes: Vec<String>,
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
    let render::Raster { png, notes } =
        render::rasterize(&svg).map_err(|e| format!("SVG render failed: {e}"))?;
    let png = if alt.is_empty() {
        png
    } else {
        render::inject_png_itxt(&png, "Description", alt)
    };
    Ok(Rendered {
        svg: Arc::from(svg),
        png: Arc::from(png),
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{Captured, InterruptCause, Outcome, RunOutput};

    fn output(outcome: Outcome) -> RunOutput {
        RunOutput {
            outcome,
            stdout: Captured::default(),
            stderr: Captured::default(),
            svg: None,
            outputs: Vec::new(),
            notices: Vec::new(),
            restarted: None,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn undelivered_kill_does_not_blame_the_cell() {
        let text = failure_summary(
            "board",
            "b",
            &output(Outcome::Killed {
                cause: InterruptCause::Deadline(Duration::from_secs(3)),
                grace: Duration::from_secs(1),
                delivered: false,
            }),
        );
        assert!(text.contains("still being sent to its worker"), "{text}");
        assert!(text.contains("never started"), "{text}");
        assert!(text.contains("Board 'b' lost"), "{text}");
        assert!(!text.contains("ignored"), "{text}");
        assert!(!text.contains("did not stop"), "{text}");
    }

    #[test]
    fn delivered_kill_says_the_cell_did_not_stop() {
        let text = failure_summary(
            "notebook",
            "b",
            &output(Outcome::Killed {
                cause: InterruptCause::Request,
                grace: Duration::from_secs(2),
                delivered: true,
            }),
        );
        assert!(text.contains("an interrupt was requested"), "{text}");
        assert!(text.contains("did not stop within 2s"), "{text}");
        assert!(
            text.contains("Notebook 'b' lost all of its Python state"),
            "{text}"
        );
    }

    #[test]
    fn interrupted_with_a_traceback_includes_it() {
        let text = failure_summary(
            "board",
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
        result.stdout.text = "printed".into();
        let report = CellReport {
            cell: "b#4",
            notice: Some(namespace_notice(
                "board",
                "b",
                Reset::Died("it crashed"),
                None,
                0,
                None,
            )),
            result: &result,
            outputs: &[],
            images_before: 0,
            notices: vec![],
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

    #[test]
    fn fresh_notices_say_why() {
        for (why, says) in [
            (Fresh::Start, "scry was restarted"),
            (Fresh::Closed, "notebook_close"),
            (Fresh::Requested, "restart: true"),
        ] {
            let text = namespace_notice("notebook", "n", Reset::Fresh(why), None, 3, None);
            assert!(text.contains(says), "{text}");
            assert!(text.contains("new, empty"), "{text}");
            let text = namespace_notice("notebook", "n", Reset::Fresh(why), Some("n#2"), 3, None);
            assert!(text.contains(says), "{text}");
            assert!(text.contains("since cell n#2"), "{text}");
            assert!(!text.contains("new, empty"), "{text}");
        }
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

    /// The task awaiting `archive_write` is aborted mid-write: the lease
    /// went into the write, so the notebook stays leased until the write
    /// finishes, and is free once it has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_archive_write_keeps_its_lease_until_the_write_is_done() {
        let ops = Arc::new(BoardOps::default());
        let gate = Arc::new(Gate::default());
        let _release = ReleaseOnDrop(gate.clone());
        let lease = ops.lock("x").await;
        let writer = {
            let gate = gate.clone();
            tokio::spawn(async move {
                let _ = archive_write(lease, move || {
                    gate.pass();
                    Ok(())
                })
                .await;
            })
        };
        wait_reached(&gate).await;
        writer.abort();
        assert!(writer.await.unwrap_err().is_cancelled());

        let mut next = Box::pin(ops.lock("x"));
        assert!(
            futures_poll_once(&mut next).await.is_none(),
            "the notebook is free while its write is still going"
        );
        gate.release();
        tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the notebook is free once the write is done");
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

    // --- a dropped call keeps its notebook until its archive writes finish -------

    use crate::archive::{ArchiveHold, Held};
    use crate::exec::NotebookSpec;
    use crate::exec::hooks::Gate;

    /// Runs no Python: a cell's code is the SVG it draws.
    #[derive(Default)]
    struct EchoExecutor {
        /// Each notebook's loadout and namespace.
        notebooks: Mutex<HashMap<String, (String, Namespace)>>,
        next_namespace: std::sync::atomic::AtomicU64,
        /// If set, a run waits here (after it has started) until released.
        run_gate: Option<Arc<tokio::sync::Semaphore>>,
        /// Runs that have started.
        runs_started: std::sync::atomic::AtomicUsize,
    }

    impl Executor for EchoExecutor {
        fn sandboxed(&self) -> bool {
            true
        }
        fn create_with<'a>(
            &'a self,
            notebook: &'a str,
            spec: Arc<NotebookSpec>,
        ) -> BoxFuture<'a, Result<(), ExecError>> {
            let mut notebooks = self.notebooks.lock().unwrap();
            let r = if notebooks.contains_key(notebook) {
                Err(ExecError::AlreadyExists(notebook.to_string()))
            } else {
                let id = self
                    .next_namespace
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let ns = Namespace {
                    id,
                    restart_reason: None,
                    first_cell: None,
                };
                notebooks.insert(notebook.to_string(), (spec.loadout.clone(), ns));
                Ok(())
            };
            Box::pin(async move { r })
        }
        fn notebook_loadout(&self, notebook: &str) -> Option<String> {
            let notebooks = self.notebooks.lock().unwrap();
            notebooks.get(notebook).map(|(l, _)| l.clone())
        }
        fn namespace(&self, notebook: &str) -> Option<Namespace> {
            let notebooks = self.notebooks.lock().unwrap();
            notebooks.get(notebook).map(|(_, ns)| ns.clone())
        }
        fn settle<'a>(&'a self, _notebook: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn probe(&self, _spec: Arc<NotebookSpec>) -> BoxFuture<'_, Result<Duration, String>> {
            Box::pin(async { Ok(Duration::ZERO) })
        }
        fn run<'a>(
            &'a self,
            notebook: &'a str,
            request: RunRequest,
        ) -> BoxFuture<'a, Result<RunOutput, ExecError>> {
            if let Some((_, ns)) = self.notebooks.lock().unwrap().get_mut(notebook) {
                ns.first_cell.get_or_insert(request.label.clone());
            }
            Box::pin(async move {
                self.runs_started
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(gate) = &self.run_gate {
                    drop(gate.acquire().await.unwrap());
                }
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
            notebook: &'a str,
        ) -> BoxFuture<'a, Result<crate::exec::Dropped, ExecError>> {
            let existed = self.notebooks.lock().unwrap().remove(notebook).is_some();
            Box::pin(async move {
                Ok(if existed {
                    crate::exec::Dropped::Released
                } else {
                    crate::exec::Dropped::Absent
                })
            })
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

    /// A `whiteboard_write` cell on board `b` that draws an SVG titled `label`.
    fn drawing(label: &str) -> CellCall {
        CellCall {
            tool: Tool::Whiteboard,
            notebook: "b".into(),
            code: format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><title>{label}</title></svg>"#
            ),
            loadout: None,
            restart: false,
            timeout: Duration::from_secs(30),
            canvas: Some((4, 4)),
            alt: String::new(),
        }
    }

    fn spawn_call(server: &ScryServer, call: CellCall) -> tokio::task::JoinHandle<CallToolResult> {
        let server = server.clone();
        tokio::spawn(async move { server.execute(call, &CancellationToken::new()).await })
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

    /// A delete whose call is dropped once its marker is written still
    /// removes the board from memory, holding the lease until it has: disk
    /// and memory can't disagree.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_delete_still_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let (archive, _) = Archive::open(&tmp.path().join("state")).expect("open archive");
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let hook: Hook = {
            let (reached, release) = (reached.clone(), release.clone());
            Arc::new(move |point, _, _| {
                let (reached, release) = (reached.clone(), release.clone());
                Box::pin(async move {
                    if point == HookPoint::Deleting {
                        reached.notify_one();
                        drop(release.acquire().await.unwrap());
                    }
                })
            })
        };
        let options = ServerOptions {
            archive: Some(Arc::new(archive)),
            hook: Some(hook),
            ..ServerOptions::default()
        };
        let server = ScryServer::new(
            AppState::new(None),
            Arc::new(EchoExecutor::default()),
            options,
        );
        spawn_call(&server, drawing("DOOMED")).await.unwrap();
        let call = tokio::spawn({
            let server = server.clone();
            async move {
                server
                    .delete("b".to_string(), &CancellationToken::new())
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), reached.notified())
            .await
            .expect("the delete wrote its marker");
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        let mut next = Box::pin(server.board_ops.lock("b"));
        assert!(
            futures_poll_once(&mut next).await.is_none(),
            "the board is free while its delete is half done"
        );
        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the board is free once the delete is done");
        assert!(
            !server.state.boards.read().await.contains_key("b"),
            "the marker is on disk but the board is still in memory"
        );
        assert!(tmp.path().join("state/boards/b/deleted").exists());
    }

    // --- a dropped call still publishes and logs its cell ---------------------

    fn log_entries(server: &ScryServer) -> Vec<serde_json::Value> {
        match std::fs::read_to_string(server.archive().unwrap().cell_log_path("b")) {
            Ok(log) => log
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("read the cell log: {e}"),
        }
    }

    async fn eventually(mut cond: impl FnMut() -> bool) -> bool {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !cond() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A call dropped after its board version is saved, before it is
    /// published: the version must still be published and the cell logged,
    /// or the archive has a version the board never showed and a cell
    /// number with no log line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_dropped_after_saving_its_version_still_publishes_and_logs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (archive, _) = Archive::open(&tmp.path().join("state")).expect("open archive");
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let hook: Hook = {
            let (reached, release) = (reached.clone(), release.clone());
            Arc::new(move |point, _, _| {
                let (reached, release) = (reached.clone(), release.clone());
                Box::pin(async move {
                    if point == HookPoint::Archived {
                        reached.notify_one();
                        drop(release.acquire().await.unwrap());
                    }
                })
            })
        };
        let options = ServerOptions {
            archive: Some(Arc::new(archive)),
            hook: Some(hook),
            ..ServerOptions::default()
        };
        let server = ScryServer::new(
            AppState::new(None),
            Arc::new(EchoExecutor::default()),
            options,
        );
        let call = spawn_call(&server, drawing("DROPPED"));
        tokio::time::timeout(Duration::from_secs(10), reached.notified())
            .await
            .expect("the call saved its version");
        call.abort();
        assert!(
            call.await.unwrap_err().is_cancelled(),
            "the call was dropped"
        );
        release.add_permits(1);
        assert!(
            eventually(|| server.board_ops.locks.lock().unwrap().is_empty()).await,
            "the dropped call's work finished"
        );
        let board = server.state.boards.read().await.get("b").map(|b| b.version);
        assert_eq!(board, Some(1), "the saved version was published");
        let log = log_entries(&server);
        assert_eq!(log.len(), 1, "the cell was logged: {log:?}");
        assert_eq!(log[0]["status"], "ok", "{}", log[0]);
        assert_eq!(log[0]["board_version"]["version"], 1, "{}", log[0]);
    }

    /// A server (no archive) whose calls drawing `label` wait at
    /// [`HookPoint::Archived`] (version saved, not yet published) until
    /// `release` gets a permit; `reached` is notified when one gets there.
    fn server_holding_at_archived(
        label: &'static str,
    ) -> (
        ScryServer,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Semaphore>,
    ) {
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let hook: Hook = {
            let (reached, release) = (reached.clone(), release.clone());
            Arc::new(move |point, _, code: &str| {
                let hold = point == HookPoint::Archived && code.contains(label);
                let (reached, release) = (reached.clone(), release.clone());
                Box::pin(async move {
                    if hold {
                        reached.notify_one();
                        drop(release.acquire().await.unwrap());
                    }
                })
            })
        };
        let options = ServerOptions {
            hook: Some(hook),
            ..ServerOptions::default()
        };
        let server = ScryServer::new(
            AppState::new(None),
            Arc::new(EchoExecutor::default()),
            options,
        );
        (server, reached, release)
    }

    /// A call dropped while its numbered task is still processing its
    /// output: the task is in the in-flight tracker, so a shutdown waiting
    /// on the tracker waits for it (its version published, its cell
    /// logged) rather than only for the dropped call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_in_flight_tracker_waits_for_a_dropped_calls_numbered_task() {
        let (server, reached, release) = server_holding_at_archived("HELD");
        let call = spawn_call(&server, drawing("HELD"));
        tokio::time::timeout(Duration::from_secs(10), reached.notified())
            .await
            .expect("the cell ran and saved its version");
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());

        let tracker = server.in_flight();
        tracker.close();
        let mut wait = Box::pin(tracker.wait());
        assert!(
            futures_poll_once(&mut wait).await.is_none(),
            "the tracker is idle while a numbered task still runs"
        );
        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the tracker is idle once the numbered task is done");
        let board = server.state.boards.read().await.get("b").map(|b| b.version);
        assert_eq!(board, Some(1), "the held version was published");
    }

    /// A reset seen only by a call whose result never reached its client
    /// (cancelled, or dropped, after its cell ran, while its output was
    /// being processed) is still reported by the next answered call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_result_was_never_returned_is_reported_next() {
        for abort in [false, true] {
            let (server, reached, release) = server_holding_at_archived("RESET");
            let first = spawn_call(&server, drawing("FIRST")).await.unwrap();
            assert_eq!(first.is_error, Some(false), "{}", text_of(&first));

            // restart: true starts a new namespace; its cell draws, and is
            // held after its version is saved.
            let ct = CancellationToken::new();
            let reset = {
                let (server, ct) = (server.clone(), ct.clone());
                let call = CellCall {
                    restart: true,
                    ..drawing("RESET")
                };
                tokio::spawn(async move { server.execute(call, &ct).await })
            };
            tokio::time::timeout(Duration::from_secs(10), reached.notified())
                .await
                .expect("the reset cell ran and saved its version");
            if abort {
                reset.abort();
                release.add_permits(1);
                assert!(reset.await.unwrap_err().is_cancelled());
            } else {
                ct.cancel();
                release.add_permits(1);
                // The cell had run: its (unseen) result still comes back.
                let r = reset.await.unwrap();
                assert!(text_of(&r).contains("Cell: b#2"), "{}", text_of(&r));
            }
            assert!(
                eventually(|| server.board_ops.locks.lock().unwrap().is_empty()).await,
                "the reset call's work finished"
            );

            let next = spawn_call(&server, drawing("NEXT")).await.unwrap();
            let text = text_of(&next);
            assert!(
                text.contains("has had a new Python namespace since cell b#2"),
                "abort={abort}: {text}"
            );
            assert!(text.contains("restart: true"), "abort={abort}: {text}");
            // Said once.
            let after = spawn_call(&server, drawing("AFTER")).await.unwrap();
            assert!(!text_of(&after).contains("NOTE"), "{}", text_of(&after));
        }
    }

    /// A call dropped while its cell runs: the cell is cancelled, and still
    /// logged, before the notebook is free again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_dropped_while_running_logs_its_cell_as_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let (archive, _) = Archive::open(&tmp.path().join("state")).expect("open archive");
        let executor = Arc::new(EchoExecutor {
            run_gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
            ..EchoExecutor::default()
        });
        let options = ServerOptions {
            archive: Some(Arc::new(archive)),
            ..ServerOptions::default()
        };
        let server = ScryServer::new(AppState::new(None), executor.clone(), options);
        let call = spawn_call(&server, drawing("DROPPED"));
        assert!(
            eventually(|| executor
                .runs_started
                .load(std::sync::atomic::Ordering::SeqCst)
                == 1)
            .await,
            "the cell started"
        );
        call.abort();
        assert!(
            call.await.unwrap_err().is_cancelled(),
            "the call was dropped"
        );
        assert!(
            eventually(|| server.board_ops.locks.lock().unwrap().is_empty()).await,
            "the dropped call's work finished"
        );
        let log = log_entries(&server);
        assert_eq!(log.len(), 1, "the cell was logged: {log:?}");
        assert_eq!(log[0]["status"], "cancelled", "{}", log[0]);
        assert!(
            log[0]["error"].as_str().unwrap().contains("dropped"),
            "{}",
            log[0]
        );
    }

    // --- notebook_close tells the truth about the slot -----------------------

    /// A close whose worker the kernel won't let go of (the reap stalls):
    /// the result must not claim the slot was freed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_a_notebook_whose_worker_lingers_says_the_slot_is_still_taken() {
        use crate::exec::{WorkerConfig, WorkerExecutor};
        use std::os::unix::fs::PermissionsExt;
        const PRELUDE: &str = include_str!("../tests/common/fake_worker_prelude.py");
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("fake-worker.py");
        std::fs::write(&script, format!("{PRELUDE}ready()\nserve_runs()\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (stall, stalled) = tokio::sync::watch::channel(true);
        let mut config = WorkerConfig::new(&script);
        config.hooks.stall_reap = Some(stalled);
        config.hooks.reap_timeout = Some(Duration::from_millis(200));
        let executor = Arc::new(WorkerExecutor::new(config));
        let server = ScryServer::new(
            AppState::new(None),
            executor.clone(),
            ServerOptions::default(),
        );
        executor.create("n").await.unwrap();

        let r = server
            .close_notebook("n".into(), &CancellationToken::new())
            .await;
        let text = text_of(&r);
        assert!(!text.contains("slot freed"), "{text}");
        assert!(text.contains("not confirmed"), "{text}");
        assert!(text.contains("stay reserved"), "{text}");
        assert_eq!(executor.notebooks(), ["n"], "the name is still reserved");

        stall.send_replace(false);
        let released = tokio::time::timeout(Duration::from_secs(10), async {
            while !executor.notebooks().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(released.is_ok(), "released once reaped");
        executor.shutdown(Duration::from_secs(5)).await;
    }

    /// A close or a restart whose call is dropped while its worker is torn
    /// down still records why the next namespace is new: the teardown goes
    /// on without the call, and so does the record of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_or_restart_dropped_during_teardown_keeps_its_reason() {
        use crate::exec::{WorkerConfig, WorkerExecutor};
        use std::os::unix::fs::PermissionsExt;
        const PRELUDE: &str = include_str!("../tests/common/fake_worker_prelude.py");
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("fake-worker.py");
        std::fs::write(&script, format!("{PRELUDE}ready()\nserve_runs()\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let python = |restart: bool| CellCall {
            tool: Tool::Python,
            notebook: "n".into(),
            code: "x = 1".into(),
            loadout: None,
            restart,
            timeout: Duration::from_secs(30),
            canvas: None,
            alt: String::new(),
        };
        for restart in [false, true] {
            let (stall, stalled) = tokio::sync::watch::channel(false);
            let mut config = WorkerConfig::new(&script);
            config.hooks.stall_reap = Some(stalled);
            config.hooks.reap_timeout = Some(Duration::from_secs(60));
            let executor = Arc::new(WorkerExecutor::new(config));
            let server = ScryServer::new(
                AppState::new(None),
                executor.clone(),
                ServerOptions::default(),
            );
            let first = spawn_call(&server, python(false)).await.unwrap();
            assert_eq!(first.is_error, Some(false), "{}", text_of(&first));

            // The worker's teardown stalls (it isn't reaped); the call
            // waiting on it is dropped meanwhile.
            stall.send_replace(true);
            let waiter = if restart {
                spawn_call(&server, python(true))
            } else {
                let server = server.clone();
                tokio::spawn(async move {
                    server
                        .close_notebook("n".into(), &CancellationToken::new())
                        .await
                })
            };
            assert!(
                eventually(|| executor.notebook_loadout("n").is_none()).await,
                "teardown started"
            );
            waiter.abort();
            assert!(waiter.await.unwrap_err().is_cancelled());
            stall.send_replace(false);
            assert!(
                eventually(|| executor.notebooks().is_empty()
                    && server.board_ops.locks.lock().unwrap().is_empty())
                .await,
                "torn down"
            );

            let next = spawn_call(&server, python(false)).await.unwrap();
            let text = text_of(&next);
            let why = if restart {
                "a restart was requested (restart: true)"
            } else {
                "it was closed (notebook_close)"
            };
            assert!(text.contains(why), "restart={restart}: {text}");
            assert!(!text.contains("scry was restarted"), "{text}");
            executor.shutdown(Duration::from_secs(5)).await;
        }
    }

    /// The last step of saving a version (syncing its directory after the
    /// metadata is in place) fails: the version's files are there, so the
    /// result must not say it wasn't saved, but that it may appear after a
    /// restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_final_sync_says_the_version_may_appear_after_a_restart() {
        let (tmp, server) = held_server(ArchiveHold::CommitSync, Held::Fail);
        let r = spawn_call(&server, drawing("UNSYNCED")).await.unwrap();
        let text = text_of(&r);
        assert_eq!(r.is_error, Some(true), "{text}");
        assert!(text.contains("ARCHIVE ERROR"), "{text}");
        assert!(!text.contains("NOT saved"), "{text}");
        assert!(text.contains("may appear after a restart"), "{text}");
        assert!(
            tmp.path().join("state/boards/b/v000001.json").exists(),
            "the metadata is in place"
        );
        let board = server.state.boards.read().await.get("b").map(|b| b.version);
        assert_eq!(board, None, "not published: the save didn't complete");
    }

    /// Such a version isn't shown here, but a restart would show it: deleting
    /// the board must cover it, and its cell must be findable as its source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unsynced_version_can_be_deleted_and_keeps_its_source() {
        let (tmp, server) = held_server(ArchiveHold::CommitSync, Held::Fail);
        let r = spawn_call(&server, drawing("UNSYNCED")).await.unwrap();
        assert_eq!(r.is_error, Some(true), "{}", text_of(&r));

        let reader = server.archive().unwrap().reader().unwrap();
        let code = reader.cell_code("b", 1, 1).unwrap();
        assert!(
            code.as_ref().is_ok_and(|c| c.contains("UNSYNCED")),
            "{code:?}"
        );

        let ct = CancellationToken::new();
        let r = server.delete("b".into(), &ct).await;
        assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
        let marker = std::fs::read(tmp.path().join("state/boards/b/deleted")).unwrap();
        let marker: serde_json::Value = serde_json::from_slice(&marker).unwrap();
        assert_eq!(marker["version"], 1, "a restart would show version 1");

        let r = server.delete("b".into(), &ct).await;
        assert!(text_of(&r).contains("already deleted"), "{}", text_of(&r));
    }

    /// A save that failed before it was committed left nothing a restart
    /// could show: there is no board to delete, and a deleted one stays so.
    /// Deleting a live board names the version it showed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_save_leaves_nothing_to_delete() {
        let (tmp, server) = held_server(ArchiveHold::SaveVersion, Held::Fail);
        let ct = CancellationToken::new();
        let fail_next = || {
            let archive = server.archive().unwrap();
            *archive.hold.lock().unwrap() = Some((ArchiveHold::SaveVersion, Held::Fail));
        };
        let r = spawn_call(&server, drawing("FAILS")).await.unwrap();
        assert!(text_of(&r).contains("NOT saved"), "{}", text_of(&r));
        let r = server.delete("b".into(), &ct).await;
        assert_eq!(r.is_error, Some(true), "{}", text_of(&r));
        assert!(
            text_of(&r).contains("no board named 'b'"),
            "{}",
            text_of(&r)
        );
        assert!(!tmp.path().join("state/boards/b/deleted").exists());

        // Version 2 is shown; version 3 fails.
        let r = spawn_call(&server, drawing("SHOWN")).await.unwrap();
        assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
        fail_next();
        spawn_call(&server, drawing("FAILS")).await.unwrap();
        let r = server.delete("b".into(), &ct).await;
        assert!(text_of(&r).contains("(was version 2)"), "{}", text_of(&r));

        fail_next();
        spawn_call(&server, drawing("FAILS")).await.unwrap();
        let r = server.delete("b".into(), &ct).await;
        assert!(text_of(&r).contains("already deleted"), "{}", text_of(&r));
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
