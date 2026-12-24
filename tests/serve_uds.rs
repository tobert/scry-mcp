//! `scry-mcp serve`: MCP over Streamable HTTP on a Unix socket, driven the
//! way kaijutsu drives it — rmcp's `transport-streamable-http-client-unix-socket`
//! client at `http://localhost/mcp` — with both the current rmcp (3.17) and
//! the 3.11.0 client in kaijutsu's deployed builds, and both lifecycles.

mod common;

use common::*;
use rmcp::model::{ProtocolVersion, Tool};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientLifecycleMode, ClientServiceExt, ServiceExt};
use serde_json::{Value, json};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

const MCP_URL: &str = "http://localhost/mcp";

fn transport_316(
    socket: &Path,
) -> StreamableHttpClientTransport<rmcp::transport::UnixSocketHttpClient> {
    StreamableHttpClientTransport::from_unix_socket(socket.to_str().unwrap(), MCP_URL)
}

type Client316 = rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig>;

async fn client_316_initialize(socket: &Path) -> Client316 {
    tokio::time::timeout(
        SERVE_DEADLINE,
        client_config(ProtocolVersion::V_2025_11_25).serve(transport_316(socket)),
    )
    .await
    .expect("initialize timed out")
    .expect("initialize over the unix socket")
}

async fn client_316_discover(socket: &Path) -> Client316 {
    tokio::time::timeout(
        SERVE_DEADLINE,
        client_config(ProtocolVersion::LATEST).serve_with_lifecycle(
            transport_316(socket),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        ),
    )
    .await
    .expect("discover timed out")
    .expect("server/discover over the unix socket")
}

fn assert_whiteboard_result(result: &Value, board: &str) {
    assert!(!is_error(result), "{result}");
    assert!(
        result["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "image" && c["mimeType"] == "image/png"),
        "{result}"
    );
    assert!(
        result_text(result).contains(&format!("Board: {board}")),
        "{result}"
    );
}

async fn round_trip_316(client: Client316, board: &str) {
    let run = async {
        let tools: Vec<Tool> = client.list_all_tools().await.expect("tools/list");
        let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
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
        let result = to_json(
            &client
                .call_tool(whiteboard_call(board, VALID_SVG_CODE))
                .await
                .expect("tools/call"),
        );
        assert_whiteboard_result(&result, board);
    };
    tokio::time::timeout(SERVE_DEADLINE, run)
        .await
        .expect("round trip timed out");
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn rmcp_316_initialize_2025_11_25_round_trip() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    let client = client_316_initialize(&socket).await;
    let info = client.peer_info().expect("server info");
    assert_eq!(info.protocol_version, ProtocolVersion::V_2025_11_25);
    assert_eq!(info.server_info.as_ref().unwrap().name, "scry-mcp");
    round_trip_316(client, "init316").await;
}

#[tokio::test]
async fn rmcp_316_discover_2026_07_28_round_trip() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    let client = client_316_discover(&socket).await;
    let info = client.peer_info().expect("server info");
    assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
    round_trip_316(client, "disc316").await;
}

// --- rmcp 3.11.0 (kaijutsu's deployed client) ---------------------------------

mod rmcp311 {
    use super::*;
    use rmcp_311::model as m;
    use rmcp_311::{ClientServiceExt as _, ServiceExt as _};

    pub type Client = rmcp_311::service::RunningService<rmcp_311::RoleClient, m::ClientConfig>;

    fn config(version: m::ProtocolVersion) -> m::ClientConfig {
        m::ClientConfig::new(
            m::ClientCapabilities::default(),
            m::Implementation::new("scry-mcp-tests-rmcp311", "0"),
        )
        .with_protocol_version(version)
    }

    fn transport(
        socket: &Path,
    ) -> rmcp_311::transport::StreamableHttpClientTransport<rmcp_311::transport::UnixSocketHttpClient>
    {
        rmcp_311::transport::StreamableHttpClientTransport::from_unix_socket(
            socket.to_str().unwrap(),
            MCP_URL,
        )
    }

    pub async fn initialize(socket: &Path) -> Client {
        tokio::time::timeout(
            SERVE_DEADLINE,
            config(m::ProtocolVersion::V_2025_11_25).serve(transport(socket)),
        )
        .await
        .expect("3.11 initialize timed out")
        .expect("3.11 initialize over the unix socket")
    }

