//! In-process MCP tests: an rmcp client talks to `ScryServer` over
//! `tokio::io::duplex`, exercising both lifecycles the server must support:
//!
//! - 2025-11-25 and earlier: the `initialize` handshake.
//! - 2026-07-28: stateless, `server/discover` + per-request `_meta`, no
//!   `initialize` at all (SEP-2575 / SEP-2567).

mod common;

use common::*;
use rmcp::model::ProtocolVersion;
use rmcp::service::RunningService;
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

type Client = RunningService<RoleClient, rmcp::model::ClientConfig>;

async fn initialize_client(version: ProtocolVersion) -> Client {
    client_config(version)
        .serve(spawn_in_process_server())
        .await
        .expect("initialize handshake should succeed")
}

async fn discover_client() -> Client {
    client_config(ProtocolVersion::LATEST)
        .serve_with_lifecycle(
            spawn_in_process_server(),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("server/discover startup should succeed")
}

async fn tool_names(client: &Client) -> Vec<String> {
    client
        .list_all_tools()
        .await
        .expect("tools/list")
        .into_iter()
        .map(|t| t.name.into_owned())
        .collect()
}

// --- lifecycle -------------------------------------------------------------

#[tokio::test]
async fn initialize_2025_11_25_handshake() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = initialize_client(ProtocolVersion::V_2025_11_25).await;
    let info = client.peer_info().expect("server info after initialize");
    assert_eq!(info.protocol_version, ProtocolVersion::V_2025_11_25);
    let server_info = info
        .server_info
        .as_ref()
        .expect("initialize carries serverInfo");
    assert_eq!(server_info.name, "scry-mcp");
    assert!(
        info.capabilities.tools.is_some(),
        "tools capability advertised"
    );
    client.cancel().await.expect("cancel");
}

/// A client asking `initialize` for a version that has no handshake (or one
/// we don't know) must be answered with the newest handshake version the
/// server supports. Pinning an older version in `get_info()` breaks this: the
/// pin becomes the fallback, so such clients get downgraded to it.
#[tokio::test]
async fn initialize_negotiates_newest_handshake_version() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = initialize_client(ProtocolVersion::LATEST).await;
    let info = client.peer_info().expect("server info after initialize");
    assert_eq!(
        info.protocol_version,
        ProtocolVersion::LATEST_WITH_INITIALIZE,
        "server should fall back to its newest initialize-capable version"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn discover_2026_07_28_stateless_lifecycle() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let info = client.peer_info().expect("server info after discover");
    assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
    let server_info = info
        .server_info
        .as_ref()
        .expect("discover carries serverInfo");
    assert_eq!(server_info.name, "scry-mcp");

    // No initialize was sent (Discover mode never falls back); tools/list
    // must work on per-request metadata alone.
    let names = tool_names(&client).await;
    assert!(
        names.contains(&"whiteboard_write".to_string()),
        "got {names:?}"
    );
    client.cancel().await.expect("cancel");
}

/// The same lifecycle on the wire, without rmcp's client: proves the server
/// answers `server/discover` and a `tools/list` with no `initialize` ever sent,
/// and shows exactly what a 2026-07-28 client sees.
#[tokio::test]
async fn discover_raw_json_rpc_without_initialize() {
    let _wd = Watchdog::new(WATCHDOG);
    let io = spawn_in_process_server();
    let (read, mut write) = tokio::io::split(io);
    let mut lines = BufReader::new(read).lines();

    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "raw-test", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let mut send = async |msg: Value| {
        let mut line = serde_json::to_vec(&msg).unwrap();
        line.push(b'\n');
        write.write_all(&line).await.unwrap();
    };

    send(json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta": meta}})).await;
    let discover: Value = serde_json::from_str(
        &tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .expect("server did not answer within 10s")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(discover["id"], 1, "{discover}");
    let result = &discover["result"];
    let versions: Vec<&str> = result["supportedVersions"]
        .as_array()
        .unwrap_or_else(|| panic!("supportedVersions missing: {discover}"))
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(versions.contains(&"2026-07-28"), "{versions:?}");
    assert!(versions.contains(&"2025-11-25"), "{versions:?}");
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "scry-mcp",
        "{discover}"
    );
    assert!(result["capabilities"]["tools"].is_object(), "{discover}");

    send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta": meta}})).await;
    let list: Value = serde_json::from_str(
        &tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .expect("server did not answer within 10s")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list["id"], 2, "{list}");
    assert!(list.get("error").is_none(), "tools/list failed: {list}");
    assert_eq!(
        list["result"]["resultType"], "complete",
        "2026-07-28 results carry resultType: {list}"
    );
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "notebook_close",
            "scry_cell",
            "whiteboard_delete",
            "whiteboard_list",
            "whiteboard_view",
            "whiteboard_write",
        ]
    );
}

// --- tools/list ------------------------------------------------------------

#[tokio::test]
async fn tools_list_is_deterministic() {
    let _wd = Watchdog::new(WATCHDOG);
    // Two independent servers and two lifecycles: the order must not depend
    // on HashMap iteration or on which handshake the client used.
    let a = initialize_client(ProtocolVersion::V_2025_11_25).await;
    let b = discover_client().await;
    let expected = [
        "notebook_close",
        "scry_cell",
        "whiteboard_delete",
        "whiteboard_list",
        "whiteboard_view",
        "whiteboard_write",
    ];
    assert_eq!(tool_names(&a).await, expected);
    assert_eq!(tool_names(&b).await, expected);
    assert_eq!(tool_names(&a).await, expected, "stable on repeat");
    a.cancel().await.expect("cancel");
    b.cancel().await.expect("cancel");
}

// --- whiteboard round-trips (each board runs in a worker process) ----------

