//! Shared helpers for scry-mcp integration tests.
#![allow(dead_code)] // each test crate uses a different subset

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use scry_mcp::board::AppState;
use scry_mcp::server::ScryServer;
use serde_json::{Value, json};
use tokio::io::DuplexStream;

/// The embedded interpreter is process-global and `execute_python` swaps the
/// process-global `sys.stdout`, so two tests executing Python on parallel
/// threads can steal each other's output. Every test in this process that
/// executes Python in-process must hold this lock for its whole body.
///
/// Phase 1 (worker processes) removes the shared interpreter and this lock.
pub static PYTHON_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Large enough for a base64 PNG in one tools/call response without the
/// duplex applying backpressure mid-line (it would still work, just slower).
const DUPLEX_BUF: usize = 1 << 20;

/// A fresh, headless server: no gallery, no output dir.
pub fn scry_server() -> ScryServer {
    ScryServer::new(AppState::new(None, None))
}

/// Start a `ScryServer` on one end of an in-memory duplex and return the
/// other end for a client. The server task lives until the client hangs up.
pub fn spawn_in_process_server() -> DuplexStream {
    let (server_io, client_io) = tokio::io::duplex(DUPLEX_BUF);
    tokio::spawn(async move {
        // A handshake failure is the test's business; it surfaces on the
        // client side as a startup error, so only log it here.
        match scry_server().serve(server_io).await {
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