    pub async fn discover(socket: &Path) -> Client {
        tokio::time::timeout(
            SERVE_DEADLINE,
            config(m::ProtocolVersion::LATEST).serve_with_lifecycle(
                transport(socket),
                rmcp_311::ClientLifecycleMode::Discover {
                    preferred_versions: vec![m::ProtocolVersion::V_2026_07_28],
                },
            ),
        )
        .await
        .expect("3.11 discover timed out")
        .expect("3.11 server/discover over the unix socket")
    }

    pub async fn round_trip(client: Client, board: &str) {
        let run = async {
            let names: Vec<String> = client
                .list_all_tools()
                .await
                .expect("tools/list")
                .into_iter()
                .map(|t| t.name.to_string())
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
            let Value::Object(args) = json!({ "name": board, "code": VALID_SVG_CODE }) else {
                unreachable!()
            };
            let result = client
                .call_tool(m::CallToolRequestParams::new("whiteboard_write").with_arguments(args))
                .await
                .expect("tools/call");
            let result = serde_json::to_value(&result).unwrap();
            assert_whiteboard_result(&result, board);
        };
        tokio::time::timeout(SERVE_DEADLINE, run)
            .await
            .expect("3.11 round trip timed out");
        client.cancel().await.expect("cancel");
    }

    pub fn version(client: &Client) -> String {
        client
            .peer_info()
            .expect("server info")
            .protocol_version
            .to_string()
    }
}

#[tokio::test]
async fn rmcp_311_initialize_2025_11_25_round_trip() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    let client = rmcp311::initialize(&socket).await;
    assert_eq!(rmcp311::version(&client), "2025-11-25");
    rmcp311::round_trip(client, "init311").await;
}

#[tokio::test]
async fn rmcp_311_discover_2026_07_28_round_trip() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    let client = rmcp311::discover(&socket).await;
    assert_eq!(rmcp311::version(&client), "2026-07-28");
    rmcp311::round_trip(client, "disc311").await;
}

// --- one namespace per process ---------------------------------------------------

/// Amy: "a scry process has one namespace." Two separate clients (separate
/// connections, different rmcp versions and lifecycles) see the same Python
/// state and the same boards.
#[tokio::test]
async fn clients_of_one_socket_share_one_namespace() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;

    let a = client_316_discover(&socket).await;
    let b = client_316_initialize(&socket).await;
    let run = async {
        let set = to_json(
            &a.call_tool(whiteboard_call("shared", "x = 41"))
                .await
                .expect("A sets x"),
        );
        assert!(!is_error(&set), "{set}");
        let read = to_json(
            &b.call_tool(whiteboard_call("shared", "print(x + 1)"))
                .await
                .expect("B reads x"),
        );
        assert!(!is_error(&read), "B must see A's x: {read}");
        assert!(result_text(&read).contains("42"), "{read}");

        // And a third client, on kaijutsu's deployed rmcp, sees it too.
        let c = rmcp311::initialize(&socket).await;
        let Value::Object(args) = json!({ "name": "shared", "code": "print(x * 2)" }) else {
            unreachable!()
        };
        let r = c
            .call_tool(
                rmcp_311::model::CallToolRequestParams::new("whiteboard_write")
                    .with_arguments(args),
            )
            .await
            .expect("C reads x");
        let r = serde_json::to_value(&r).unwrap();
        assert!(result_text(&r).contains("82"), "{r}");
        c.cancel().await.expect("cancel");

        // Boards are shared as well as Python state.
        let svg = r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="4" height="3"/>')"#;
        let drawn = to_json(
            &a.call_tool(whiteboard_call("shared", svg))
                .await
                .expect("A draws"),
        );
        assert!(!is_error(&drawn), "{drawn}");
        let list = to_json(
            &b.call_tool(rmcp::model::CallToolRequestParams::new("whiteboard_list"))
                .await
                .expect("whiteboard_list"),
        );
        assert!(result_text(&list).contains("shared | v"), "{list}");
    };
    tokio::time::timeout(SERVE_DEADLINE, run)
        .await
        .expect("shared namespace test timed out");
    a.cancel().await.expect("cancel");
    b.cancel().await.expect("cancel");
}

#[tokio::test]
async fn instructions_say_the_instance_is_shared_and_name_the_socket() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &["--no-sandbox"]).await;
    let client = client_316_discover(&socket).await;
    let instructions = client
        .peer_info()
        .unwrap()
        .instructions
        .clone()
        .expect("instructions");
    assert!(instructions.contains("Instance: SHARED"), "{instructions}");
    assert!(
        instructions.contains(socket.to_str().unwrap()),
        "names the socket: {instructions}"
    );
    assert!(
        instructions.contains("Python sandbox: OFF"),
        "{instructions}"
    );
    let tools = client.list_all_tools().await.expect("tools/list");
    let wb = tools.iter().find(|t| t.name == "whiteboard_write").unwrap();
    let desc = wb.description.as_deref().unwrap();
    assert!(desc.contains("SHARED instance:"), "{desc}");
    client.cancel().await.expect("cancel");
}