#[tokio::test]
async fn whiteboard_renders_png_over_both_lifecycles() {
    let _wd = Watchdog::new(WATCHDOG);
    for client in [
        initialize_client(ProtocolVersion::V_2025_11_25).await,
        discover_client().await,
    ] {
        let result = to_json(
            &client
                .call_tool(whiteboard_call("roundtrip", VALID_SVG_CODE))
                .await
                .expect("tools/call"),
        );
        assert!(!is_error(&result), "{result}");
        let content = result["content"].as_array().unwrap();
        let image = content
            .iter()
            .find(|c| c["type"] == "image")
            .unwrap_or_else(|| panic!("no image block: {result}"));
        assert_eq!(image["mimeType"], "image/png");
        assert!(!image["data"].as_str().unwrap().is_empty());
        let text = result_text(&result);
        assert!(text.contains("Board: roundtrip"), "{text}");
        assert!(text.contains("Size: 40x30"), "{text}");
        client.cancel().await.expect("cancel");
    }
}

#[tokio::test]
async fn whiteboard_rejects_malformed_svg() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let result = to_json(
        &client
            .call_tool(whiteboard_call("bad-xml", MALFORMED_SVG_CODE))
            .await
            .expect("tools/call returns a result, not a protocol error"),
    );
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(text.contains("well-formed XML"), "{text}");
    assert!(
        !result["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "image"),
        "no image for malformed SVG: {result}"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn whiteboard_reports_python_traceback() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let result = to_json(
        &client
            .call_tool(whiteboard_call("raises", RAISING_CODE))
            .await
            .expect("tools/call returns a result, not a protocol error"),
    );
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(text.contains("ValueError: kaboom from scry test"), "{text}");
    assert!(text.contains("Traceback (most recent call last)"), "{text}");
    assert!(
        text.contains("in explode"),
        "traceback names the raising frame: {text}"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn whiteboard_returns_stdout() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = initialize_client(ProtocolVersion::V_2025_11_25).await;
    let code = format!("print('scry-stdout-marker')\n{VALID_SVG_CODE}");
    let result = to_json(
        &client
            .call_tool(whiteboard_call("stdout", &code))
            .await
            .expect("tools/call"),
    );
    assert!(!is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(
        text.contains("--- stdout ---\nscry-stdout-marker"),
        "stdout captured: {text}"
    );
    client.cancel().await.expect("cancel");
}

// --- workers, sandbox posture, interrupts (phase 1) ---------------------------

use scry_mcp::server::ServerOptions;
use std::time::Duration;

async fn client_for(server: scry_mcp::server::ScryServer) -> Client {
    client_config(ProtocolVersion::V_2025_11_25)
        .serve(spawn_server(server))
        .await
        .expect("initialize")
}

async fn call(client: &Client, board: &str, code: &str) -> Value {
    let call = client.call_tool(whiteboard_call(board, code));
    to_json(
        &tokio::time::timeout(Duration::from_secs(60), call)
            .await
            .unwrap_or_else(|_| panic!("tools/call on {board} took over 60s"))
            .expect("tools/call returns a result"),
    )
}

fn fast_options(secs: u64) -> ServerOptions {
    ServerOptions {
        exec_timeout: Duration::from_secs(secs),
        ..ServerOptions::default()
    }
}

/// The server renders and stores boards but never runs Python itself; every
/// cell goes to a worker process.
#[tokio::test]
async fn server_process_never_initializes_python() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let result = call(&client, "no-python-here", VALID_SVG_CODE).await;
    assert!(!is_error(&result), "{result}");
    assert_eq!(
        unsafe { pyo3::ffi::Py_IsInitialized() },
        0,
        "the server process must not start an interpreter"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn tool_description_and_instructions_state_the_sandbox_posture() {
    let _wd = Watchdog::new(WATCHDOG);
    for sandbox in [true, false] {
        let mut config = worker_config();
        config.sandbox = sandbox;
        let client = client_for(scry_server_with(config, fast_options(7))).await;
        let tools = client.list_all_tools().await.expect("tools/list");
        for t in &tools {
            let desc = t.description.as_deref().unwrap();
            assert!(
                !desc.contains("sandbox") && !desc.contains("Archive:"),
                "posture is stated once, in the instructions: {desc}"
            );
        }
        let text = client
            .peer_info()
            .unwrap()
            .instructions
            .clone()
            .unwrap_or_default();
        if sandbox {
            assert!(text.contains("Python sandbox: ON"), "{text}");
            assert!(
                text.contains("math, random, json"),
                "lists the allowlist: {text}"
            );
            assert!(text.contains("open()"), "names disabled builtins: {text}");
            assert!(
                text.contains("can still write files and reach the network"),
                "{text}"
            );
        } else {
            assert!(text.contains("Python sandbox: OFF"), "{text}");
            assert!(text.contains("unrestricted"), "{text}");
        }
        assert!(text.contains("7s"), "states the cell timeout: {text}");
        // The whiteboard comes first, then the notebook.
        assert!(
            text.find("whiteboard_write").unwrap() < text.find("`scry_cell`").unwrap(),
            "{text}"
        );
        client.cancel().await.expect("cancel");
    }
}

/// Astra (kaijutsu): make the "shared, retained, unsandboxed status obvious
/// before use". Both the instructions and the tool description say who
/// shares the instance, naming the socket.
#[tokio::test]
async fn tool_description_and_instructions_state_the_instance_posture() {
    let _wd = Watchdog::new(WATCHDOG);
    use scry_mcp::board::{AppState, GalleryLocation};
    use scry_mcp::server::{Instance, ScryServer};
    use std::path::PathBuf;
    use std::sync::Arc;

    let socket = PathBuf::from("/run/user/1000/scry/team.sock");
    let shared = ServerOptions {
        instance: Instance::Shared {
            socket: socket.clone(),
        },
        ..fast_options(7)
    };
    for (options, shared_expected) in [(fast_options(7), false), (shared, true)] {
        let gallery = GalleryLocation::Unix {
            socket: PathBuf::from("/run/user/1000/scry/gallery.sock"),
        };
        let server = ScryServer::new(
            AppState::new(Some(gallery)),
            Arc::new(executor(worker_config())),
            options,
        );
        let client = client_for(server).await;
        let tools = client.list_all_tools().await.expect("tools/list");
        let instructions = client
            .peer_info()
            .unwrap()
            .instructions
            .clone()
            .unwrap_or_default();
        if shared_expected {
            assert!(instructions.contains("Instance: SHARED"), "{instructions}");
            assert!(
                instructions.contains("/run/user/1000/scry/team.sock"),
                "{instructions}"
            );
            assert!(instructions.contains("private material"), "{instructions}");
        } else {
            assert!(
                instructions.contains("private to this client (stdio)"),
                "{instructions}"
            );
            assert!(!instructions.contains("SHARED"), "{instructions}");
        }
        for t in &tools {
            let desc = t.description.as_deref().unwrap();
            assert_eq!(
                desc.contains("SHARED instance: other clients see and can change boards"),
                shared_expected,
                "{}: {desc}",
                t.name
            );
        }
        assert!(
            instructions.contains("gallery.sock"),
            "instructions name the gallery: {instructions}"
        );
        assert!(
            instructions.contains("Archive: OFF") && instructions.contains("memory only"),
            "instructions state retention: {instructions}"
        );
        client.cancel().await.expect("cancel");
    }
}

#[tokio::test]
async fn whiteboard_sandbox_errors_are_specific() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let result = call(&client, "sandboxed", "import os").await;
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(
        text.contains("import of 'os' is blocked by the scry sandbox"),
        "{text}"
    );
    let result = call(
        &client,
        "sandboxed",
        &format!("import math\nr = math.floor(9.5)\n{VALID_SVG_CODE}"),
    )
    .await;
    assert!(
        !is_error(&result),
        "import statements work for allowlisted modules: {result}"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn whiteboard_reports_interrupt_and_keeps_state() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = client_for(scry_server_with(worker_config(), fast_options(1))).await;
    assert!(!is_error(&call(&client, "spin", "x = 5").await));
    let result = call(&client, "spin", "print('spinning')\nwhile True: pass").await;
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(text.contains("Execution interrupted"), "{text}");
    assert!(text.contains("1s deadline"), "{text}");
    assert!(
        text.contains("still alive and keeps its Python state"),
        "{text}"
    );
    assert!(text.contains("KeyboardInterrupt"), "{text}");
    assert!(text.contains("--- stdout ---\nspinning"), "{text}");

    let result = call(&client, "spin", "print('x is', x)").await;
    let text = result_text(&result);
    assert!(text.contains("x is 5"), "{text}");
    assert!(!text.contains("restarted"), "{text}");
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn whiteboard_reports_kill_then_restart() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.interrupt_grace = Duration::from_secs(1);
    config.sandbox = false; // for `import signal`
    let client = client_for(scry_server_with(config, fast_options(1))).await;
    assert!(!is_error(&call(&client, "mule", VALID_SVG_CODE).await));
    assert!(!is_error(&call(&client, "mule", "y = 1").await));
    // Ignores SIGINT however early the deadline signal lands.
    let stubborn =
        "import signal\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\nwhile True: pass\n";
    let result = call(&client, "mule", stubborn).await;
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(text.contains("Execution killed"), "{text}");
    assert!(
        text.contains("was sent SIGINT and did not stop within 1s"),
        "{text}"
    );
    assert!(text.contains("lost all of its Python state"), "{text}");

    let result = call(&client, "mule", "print('y' in globals())").await;
    assert!(!is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(
        after_cell_line(&text, "mule")
            .starts_with("NOTE: board 'mule' was restarted with a fresh Python interpreter"),
        "the restart is said first, after the cell id: {text}"
    );
    assert!(text.contains("was lost"), "{text}");
    assert!(text.contains("--- stdout ---\nFalse"), "{text}");

    // Said once, not on every call after.
    let text = result_text(&call(&client, "mule", "pass").await);
    assert!(!text.contains("restarted"), "{text}");
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn whiteboard_shows_stderr() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.sandbox = false;
    let client = client_for(scry_server_with(config, fast_options(10))).await;
    let code = format!("import sys\nprint('to-err', file=sys.stderr)\n{VALID_SVG_CODE}");
    let result = call(&client, "err", &code).await;
    assert!(!is_error(&result), "{result}");
    assert!(
        result_text(&result).contains("--- stderr ---\nto-err"),
        "{result}"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn whiteboard_worker_limit_is_a_clear_error() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.max_workers = 1;
    let client = client_for(scry_server_with(config, fast_options(10))).await;
    assert!(!is_error(&call(&client, "only", "pass").await));
    let result = call(&client, "second", "pass").await;
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(text.contains("worker limit is reached"), "{text}");
    assert!(text.contains("--max-workers"), "{text}");
    // The first board still works; the refused one left no board behind.
    assert!(!is_error(&call(&client, "only", "pass").await));
    let list = result_text(&to_json(
        &client
            .call_tool(rmcp::model::CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    ));
    assert!(!list.contains("second"), "{list}");
    client.cancel().await.expect("cancel");
}

/// A client that gives up on a call (rmcp's call_tool sends
/// notifications/cancelled when dropped) interrupts the cell instead of
/// leaving it spinning until the deadline.
#[tokio::test]
async fn cancelled_call_interrupts_the_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.sandbox = false; // the cell says it is running by creating a file
    // A deadline no test reaches: only the cancellation can stop the cell.
    let client = client_for(scry_server_with(config, fast_options(600))).await;
    assert!(!is_error(&call(&client, "cancel-me", "x = 3").await));
    let running = Marker::new("cancel-me");
    let spin = format!("{}\nwhile True: pass", running.touch_py());
    {
        let call = client.call_tool(whiteboard_call("cancel-me", &spin));
        tokio::pin!(call);
        tokio::select! {
            r = &mut call => panic!("the spin cell finished on its own: {r:?}"),
            _ = running.wait(Duration::from_secs(30)) => {}
        }
        // Dropped here, while the cell is known to be running.
    }
    let text = result_text(&call(&client, "cancel-me", "print('x =', x)").await);
    assert!(text.contains("x = 3"), "{text}");
    client.cancel().await.expect("cancel");
}

// --- one formatter for every post-execution response --------------------------

fn open_config() -> scry_mcp::exec::WorkerConfig {
    let mut config = worker_config();
    config.sandbox = false;
    config.interrupt_grace = Duration::from_secs(1);
    config
}

/// After a worker death, the restart notice and the cell's output come back
/// even when the new cell's SVG fails validation or rendering; otherwise the
/// model never learns its state was lost.
#[tokio::test]
async fn restart_notice_and_output_survive_svg_errors() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = client_for(scry_server_with(open_config(), fast_options(10))).await;
    for (bad_svg, expected) in [
        ("svg('<svg><unclosed')", "not well-formed XML"),
        (
            r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0"/>')"#,
            "SVG render failed",
        ),
    ] {
        let crash = call(&client, "phoenix", "import os\nos._exit(3)").await;
        assert!(is_error(&crash), "{crash}");
        let code = format!("print('marker-out')\n{bad_svg}");
        let result = call(&client, "phoenix", &code).await;
        assert!(is_error(&result), "{result}");
        let text = result_text(&result);
        assert!(
            after_cell_line(&text, "phoenix").starts_with("NOTE: board 'phoenix' was restarted"),
            "the restart is said first, after the cell id: {text}"
        );
        assert!(text.contains("--- stdout ---\nmarker-out"), "{text}");
        assert!(text.contains(expected), "{text}");
    }
    client.cancel().await.expect("cancel");
}

/// A cell that catches the KeyboardInterrupt and returns was not "stopped":
/// say that an interrupt was requested, that the cell swallowed it, that
/// its SVG was discarded, and that the state is kept.
#[tokio::test]
async fn swallowed_interrupt_is_reported_as_swallowed() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = client_for(scry_server_with(worker_config(), fast_options(1))).await;
    let code = format!(
        "try:\n    while True: pass\nexcept KeyboardInterrupt:\n    pass\nz = 7\n{VALID_SVG_CODE}"
    );
    let result = call(&client, "swallow", &code).await;
    assert!(is_error(&result), "{result}");
    let text = result_text(&result);
    assert!(text.contains("an interrupt was requested"), "{text}");
    assert!(text.contains("1s deadline"), "{text}");
    assert!(
        text.contains("caught the interrupt and returned normally"),
        "{text}"
    );
    assert!(!text.contains("was stopped"), "{text}");
    assert!(text.contains("svg() output was discarded"), "{text}");
    assert!(text.contains("keeps its Python state"), "{text}");
    assert!(
        !result["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "image"),
        "{result}"
    );
    let text = result_text(&call(&client, "swallow", "print('z =', z)").await);
    assert!(text.contains("z = 7"), "{text}");
    client.cancel().await.expect("cancel");
}

// --- per-board ordering across concurrent calls -------------------------------

use scry_mcp::board::{AppState, SharedState};
use scry_mcp::server::{HookPoint, ScryServer};
use std::sync::Arc;
use tokio::sync::Notify;

/// A hook that parks a call whose code contains `tag` at `point` until
/// `release` is notified, and notifies `parked` when it gets there.
fn park_hook(
    point: HookPoint,
    tag: &'static str,
    parked: Arc<Notify>,
    release: Arc<Notify>,
) -> scry_mcp::server::Hook {
    Arc::new(move |at, _board, code| {
        let hit = at == point && code.contains(tag);
        let parked = parked.clone();
        let release = release.clone();
        Box::pin(async move {
            if hit {
                parked.notify_one();
                release.notified().await;
            }
        })
    })
}

fn svg_with(label: &str) -> String {
    format!(
        r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><title>{label}</title><rect width="10" height="10"/></svg>')"#
    )
}

async fn board_svg(state: &SharedState, name: &str) -> Option<(String, usize)> {
    let boards = state.boards.read().await;
    boards
        .get(name)
        .map(|b| (b.svg.to_string(), b.history.len()))
}

/// Call A has run its cell and is about to publish; call B on the same board
/// arrives. B must not run (let alone publish) until A has published, so the
/// board ends with B's image, A's in history, and the archive's versions in
/// the same order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_call_never_publishes_before_an_earlier_one() {
    let _wd = Watchdog::new(WATCHDOG);
    let out = tempfile::tempdir().unwrap();
    let state = AppState::new(None);
    let (archive, _) = scry_mcp::archive::Archive::open(out.path()).expect("open archive");
    let (parked, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut options = fast_options(30);
    options.archive = Some(Arc::new(archive));
    options.hook = Some(park_hook(
        HookPoint::BeforePublish,
        "CALL_A",
        parked.clone(),
        release.clone(),
    ));
    let server = ScryServer::new(state.clone(), Arc::new(executor(worker_config())), options);
    let client = Arc::new(client_for(server).await);

    let a = {
        let client = client.clone();
        tokio::spawn(async move { call(&client, "order", &svg_with("CALL_A")).await })
    };
    parked.notified().await;
    let b = {
        let client = client.clone();
        tokio::spawn(async move { call(&client, "order", &svg_with("CALL_B")).await })
    };
    // Give B every chance to overtake A. It must still be waiting.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!b.is_finished(), "B finished while A was still publishing");
    release.notify_one();
    let a = a.await.unwrap();
    let b = b.await.unwrap();
    assert!(!is_error(&a), "{a}");
    assert!(!is_error(&b), "{b}");

    let (svg, history) = board_svg(&state, "order").await.expect("board stored");
    assert!(
        svg.contains("CALL_B"),
        "the later call's image is current: {svg}"
    );
    assert_eq!(history, 1, "A's image is in history");
    let dir = out.path().join("boards").join("order");
    let v1 = std::fs::read_to_string(dir.join("v000001.svg")).unwrap();
    let v2 = std::fs::read_to_string(dir.join("v000002.svg")).unwrap();
    assert!(v1.contains("CALL_A"), "A's image is version 1: {v1}");
    assert!(
        v2.contains("CALL_B"),
        "the later call's image is version 2: {v2}"
    );
    drop(client);
}

/// Two calls make first use of one board at once. The one that doesn't
/// create the notebook must still have its image stored, even if the
/// creator is slow to set the board up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_use_stores_both_results() {
    let _wd = Watchdog::new(WATCHDOG);
    let state = AppState::new(None);
    let (parked, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut options = fast_options(30);
    options.hook = Some(park_hook(
        HookPoint::Created,
        "CALL_A",
        parked.clone(),
        release.clone(),
    ));
    let server = ScryServer::new(state.clone(), Arc::new(executor(worker_config())), options);
    let client = Arc::new(client_for(server).await);

    let a = {
        let client = client.clone();
        tokio::spawn(async move { call(&client, "first", &svg_with("CALL_A")).await })
    };
    parked.notified().await;
    let b = {
        let client = client.clone();
        tokio::spawn(async move { call(&client, "first", &svg_with("CALL_B")).await })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    release.notify_one();
    let a = a.await.unwrap();
    let b = b.await.unwrap();
    assert!(!is_error(&a), "{a}");
    assert!(!is_error(&b), "{b}");
    let (svg, history) = board_svg(&state, "first").await.expect("board stored");
    assert!(svg.contains("CALL_B"), "{svg}");
    assert_eq!(history, 1, "A's image is in history: both were stored");
    drop(client);
}

/// A call cancelled while its notebook is still starting never runs its
/// cell, even once the notebook is up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_during_creation_never_runs_the_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ran = Marker::new("ran-after-cancel");
    let fake = FakeWorker::new(
        "slow-start",
        &format!(
            "time.sleep(2)\nready()\nm = recv()\nopen({}, 'w').close()\n\
             send({{'type': 'done', 'id': m['id'], 'result': {{'svg': None, 'error': None}}}})\n\
             serve_runs()",
            ran.py()
        ),
    );
    let client = client_for(scry_server_with(fake.config(), fast_options(30))).await;
    {
        let call = client.call_tool(whiteboard_call("slow", "x = 1"));
        tokio::pin!(call);
        tokio::select! {
            r = &mut call => panic!("the call finished during startup: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        // Dropped: rmcp sends notifications/cancelled.
    }
    // Startup takes 2s; give the cancelled call time to (wrongly) run.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!ran.exists(), "a cancelled call ran its cell");
    let r = call(&client, "slow", "x = 2").await;
    eprintln!("SANITY {r}");
    assert!(ran.exists(), "sanity: an uncancelled call runs");
    drop(client);
}

// --- what a board record says, and when one exists ----------------------------

/// An SVG smaller than any canvas the tests ask for.
const SMALL_SVG_CODE: &str = r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"><rect width="200" height="100"/></svg>')"#;

async fn board_list(client: &Client) -> String {
    result_text(&to_json(
        &client
            .call_tool(rmcp::model::CallToolRequestParams::new("whiteboard_list"))
            .await
            .expect("whiteboard_list"),
    ))
}

async fn board_size(state: &SharedState, name: &str) -> Option<(u32, u32)> {
    let boards = state.boards.read().await;
    boards.get(name).map(|b| (b.width, b.height))
}

/// `width`/`height` set the cell's `WIDTH`/`HEIGHT`; the size reported is
/// the published image's.
#[tokio::test]
async fn a_boards_size_is_the_published_images_not_the_canvas_asked_for() {
    let _wd = Watchdog::new(WATCHDOG);
    let state = AppState::new(None);
    let server = ScryServer::new(
        state.clone(),
        Arc::new(executor(worker_config())),
        ServerOptions::default(),
    );
    let client = client_for(server).await;
    let code = format!("print(f'canvas {{WIDTH}}x{{HEIGHT}}')\n{SMALL_SVG_CODE}");

    for (board, canvas, asked) in [
        ("defaulted", None, "800x600"),
        ("asked", Some((300, 400)), "300x400"),
    ] {
        let mut request = whiteboard_call(board, &code);
        if let Some((w, h)) = canvas {
            let args = request.arguments.as_mut().unwrap();
            args.insert("width".into(), json!(w));
            args.insert("height".into(), json!(h));
        }
        let r = to_json(&client.call_tool(request).await.expect("tools/call"));
        assert!(!is_error(&r), "{r}");
        let text = result_text(&r);
        assert!(text.contains(&format!("canvas {asked}")), "{text}");
        assert!(text.contains("Size: 200x100"), "{board}: {text}");
        assert_eq!(board_size(&state, board).await, Some((200, 100)), "{board}");
    }
    let list = board_list(&client).await;
    assert_eq!(list.matches("| 200x100 |").count(), 2, "{list}");

    // The image's size on record doesn't leak into a later call's canvas.
    let r = call(&client, "asked", "print(f'canvas {WIDTH}x{HEIGHT}')").await;
    assert!(result_text(&r).contains("canvas 800x600"), "{r}");
    client.cancel().await.expect("cancel");
}

/// Text in a font that isn't installed is still drawn, and the result says in
/// what, whichever tool drew it.
#[tokio::test]
async fn a_substituted_font_is_named_in_the_result() {
    let _wd = Watchdog::new(WATCHDOG);
    let server = ScryServer::new(
        AppState::new(None),
        Arc::new(executor(worker_config())),
        ServerOptions::default(),
    );
    let client = client_for(server).await;
    let code = "svg('<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\">\
                <text y=\"15\" font-family=\"No Such Family\">hi</text></svg>')";
    let told = "Font 'No Such Family' is not installed; its text is drawn in 'DejaVu Sans'";
    let r = call(&client, "w", code).await;
    assert!(!is_error(&r) && result_text(&r).contains(told), "{r}");
    let Value::Object(args) = json!({ "notebook": "p", "code": code }) else {
        unreachable!()
    };
    let r = to_json(
        &client
            .call_tool(rmcp::model::CallToolRequestParams::new("scry_cell").with_arguments(args))
            .await
            .expect("scry_cell"),
    );
    assert!(result_text(&r).contains(told), "{r}");
    let notices = r["structuredContent"]["notices"].to_string();
    assert!(notices.contains(told), "{notices}");
}

/// A board exists once something is published to it: a call that draws
/// nothing, or fails, leaves none, and leaves an existing one as it was.
#[tokio::test]
async fn a_board_exists_only_once_something_is_published() {
    let _wd = Watchdog::new(WATCHDOG);
    let state = AppState::new(None);
    let mut events = state.event_tx.subscribe();
    let server = ScryServer::new(
        state.clone(),
        Arc::new(executor(worker_config())),
        ServerOptions::default(),
    );
    let client = client_for(server).await;

    let nothing = [
        ("quiet", "x = 1", false),
        ("raises", RAISING_CODE, true),
        ("bad-xml", MALFORMED_SVG_CODE, true),
        ("draws-then-raises", "svg('<svg/>')\n1/0", true),
    ];
    for (board, code, fails) in nothing {
        let r = call(&client, board, code).await;
        assert_eq!(is_error(&r), fails, "{board}: {r}");
        assert_eq!(board_size(&state, board).await, None, "{board}");
    }
    let list = board_list(&client).await;
    assert!(list.contains("No boards yet"), "{list}");
    assert!(events.try_recv().is_err(), "no board, no event");
    let closed = result_text(&to_json(
        &client.call_tool(close_call("quiet")).await.expect("close"),
    ));
    assert!(closed.contains("Closed notebook 'quiet'"), "{closed}");
    assert!(!closed.contains("Its board stays"), "{closed}");

    // The first publish creates the board, whichever call it is.
    let r = call(&client, "raises", SMALL_SVG_CODE).await;
    assert!(result_text(&r).contains("Version: 1"), "{r}");
    let event = events.try_recv().expect("an event for the new board");
    assert!(
        matches!(event.event_type, scry_mcp::board::BoardEventType::Created),
        "{event:?}"
    );

    let before = board_list(&client).await;
    for (_, code, _) in nothing {
        call(&client, "raises", code).await;
    }
    assert_eq!(board_list(&client).await, before);
    assert!(events.try_recv().is_err(), "nothing changed, no event");
    client.cancel().await.expect("cancel");
}

// --- the whiteboard suite: write, view, list, delete ---------------------------

async fn tool(client: &Client, name: &'static str, args: Value) -> Value {
    let call = client.call_tool(tool_call(name, args));
    to_json(
        &tokio::time::timeout(Duration::from_secs(60), call)
            .await
            .unwrap_or_else(|_| panic!("{name} took over 60s"))
            .expect("tools/call returns a result"),
    )
}

fn images(result: &Value) -> usize {
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "image")
        .count()
}

/// Draws a square `side` pixels wide.
fn square(side: u32) -> String {
    format!(
        r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}"><rect width="{side}" height="{side}"/></svg>')"#
    )
}

#[tokio::test]
async fn write_results_do_not_repeat_the_svg() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let r = tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": square(10), "alt": "a square"}),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        !text.contains("<svg") && !text.contains("snippet"),
        "{text}"
    );
    assert!(text.ends_with("--- Alt ---\na square"), "{text}");
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn view_shows_a_board_its_versions_and_source() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let first = format!("# first drawing\n{}", square(10));
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": first, "alt": "small"}),
    )
    .await;
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": square(20), "alt": "big"}),
    )
    .await;

    let r = tool(&client, "whiteboard_view", json!({"name": "a"})).await;
    assert!(!is_error(&r), "{r}");
    assert_eq!(images(&r), 1, "{r}");
    let text = result_text(&r);
    for want in [
        "Board: a",
        "Version: 2",
        "Size: 20x20",
        "Alt: big",
        "Updated: ",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert!(!text.contains("svg("), "source only when asked: {text}");

    let r = tool(
        &client,
        "whiteboard_view",
        json!({"name": "a", "version": 1, "source": true}),
    )
    .await;
    let text = result_text(&r);
    assert!(
        text.contains("Version: 1") && text.contains("Size: 10x10"),
        "{text}"
    );
    assert!(text.contains("Alt: small"), "{text}");
    assert!(
        text.contains("--- source (cell a#1) ---\n# first drawing"),
        "{text}"
    );
    assert_eq!(images(&r), 1);
    // Looking changes nothing.
    let r = tool(&client, "whiteboard_view", json!({"name": "a"})).await;
    assert!(result_text(&r).contains("Version: 2"), "{r}");
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn view_errors_name_what_exists_and_start_no_worker() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let r = tool(&client, "whiteboard_view", json!({"name": "nope"})).await;
    assert!(is_error(&r), "{r}");
    assert!(result_text(&r).contains("No boards yet"), "{r}");
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "alpha", "code": square(10)}),
    )
    .await;
    let r = tool(
        &client,
        "whiteboard_view",
        json!({"name": "nope", "source": true}),
    )
    .await;
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("no board named 'nope'") && text.contains("alpha"),
        "{text}"
    );
    let r = tool(
        &client,
        "whiteboard_view",
        json!({"name": "alpha", "version": 7}),
    )
    .await;
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("no version 7") && text.contains("1"),
        "{text}"
    );
    let r = tool(&client, "notebook_close", json!({"notebook": "nope"})).await;
    assert!(result_text(&r).contains("nothing to close"), "{r}");
    client.cancel().await.expect("cancel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn view_does_not_wait_behind_a_running_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let (parked, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut options = fast_options(30);
    options.hook = Some(park_hook(
        HookPoint::BeforePublish,
        "SLOW",
        parked.clone(),
        release.clone(),
    ));
    let client = Arc::new(client_for(scry_server_with(worker_config(), options)).await);
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": square(10)}),
    )
    .await;
    let slow = {
        let client = client.clone();
        tokio::spawn(async move {
            tool(
                &client,
                "whiteboard_write",
                json!({"name": "a", "code": format!("# SLOW\n{}", square(20))}),
            )
            .await
        })
    };
    parked.notified().await;
    let r = tokio::time::timeout(
        Duration::from_secs(10),
        tool(
            &client,
            "whiteboard_view",
            json!({"name": "a", "source": true}),
        ),
    )
    .await
    .expect("view waited behind the running cell");
    assert!(result_text(&r).contains("Version: 1"), "{r}");
    let r = tokio::time::timeout(
        Duration::from_secs(10),
        tool(&client, "whiteboard_list", json!({})),
    )
    .await
    .expect("list waited");
    assert!(result_text(&r).contains("a | v1 |"), "{r}");
    release.notify_one();
    assert!(!is_error(&slow.await.unwrap()));
}

