//! Shared helpers for scry-mcp integration tests.
#![allow(dead_code)] // each test crate uses a different subset

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use scry_mcp::board::AppState;
use scry_mcp::exec::{WorkerConfig, WorkerExecutor};
use scry_mcp::server::{ScryServer, ServerOptions};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::DuplexStream;

/// The real binary, run as `scry-mcp worker` by the executor. (In a test,
/// `current_exe()` is the test harness, not scry-mcp.)
pub const BIN: &str = env!("CARGO_BIN_EXE_scry-mcp");

/// Worker config with the shipped defaults (sandbox on).
pub fn worker_config() -> WorkerConfig {
    WorkerConfig::new(BIN)
}

pub fn executor(config: WorkerConfig) -> WorkerExecutor {
    WorkerExecutor::new(config)
}

/// A sandbox-off executor with a short grace period, for tests that need
/// `time`, `os`, `ctypes`, ...
pub fn open_executor() -> WorkerExecutor {
    let mut config = worker_config();
    config.sandbox = false;
    config.interrupt_grace = Duration::from_secs(1);
    WorkerExecutor::new(config)
}

/// Large enough for a base64 PNG in one tools/call response without the
/// duplex applying backpressure mid-line (it would still work, just slower).
const DUPLEX_BUF: usize = 1 << 20;

/// A fresh, headless server: no gallery, no output dir, default executor.
pub fn scry_server() -> ScryServer {
    scry_server_with(worker_config(), ServerOptions::default())
}

pub fn scry_server_with(config: WorkerConfig, options: ServerOptions) -> ScryServer {
    ScryServer::new(
        AppState::new(None, None),
        Arc::new(WorkerExecutor::new(config)),
        options,
    )
}

/// Start a `ScryServer` on one end of an in-memory duplex and return the
/// other end for a client. The server task lives until the client hangs up.
pub fn spawn_in_process_server() -> DuplexStream {
    spawn_server(scry_server())
}

pub fn spawn_server(server: ScryServer) -> DuplexStream {
    let (server_io, client_io) = tokio::io::duplex(DUPLEX_BUF);
    tokio::spawn(async move {
        // A handshake failure is the test's business; it surfaces on the
        // client side as a startup error, so only log it here.
        match server.serve(server_io).await {
            Ok(running) => {
                let _ = running.waiting().await;
            }
            Err(e) => eprintln!("in-process server failed to start: {e:?}"),
        }
    });
    client_io
}

/// Client config requesting `version`. With the default `serve` this drives
/// the `initialize` handshake; with `ClientLifecycleMode::Discover` the
/// version is ignored in favour of the lifecycle's preferred versions.
pub fn client_config(version: rmcp::model::ProtocolVersion) -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("scry-mcp-tests", env!("CARGO_PKG_VERSION")),
    )
    .with_protocol_version(version)
}

/// Build a `tools/call` for `whiteboard`.
pub fn whiteboard_call(name: &str, code: &str) -> CallToolRequestParams {
    let Value::Object(args) = json!({ "name": name, "code": code }) else {
        unreachable!("json! object literal is an object");
    };
    CallToolRequestParams::new("whiteboard").with_arguments(args)
}

/// Code that produces a small, valid SVG.
pub const VALID_SVG_CODE: &str = r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="40" height="30"><rect width="40" height="30" fill="red"/></svg>')"#;

/// Code that produces SVG with an unescaped `&` — not well-formed XML.
pub const MALFORMED_SVG_CODE: &str = r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="40" height="30"><text>Q&A</text></svg>')"#;

/// Code that raises inside a nested call so a real traceback has frames.
pub const RAISING_CODE: &str =
    "def explode():\n    raise ValueError('kaboom from scry test')\n\nexplode()\n";

/// Serialize a tool result to JSON so assertions read like the wire format.
pub fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("result serializes")
}

/// All `text` blocks of a serialized CallToolResult, joined.
pub fn result_text(result: &Value) -> String {
    result["content"]
        .as_array()
        .expect("content array")
        .iter()
        .filter(|c| c["type"] == "text")
        .map(|c| c["text"].as_str().expect("text block has text"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn is_error(result: &Value) -> bool {
    result["isError"].as_bool().unwrap_or(false)
}

/// Whether `pid` is gone: no /proc entry, or a zombie awaiting its reaper.
pub fn pid_gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat_state(&stat) == Some('Z'),
    }
}

/// Whether /proc has any entry (zombie included) for `pid`.
pub fn pid_exists(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// The state letter from /proc/<pid>/stat (after the parenthesized comm).
pub fn stat_state(stat: &str) -> Option<char> {
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

/// Field `n` (1-based, as in proc(5)) of /proc/<pid>/stat.
pub fn stat_field(pid: u32, n: usize) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after comm start at 3.
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(n - 3)?.parse().ok()
}

/// Poll `cond` every 50 ms until it holds or `within` passes.
pub async fn eventually(within: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = tokio::time::Instant::now() + within;
    loop {
        if cond() {
            return true;
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Direct children of `pid`, from /proc/<pid>/task/*/children.
pub fn children_of(pid: u32) -> Vec<u32> {
    let mut kids = Vec::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return kids;
    };
    for task in tasks.flatten() {
        if let Ok(list) = std::fs::read_to_string(task.path().join("children")) {
            kids.extend(
                list.split_whitespace()
                    .filter_map(|p| p.parse::<u32>().ok()),
            );
        }
    }
    kids.sort();
    kids.dedup();
    kids
}