// --- raw HTTP: what non-MCP clients and browsers get -------------------------------

fn initialize_body() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "raw", "version": "0" }
        }
    }))
    .unwrap()
}

const POST_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/json"),
    ("Accept", "application/json, text/event-stream"),
];

#[tokio::test]
async fn raw_http_checks_method_origin_and_host() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    let body = initialize_body();
    let with = |extra: &[(&'static str, &'static str)]| {
        let mut h = POST_HEADERS.to_vec();
        h.extend_from_slice(extra);
        h
    };

    // Control: a plain POST with Host: localhost succeeds, so the refusals
    // below are about the header under test and nothing else.
    let ok = http_unix(
        &socket,
        "POST",
        "/mcp",
        &with(&[("Host", "localhost")]),
        &body,
    )
    .await;
    assert_eq!(ok.status, 200, "{}", ok.text());
    assert!(ok.text().contains("\"serverInfo\""), "{}", ok.text());
    assert!(
        ok.header("Mcp-Session-Id").is_none(),
        "stateless: no session id ({:?})",
        ok.headers
    );

    // Any port on a loopback name is fine (e.g. after an ssh -L or socat hop).
    let port = http_unix(
        &socket,
        "POST",
        "/mcp",
        &with(&[("Host", "localhost:8080")]),
        &body,
    )
    .await;
    assert_eq!(port.status, 200, "{}", port.text());

    let get = http_unix(&socket, "GET", "/mcp", &[("Host", "localhost")], b"").await;
    assert_eq!(get.status, 405, "GET /mcp: {}", get.text());

    let origin = http_unix(
        &socket,
        "POST",
        "/mcp",
        &with(&[("Host", "localhost"), ("Origin", "http://localhost")]),
        &body,
    )
    .await;
    assert_eq!(
        origin.status,
        403,
        "any Origin is refused: {}",
        origin.text()
    );

    let evil = http_unix(
        &socket,
        "POST",
        "/mcp",
        &with(&[("Host", "evil.example")]),
        &body,
    )
    .await;
    assert_eq!(evil.status, 403, "foreign Host is refused: {}", evil.text());

    let elsewhere = http_unix(&socket, "POST", "/", &with(&[("Host", "localhost")]), &body).await;
    assert_eq!(elsewhere.status, 404, "MCP lives only at /mcp");
}

/// A refused request still gets its 403 when the client is still sending
/// the body as the server answers: the server reads and discards the rest
/// before closing. A body larger than the socket buffers makes that
/// certain; `raw_http_checks_method_origin_and_host` used to hit it at
/// random under load, when its small body (a write of its own) arrived
/// after the server had answered and closed.
#[tokio::test]
async fn a_refused_post_is_answered_while_its_body_is_still_coming() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    // 8 MiB, sent with the head in one write.
    let big = 8 << 20;
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {big}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    request.resize(request.len() + big, b' ');
    let mut s = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let io = async {
        s.write_all(&request).await?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await?;
        Ok::<_, std::io::Error>(raw)
    };
    let raw = tokio::time::timeout(SERVE_DEADLINE, io)
        .await
        .expect("timed out")
        .expect("the client could send its whole request and read the answer");
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 403 "), "{text}");
}

// --- socket lifecycle and safety -------------------------------------------------

/// Leave a stale socket file at `path`: bound, never listened on, closed.
/// (Not a bound-and-dropped listener: a process another test forks in the
/// meantime holds a copy of every descriptor until it execs, so a dropped
/// listener can still accept, and serve rightly refuses to replace it.)
fn stale_socket(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    assert!(bytes.len() < addr.sun_path.len(), "{}", path.display());
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        let bound = libc::bind(fd, (&raw const addr).cast(), len);
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        assert_eq!(bound, 0, "bind {}: {err}", path.display());
    }
}

fn serve_cmd(socket: &Path) -> Command {
    let mut cmd = scry_command();
    cmd.arg("serve").arg("--socket").arg(socket);
    isolate_state_home(&mut cmd, socket);
    cmd
}

#[tokio::test]
async fn socket_is_0600_in_a_created_0700_directory() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let sub = dir.path().join("scry");
    let socket = sub.join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &[]).await;
    let dir_meta = std::fs::metadata(&sub).unwrap();
    assert_eq!(
        dir_meta.permissions().mode() & 0o7777,
        0o700,
        "created dir mode"
    );
    let meta = std::fs::symlink_metadata(&socket).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o7777, 0o600, "socket mode");
}