#[tokio::test]
async fn list_is_compact_newest_first() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "old", "code": square(10), "alt": "two\nlines"}),
    )
    .await;
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "new", "code": square(20)}),
    )
    .await;
    let r = tool(&client, "whiteboard_list", json!({})).await;
    assert_eq!(images(&r), 0, "{r}");
    let text = result_text(&r);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with("new | v1 | 20x20 | "), "{text}");
    assert!(
        lines[1].starts_with("old | v1 | 10x10 | ") && lines[1].contains("two lines"),
        "{text}"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn delete_without_an_archive_drops_the_image_and_versions_continue() {
    let _wd = Watchdog::new(WATCHDOG);
    let state = AppState::new(None);
    let mut events = state.event_tx.subscribe();
    let server = ScryServer::new(
        state.clone(),
        Arc::new(executor(worker_config())),
        ServerOptions::default(),
    );
    let client = client_for(server).await;
    let r = tool(&client, "whiteboard_delete", json!({"name": "a"})).await;
    assert!(
        is_error(&r) && result_text(&r).contains("no board named 'a'"),
        "{r}"
    );
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": format!("x = 41\n{}", square(10))}),
    )
    .await;
    events.try_recv().expect("created");

    let r = tool(&client, "whiteboard_delete", json!({"name": "a"})).await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("no archive") && text.contains("gone"),
        "{text}"
    );
    let event = events.try_recv().expect("an event for the deletion");
    assert_eq!(format!("{:?}", event.event_type), "Deleted");
    let list = result_text(&tool(&client, "whiteboard_list", json!({})).await);
    assert!(list.contains("No boards yet"), "{list}");
    for args in [json!({"name": "a"}), json!({"name": "a", "version": 1})] {
        let r = tool(&client, "whiteboard_view", args).await;
        assert!(is_error(&r), "{r}");
        let text = result_text(&r);
        assert!(
            text.contains("was deleted") && text.contains("whiteboard_write"),
            "{text}"
        );
    }
    let r = tool(&client, "whiteboard_delete", json!({"name": "a"})).await;
    assert!(
        is_error(&r) && result_text(&r).contains("already deleted"),
        "{r}"
    );

    // The worker and its Python state are untouched.
    let r = tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": format!("print(x + 1)\n{}", square(10))}),
    )
    .await;
    let text = result_text(&r);
    assert!(text.contains("42") && text.contains("Version: 2"), "{text}");
    assert_eq!(
        format!("{:?}", events.try_recv().unwrap().event_type),
        "Created"
    );
    client.cancel().await.expect("cancel");
}