#[tokio::test]
async fn default_socket_is_under_xdg_runtime_dir() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let mut cmd = scry_command();
    cmd.arg("serve").env("XDG_RUNTIME_DIR", dir.path());
    let socket = dir.path().join("scry").join("mcp.sock");
    let _serve = ServeProcess::start_cmd(cmd, &socket).await;
    assert!(socket.exists());
}

#[tokio::test]
async fn no_socket_and_no_xdg_runtime_dir_is_an_error() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut cmd = scry_command();
    cmd.arg("serve").env_remove("XDG_RUNTIME_DIR");
    let (status, stderr) = serve_expecting_failure(cmd).await;
    assert!(!status.success());
    assert!(stderr.contains("XDG_RUNTIME_DIR is not set"), "{stderr}");
    assert!(stderr.contains("--socket"), "{stderr}");
}

#[tokio::test]
async fn second_server_on_a_live_socket_refuses_to_start() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _first = ServeProcess::start(&socket, &[]).await;
    let ino = std::fs::symlink_metadata(&socket).unwrap().ino();

    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success());
    assert!(stderr.contains("already serving"), "{stderr}");
    assert!(
        stderr.contains(socket.to_str().unwrap()),
        "names the path: {stderr}"
    );

    // The first server's socket is untouched and still answers.
    assert_eq!(std::fs::symlink_metadata(&socket).unwrap().ino(), ino);
    let client = client_316_discover(&socket).await;
    client.cancel().await.expect("cancel");
}

/// The lock beside the socket is what makes check-unlink-bind safe: while
/// someone holds it, serve refuses even a stale socket.
#[tokio::test]
async fn held_lock_blocks_a_second_server() {
    let _wd = Watchdog::new(WATCHDOG);
    use std::os::fd::AsRawFd;
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    stale_socket(&socket);
    let lock = std::fs::File::create(dir.path().join("mcp.sock.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success());
    assert!(stderr.contains("mcp.sock.lock is held"), "{stderr}");
    assert!(
        std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket(),
        "the stale socket was left alone while the lock was held"
    );
}

/// Two servers racing for one stale socket: exactly one wins, and the
/// winner's socket is the one at the path. (Timing-dependent; the
/// deterministic check of the lock is `held_lock_blocks_a_second_server`.)
#[tokio::test]
async fn racing_servers_on_a_stale_socket_cannot_both_bind() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    stale_socket(&socket);

    let spawn = || {
        let mut cmd = serve_cmd(&socket);
        cmd.env("RUST_LOG", "scry_mcp=info")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        cmd.spawn().expect("spawn serve")
    };
    let mut a = spawn();
    let mut b = spawn();
    // The loser exits with an error; the winner keeps running.
    let loser = tokio::time::timeout(SERVE_DEADLINE, async {
        tokio::select! {
            s = a.wait() => ("a", s.unwrap()),
            s = b.wait() => ("b", s.unwrap()),
        }
    })
    .await
    .expect("one of two racing servers must give up");
    assert!(!loser.1.success(), "{loser:?}");
    let winner = if loser.0 == "a" { &mut b } else { &mut a };
    assert!(
        winner.try_wait().unwrap().is_none(),
        "the winner keeps serving"
    );
    let client = client_316_discover(&socket).await;
    client.cancel().await.expect("cancel");
}

/// SIGTERM drains: a cell already running when the signal arrives finishes
/// and its client gets the result.
#[tokio::test]
async fn sigterm_lets_a_running_call_finish() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let mut serve = ServeProcess::start(&socket, &["--no-sandbox"]).await;
    let client = client_316_discover(&socket).await;
    let peer = client.peer().clone();
    let call = tokio::spawn(async move {
        peer.call_tool(whiteboard_call(
            "slow",
            "import time\ntime.sleep(1.5)\nprint('finished after sigterm')",
        ))
        .await
    });
    // Wait until the cell is running (its worker exists), then signal.
    let pid = serve.pid();
    assert!(
        eventually(Duration::from_secs(10), || children_of(pid).len() == 1).await,
        "worker never started"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let status = serve.signal_and_wait(libc::SIGTERM).await;
    assert!(status.success(), "{status}");
    let result = to_json(
        &tokio::time::timeout(SERVE_DEADLINE, call)
            .await
            .expect("call timed out")
            .expect("join")
            .expect("the in-flight call gets its answer"),
    );
    assert!(!is_error(&result), "{result}");
    assert!(
        result_text(&result).contains("finished after sigterm"),
        "{result}"
    );
}

#[tokio::test]
async fn stale_socket_is_replaced() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    stale_socket(&socket);
    assert!(
        std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket()
    );

    let serve = ServeProcess::start(&socket, &[]).await;
    serve.wait_for_log("removed stale MCP socket").await;
    let client = client_316_discover(&socket).await;
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn non_socket_at_the_path_is_refused_and_left_alone() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    std::fs::write(&socket, "precious").unwrap();

    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success());
    assert!(stderr.contains("is not a socket"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&socket).unwrap(), "precious");
}

#[tokio::test]
async fn group_writable_parent_directory_is_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
    let socket = dir.path().join("mcp.sock");

    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success());
    assert!(stderr.contains("writable by group or others"), "{stderr}");
    assert!(!socket.exists(), "nothing was bound");
}

/// A symlink anywhere on the path could be retargeted after the checks: it
/// is refused, whether it is an ancestor or the socket's own directory, and
/// nothing is created behind it.
#[tokio::test]
async fn symlinks_on_the_socket_path_are_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    for socket in [link.join("mcp.sock"), link.join("sub").join("mcp.sock")] {
        let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
        assert!(!status.success(), "{}", socket.display());
        assert!(stderr.contains("is a symlink"), "{stderr}");
        assert!(
            stderr.contains(&real.display().to_string()),
            "the error names the real path: {stderr}"
        );
        assert_eq!(
            std::fs::read_dir(&real).unwrap().count(),
            0,
            "nothing was created through the symlink"
        );
    }
}

/// A directory above the socket's that others can write to (and isn't
/// sticky) lets them rename the socket's directory away and put their own
/// in its place: refused, even though the socket's directory is ours.
#[tokio::test]
async fn a_mutable_ancestor_is_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let shared = dir.path().join("shared");
    let mine = shared.join("mine");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    let socket = mine.join("mcp.sock");

    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success());
    assert!(stderr.contains("not sticky"), "{stderr}");
    assert!(stderr.contains(&shared.display().to_string()), "{stderr}");
    assert!(!socket.exists(), "nothing was bound");

    // Sticky (like /tmp), with our own directory inside: fine.
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
    let _serve = ServeProcess::start(&socket, &[]).await;
}

/// `..` in the path is refused rather than walked.
#[tokio::test]
async fn dot_dot_in_the_socket_path_is_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    std::fs::create_dir(dir.path().join("a")).unwrap();
    let socket = dir.path().join("a").join("..").join("mcp.sock");
    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success());
    assert!(stderr.contains("contains '..'"), "{stderr}");
}