/// A delete waits its turn behind a running cell, and once it has started
/// it finishes even if the call is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_takes_the_lease_and_survives_a_dropped_call() {
    let _wd = Watchdog::new(WATCHDOG);
    let (parked, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut options = fast_options(30);
    options.hook = Some(park_hook(
        HookPoint::Deleting,
        "",
        parked.clone(),
        release.clone(),
    ));
    let state = AppState::new(None);
    let server = ScryServer::new(state.clone(), Arc::new(executor(worker_config())), options);
    let in_flight = server.in_flight();
    let client = Arc::new(client_for(server).await);
    // The hook's empty tag matches only Deleting, the point it was given.
    tool(
        &client,
        "whiteboard_write",
        json!({"name": "a", "code": square(10)}),
    )
    .await;
    {
        let call = client.call_tool(tool_call("whiteboard_delete", json!({"name": "a"})));
        tokio::pin!(call);
        tokio::select! {
            r = &mut call => panic!("the delete finished while parked: {r:?}"),
            _ = parked.notified() => {}
        }
        // Dropped: rmcp sends notifications/cancelled.
    }
    // The notebook stays leased while the delete is under way.
    let next = {
        let client = client.clone();
        tokio::spawn(async move {
            tool(
                &client,
                "whiteboard_write",
                json!({"name": "a", "code": square(20)}),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        !next.is_finished(),
        "a write got in while the delete held the notebook"
    );
    release.notify_one();
    let r = next.await.unwrap();
    assert!(result_text(&r).contains("Version: 2"), "{r}");
    in_flight.close();
    tokio::time::timeout(Duration::from_secs(10), in_flight.wait())
        .await
        .expect("nothing left in flight");
    assert_eq!(state.boards.read().await["a"].version, 2);
    assert!(
        state.boards.read().await["a"].history.is_empty(),
        "the delete happened"
    );
}

// --- the prose budget ------------------------------------------------------------

/// Tool schemas cost context in every conversation.
#[tokio::test]
async fn tools_list_fits_the_prose_budget() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = discover_client().await;
    let tools = client.list_all_tools().await.expect("tools/list");
    let size = serde_json::to_vec(&json!({ "tools": tools }))
        .unwrap()
        .len();
    for t in &tools {
        eprintln!("{}: {} bytes", t.name, serde_json::to_vec(t).unwrap().len());
    }
    eprintln!("tools/list: {size} bytes");
    assert!(size < TOOLS_LIST_BUDGET, "tools/list is {size} bytes");
    client.cancel().await.expect("cancel");
}

const TOOLS_LIST_BUDGET: usize = 6 * 1024;

// --- skills and resources ----------------------------------------------------

const SVG_SKILL: &str = "skill://scry/svg/SKILL.md";

fn resource_text(r: &rmcp::model::ReadResourceResult) -> (String, String) {
    let v = to_json(r);
    let c = &v["contents"][0];
    (
        c["text"].as_str().expect("text contents").to_string(),
        c["mimeType"].as_str().expect("a MIME type").to_string(),
    )
}

/// `python` is `scry_cell`'s old name. It isn't listed, so models don't mix it
/// up with a host interpreter, but clients that know it can still call it.
#[tokio::test]
async fn python_still_runs_a_cell_but_is_not_listed() {
    let _wd = Watchdog::new(WATCHDOG);
    for client in [
        initialize_client(ProtocolVersion::V_2025_11_25).await,
        discover_client().await,
    ] {
        assert!(!tool_names(&client).await.contains(&"python".to_string()));
        let mut old = scry_cell_call(json!({"notebook": "alias", "code": "x = 41"}));
        old.name = "python".into();
        let r = client.call_tool(old).await.expect("the old name works");
        assert_ne!(r.is_error, Some(true), "{r:?}");
        // Same notebook under either name.
        let r = client
            .call_tool(scry_cell_call(
                json!({"notebook": "alias", "code": "x + 1"}),
            ))
            .await
            .expect("scry_cell");
        let v = to_json(&r);
        assert_eq!(
            v["structuredContent"]["cell"]["id"],
            json!("alias#2"),
            "{v}"
        );
        assert!(
            v["content"][0]["text"].as_str().unwrap().contains("42"),
            "{v}"
        );
        client.cancel().await.expect("cancel");
    }
}

/// Every loadout that can run here is a skill, on both protocol versions,
/// and each file it lists can be read and matches its digest.
#[tokio::test]
async fn loadouts_are_served_as_skills() {
    let _wd = Watchdog::new(WATCHDOG);
    for client in [
        initialize_client(ProtocolVersion::V_2025_11_25).await,
        discover_client().await,
    ] {
        let skills = client.list_all_skills().await.expect("skills/list");
        let names: Vec<&str> = skills.iter().map(|s| s.name()).collect();
        // `open` can't be used under the sandbox.
        assert_eq!(names, ["plot", "science", "svg"]);
        rmcp::model::validate_skills(&skills).expect("valid skills");
        for skill in &skills {
            let rmcp::model::SkillResources::Files(files) = &skill.resources else {
                panic!("{} should list its files", skill.uri);
            };
            assert!(files.len() > 1, "{} has examples", skill.uri);
            for file in files {
                let read = client
                    .read_resource(rmcp::model::ReadResourceRequestParams::new(&file.uri))
                    .await
                    .unwrap_or_else(|e| panic!("{}: {e}", file.uri));
                let (text, mime) = resource_text(&read);
                file.verify(text.as_bytes()).expect("size and digest");
                let markdown = file.uri.ends_with(".md");
                assert_eq!(
                    mime,
                    if markdown {
                        "text/markdown"
                    } else {
                        "text/x-python"
                    }
                );
            }
        }
        let got = client
            .get_skill(rmcp::model::GetSkillRequestParams::new(SVG_SKILL))
            .await
            .expect("skills/get");
        assert_eq!(got.skill.uri, SVG_SKILL);
        client.cancel().await.expect("cancel");
    }
}

/// Clients without the extension find the same guides as resources.
#[tokio::test]
async fn skill_guides_are_listed_as_resources() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = initialize_client(ProtocolVersion::V_2025_11_25).await;
    let info = client.peer_info().expect("server info");
    assert!(info.capabilities.resources.is_some());
    assert!(info.capabilities.supports_skills());
    let resources = client.list_all_resources().await.expect("resources/list");
    let svg = resources
        .iter()
        .find(|r| r.uri == SVG_SKILL)
        .unwrap_or_else(|| panic!("{resources:?}"));
    assert_eq!(svg.mime_type.as_deref(), Some("text/markdown"));
    assert!(svg.description.as_ref().is_some_and(|d| !d.is_empty()));
    let instructions = info.instructions.clone().unwrap();
    assert!(instructions.contains(SVG_SKILL), "{instructions}");
    for uri in [
        "skill://scry/open/SKILL.md",
        "skill://scry/svg/../../../etc/passwd",
        "file:///etc/passwd",
    ] {
        let err = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(uri))
            .await
            .expect_err(uri);
        assert!(err.to_string().contains("not found"), "{uri}: {err}");
    }
    client.cancel().await.expect("cancel");
}