/// Startup under every file-descriptor limit from tiny upward: a run either
/// serves, or fails and leaves no socket behind. Somewhere in the sweep the
/// limit lands right after `bind` (the listener takes the last descriptor),
/// which is the window where a socket used to be left unguarded.
#[tokio::test]
async fn startup_failure_at_any_fd_limit_leaves_no_socket() {
    let _wd = Watchdog::new(Duration::from_secs(120));
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let log = dir.path().join("serve.log");
    let mut hit_after_bind = false;
    for limit in 4..=256u64 {
        let mut cmd = serve_cmd(&socket);
        cmd.env("RUST_LOG", "scry_mcp=info")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .kill_on_drop(true);
        // SAFETY: setrlimit is async-signal-safe; nothing else runs here.
        unsafe {
            cmd.pre_exec(move || {
                let lim = libc::rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn serve");
        let stderr = || std::fs::read_to_string(&log).unwrap_or_default();
        let end = tokio::time::Instant::now() + SERVE_DEADLINE;
        let served = loop {
            if let Some(_status) = child.try_wait().unwrap() {
                break false;
            }
            if stderr().contains("Scry MCP serving") {
                break true;
            }
            assert!(
                tokio::time::Instant::now() < end,
                "limit {limit}: neither served nor exited:\n{}",
                stderr()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        if served {
            unsafe { libc::kill(child.id().unwrap() as libc::pid_t, libc::SIGTERM) };
            tokio::time::timeout(SERVE_DEADLINE, child.wait())
                .await
                .expect("serve exits on SIGTERM")
                .unwrap();
            assert!(!socket.exists(), "limit {limit}: socket left after SIGTERM");
            break;
        }
        let text = stderr();
        hit_after_bind |= text.contains("just bound");
        assert!(
            std::fs::symlink_metadata(&socket).is_err(),
            "limit {limit}: startup failed and left the socket behind:\n{text}"
        );
    }
    assert!(
        hit_after_bind,
        "no limit in the sweep failed right after bind; the test no longer exercises \
         that window"
    );
}

/// A socket path too long for `sockaddr_un` could still be bound through
/// the short `/proc/self/fd/N/NAME` alias, and then advertised at a path no
/// client can connect to. It is refused before anything is created.
#[tokio::test]
async fn socket_path_too_long_for_clients_is_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let deep = dir.path().join("d".repeat(60));
    std::fs::create_dir(&deep).unwrap();
    let sock_dir = deep.join("e".repeat(60));
    let socket = sock_dir.join("s.sock");
    assert!(socket.as_os_str().len() > 107, "{}", socket.display());

    let (status, stderr) = serve_expecting_failure(serve_cmd(&socket)).await;
    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("too long"), "{stderr}");
    assert!(
        stderr.contains(socket.to_str().unwrap()),
        "names the path: {stderr}"
    );
    assert!(!sock_dir.exists(), "nothing was created");
}

/// SIGTERM: the socket is removed and the Python workers stop; exit status 0.
#[tokio::test]
async fn sigterm_removes_the_socket_and_stops_workers() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let mut serve = ServeProcess::start(&socket, &[]).await;
    let client = client_316_discover(&socket).await;
    let r = to_json(
        &client
            .call_tool(whiteboard_call("w", "x = 1"))
            .await
            .expect("tools/call"),
    );
    assert!(!is_error(&r), "{r}");
    client.cancel().await.expect("cancel");
    let workers = children_of(serve.pid());
    assert_eq!(workers.len(), 1, "one worker: {workers:?}");

    let status = serve.signal_and_wait(libc::SIGTERM).await;
    assert!(status.success(), "{status}\n{}", serve.stderr());
    assert!(
        std::fs::symlink_metadata(&socket).is_err(),
        "socket must be removed on SIGTERM"
    );
    for pid in workers {
        assert!(
            eventually(Duration::from_secs(5), || pid_not_running(pid)).await,
            "worker {pid} survived shutdown"
        );
    }
    assert!(
        serve.stderr().contains("received SIGTERM"),
        "{}",
        serve.stderr()
    );
}

/// A socket that was replaced while we ran is not ours to remove.
#[tokio::test]
async fn shutdown_leaves_a_replaced_socket_alone() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let mut serve = ServeProcess::start(&socket, &[]).await;
    std::fs::remove_file(&socket).unwrap();
    let _imposter = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    let status = serve.signal_and_wait(libc::SIGINT).await;
    assert!(status.success(), "{status}\n{}", serve.stderr());
    assert!(
        std::fs::symlink_metadata(&socket).is_ok(),
        "another socket now at the path must survive our shutdown"
    );
    assert!(
        serve.stderr().contains("no longer the socket"),
        "{}",
        serve.stderr()
    );
}

/// Long-lived connections don't hold up (or outlive) shutdown: an idle
/// keep-alive MCP connection and an open gallery SSE stream are closed, and
/// the process exits promptly.
#[tokio::test]
async fn sigterm_closes_keep_alive_and_sse_connections() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let gsock = dir.path().join("gallery.sock");
    let gspec = format!("unix:{}", gsock.display());
    let mut serve = ServeProcess::start(&socket, &["--gallery", &gspec]).await;
    let host = [("Host", "localhost")];

    let mut idle = tokio::net::UnixStream::connect(&socket).await.unwrap();
    assert_eq!(
        request_keep_open(&mut idle, "GET", "/mcp", &host).await,
        405
    );
    let mut sse = tokio::net::UnixStream::connect(&gsock).await.unwrap();
    assert_eq!(
        request_keep_open(&mut sse, "GET", "/gallery/events", &host).await,
        200
    );

    let started = std::time::Instant::now();
    let status = serve.signal_and_wait(libc::SIGTERM).await;
    assert!(status.success(), "{status}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "an idle connection held up shutdown for {:?}",
        started.elapsed()
    );
    assert!(closed_within(&mut idle, Duration::from_secs(1)).await);
    assert!(closed_within(&mut sse, Duration::from_secs(1)).await);
    assert!(!socket.exists() && !gsock.exists());
}

// --- Host/Origin are enforced before dispatch: canary tool calls ---------------

/// A stateless tools/call whose cell creates `marker` (needs --no-sandbox).
fn canary_call(id: u64, marker: &Marker) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "whiteboard_write",
            "arguments": { "name": "canary", "code": marker.touch_py() },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "canary", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    }))
    .unwrap()
}

/// 2026-07-28 HTTP requests name their method and tool in headers too.
const CALL_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/json"),
    ("Accept", "application/json, text/event-stream"),
    ("Mcp-Method", "tools/call"),
    ("Mcp-Name", "whiteboard_write"),
    ("MCP-Protocol-Version", "2026-07-28"),
];

/// Every refused request carries a tools/call that would create a file. The
/// refusal must come before dispatch: no file, ever. A control request with
/// the same body (and the allowed variants) proves the canary works.
#[tokio::test]
async fn refused_requests_never_reach_a_tool() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let _serve = ServeProcess::start(&socket, &["--no-sandbox"]).await;

    let send = async |target: &str, headers: &[(&str, &str)], marker: &Marker, id: u64| {
        let mut h: Vec<(&str, &str)> = CALL_HEADERS.to_vec();
        h.extend_from_slice(headers);
        http_unix(&socket, "POST", target, &h, &canary_call(id, marker)).await
    };

    // Allowed: each runs its cell.
    let allowed: &[(&str, &[(&str, &str)])] = &[
        ("/mcp", &[("Host", "localhost")]),
        ("/mcp", &[("Host", "LocalHost:8080")]),
        ("/mcp", &[("Host", "127.0.0.1")]),
        ("/mcp", &[("Host", "[::1]:9")]),
        ("http://localhost/mcp", &[("Host", "localhost")]),
    ];
    for (i, (target, headers)) in allowed.iter().enumerate() {
        let marker = Marker::new(&format!("canary-ok-{i}"));
        let r = send(target, headers, &marker, i as u64).await;
        assert_eq!(r.status, 200, "{target} {headers:?}: {}", r.text());
        assert!(!r.text().contains("isError\":true"), "{}", r.text());
        assert!(marker.exists(), "control {i} ({headers:?}) ran its cell");
    }

    // Refused: 403 (or another non-2xx), and the cell never runs.
    let refused: &[(&str, &[(&str, &str)])] = &[
        (
            "/mcp",
            &[("Host", "localhost"), ("Origin", "http://localhost")],
        ),
        ("/mcp", &[("Host", "localhost"), ("Origin", "null")]),
        ("/mcp", &[("Host", "localhost"), ("Origin", "")]),
        (
            "/mcp",
            &[("Host", "localhost"), ("Origin", "a"), ("Origin", "b")],
        ),
        ("/mcp", &[]),
        ("/mcp", &[("Host", "localhost"), ("Host", "localhost")]),
        ("/mcp", &[("Host", "evil.example")]),
        ("/mcp", &[("Host", "localhost.")]),
        ("/mcp", &[("Host", "localhost.evil.example")]),
        ("/mcp", &[("Host", "::1")]),
        ("/mcp", &[("Host", "[::1")]),
        ("/mcp", &[("Host", "[::2]")]),
        ("/mcp", &[("Host", "127.0.0.2")]),
        ("/mcp", &[("Host", "localhost:abc")]),
        ("http://evil.example/mcp", &[("Host", "localhost")]),
        ("http://localhost/mcp", &[("Host", "evil.example")]),
        ("http://localhost:1/mcp", &[("Host", "localhost:2")]),
    ];
    let mut markers = Vec::new();
    for (i, (target, headers)) in refused.iter().enumerate() {
        let marker = Marker::new(&format!("canary-no-{i}"));
        let r = send(target, headers, &marker, 100 + i as u64).await;
        assert_eq!(r.status, 403, "{target} {headers:?}: {}", r.text());
        markers.push((marker, *target, *headers));
    }
    // Not JSON: never dispatched either (whatever status rmcp picks).
    for (i, ctype) in ["text/plain", "application/x-www-form-urlencoded"]
        .iter()
        .enumerate()
    {
        let marker = Marker::new(&format!("canary-ctype-{i}"));
        let h = [
            ("Host", "localhost"),
            ("Content-Type", *ctype),
            ("Accept", "application/json, text/event-stream"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "whiteboard_write"),
            ("MCP-Protocol-Version", "2026-07-28"),
        ];
        let r = http_unix(&socket, "POST", "/mcp", &h, &canary_call(200, &marker)).await;
        assert!(
            !(200..300).contains(&r.status),
            "{ctype}: {} {}",
            r.status,
            r.text()
        );
        markers.push((marker, "/mcp", &[]));
    }

    // Calls to one board run in arrival order: once this one has run, any
    // refused call that had been dispatched would have run too.
    let last = Marker::new("canary-last");
    let r = send("/mcp", &[("Host", "localhost")], &last, 999).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(last.exists());
    for (marker, target, headers) in &markers {
        assert!(
            !marker.exists(),
            "{target} {headers:?} was refused but its cell ran"
        );
    }
}

// --- the scry_cell tool and loadouts, end to end --------------------------------------

/// A loadout directory holding one loadout, `name`, that preloads `preload`.
fn write_loadout(root: &Path, name: &str, preload: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: The {name} test loadout.\n---\n# {name}\n"),
    )
    .unwrap();
    std::fs::write(dir.join("loadout.toml"), format!("preload = [{preload}]\n")).unwrap();
}

/// `scry_cell` over the unix socket, on a user loadout from
/// `$XDG_CONFIG_HOME/scry/loadouts` overridden by `--loadouts`, with
/// `--default-loadout`; and the same notebook from kaijutsu's rmcp.
#[tokio::test]
async fn scry_cell_round_trip_over_the_socket_with_user_loadouts() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let config = dir.path().join("config");
    write_loadout(&config.join("scry/loadouts"), "tiny", "\"json\"");
    write_loadout(&config.join("scry/loadouts"), "xdgonly", "\"math\"");
    let extra = dir.path().join("extra");
    write_loadout(&extra, "tiny", "\"json as j\"");
    let mut cmd = scry_command();
    cmd.arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--loadouts")
        .arg(&extra)
        .args(["--default-loadout", "tiny"])
        .env("XDG_CONFIG_HOME", &config);
    let serve = ServeProcess::start_cmd(cmd, &socket).await;
    let client = client_316_discover(&socket).await;
    let run = async {
        let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
        assert!(
            instructions.contains("tiny (default): The tiny test loadout."),
            "{instructions}"
        );
        assert!(
            instructions.contains("xdgonly: The xdgonly test loadout."),
            "{instructions}"
        );
        let tools = client.list_all_tools().await.expect("tools/list");
        let py = tools.iter().find(|t| t.name == "scry_cell").unwrap();
        assert_eq!(
            py.input_schema["properties"]["loadout"]["enum"],
            json!(["plot", "science", "svg", "tiny", "xdgonly"])
        );
        assert!(py.output_schema.is_some());
        let Value::Object(args) = json!({"notebook": "uds", "code": "j.dumps({'a': 1})"}) else {
            unreachable!()
        };
        let r = to_json(
            &client
                .call_tool(
                    rmcp::model::CallToolRequestParams::new("scry_cell").with_arguments(args),
                )
                .await
                .expect("scry_cell"),
        );
        assert!(!is_error(&r), "--loadouts replaced the XDG 'tiny': {r}");
        assert_eq!(r["structuredContent"]["cell"]["loadout"], "tiny");
        assert_eq!(r["structuredContent"]["result"], "'{\"a\": 1}'");

        // kaijutsu's deployed rmcp sees the same notebook and the structure.
        let c = rmcp311::initialize(&socket).await;
        let Value::Object(args) = json!({"notebook": "uds", "code": "j.dumps(2)"}) else {
            unreachable!()
        };
        let r = c
            .call_tool(
                rmcp_311::model::CallToolRequestParams::new("scry_cell").with_arguments(args),
            )
            .await
            .expect("scry_cell from rmcp 3.11");
        let r = serde_json::to_value(&r).unwrap();
        assert_eq!(r["structuredContent"]["cell"]["id"], "uds#2", "{r}");
        assert_eq!(r["structuredContent"]["result"], "'2'", "{r}");

        // The old name works from both. On 2026-07-28, HTTP names the tool in
        // a header too (`Mcp-Name`), which rmcp checks before we rename it.
        let Value::Object(args) = json!({"notebook": "uds", "code": "3"}) else {
            unreachable!()
        };
        let old = rmcp::model::CallToolRequestParams::new("python").with_arguments(args.clone());
        let r = to_json(&client.call_tool(old).await.expect("the old name"));
        assert_eq!(r["structuredContent"]["cell"]["id"], "uds#3", "{r}");
        let old = rmcp_311::model::CallToolRequestParams::new("python").with_arguments(args);
        let r = c.call_tool(old).await.expect("the old name from rmcp 3.11");
        let r = serde_json::to_value(&r).unwrap();
        assert_eq!(r["structuredContent"]["cell"]["id"], "uds#4", "{r}");
        c.cancel().await.expect("cancel");
    };
    tokio::time::timeout(SERVE_DEADLINE, run)
        .await
        .expect("scry_cell round trip timed out");
    client.cancel().await.expect("cancel");
    let log = serve.stderr();
    assert!(
        log.contains("loadout tiny") && log.contains("replaces"),
        "the override is logged: {log}"
    );
}
