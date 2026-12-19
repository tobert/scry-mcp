//! Running `scry-mcp serve` as a systemd user service
//! (`contrib/systemd/scry-mcp.service`): sd_notify readiness for
//! `Type=notify`, and the restart paths the unit relies on, checked with a
//! fake `NOTIFY_SOCKET` and temporary `XDG_RUNTIME_DIR`/`XDG_STATE_HOME`.
//! Nothing here talks to a real service manager.
//!
//! Already covered elsewhere, so not repeated here: a second serve on a live
//! socket exits non-zero and leaves the first one's socket alone
//! (`serve_uds.rs::second_server_on_a_live_socket_refuses_to_start`); a
//! killed serve's archive stays consistent with `--state-dir`
//! (`archive.rs::kill_9_mid_run_leaves_a_consistent_archive`); workers die
//! with a SIGKILLed server (`cli_e2e.rs::workers_die_when_the_server_is_killed`).

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ProtocolVersion};
use rmcp::transport::StreamableHttpClientTransport;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::time::{Duration, Instant};

type Client = rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig>;

async fn uds_client(socket: &Path) -> Client {
    let transport = StreamableHttpClientTransport::from_unix_socket(
        socket.to_str().unwrap(),
        "http://localhost/mcp",
    );
    tokio::time::timeout(
        SERVE_DEADLINE,
        client_config(ProtocolVersion::V_2025_11_25).serve(transport),
    )
    .await
    .expect("initialize timed out")
    .expect("initialize over the unix socket")
}

async fn call(client: &Client, params: CallToolRequestParams) -> Value {
    to_json(
        &tokio::time::timeout(SERVE_DEADLINE, client.call_tool(params))
            .await
            .expect("tools/call timed out")
            .expect("tools/call"),
    )
}

// --- a fake service manager's notify socket --------------------------------------

/// A datagram socket standing in for systemd's notify socket.
struct NotifySocket {
    sock: tokio::net::UnixDatagram,
    /// What `NOTIFY_SOCKET` is set to.
    env: OsString,
}

impl NotifySocket {
    /// Bound at `path`.
    fn at_path(path: &Path) -> Self {
        Self {
            sock: tokio::net::UnixDatagram::bind(path).expect("bind notify socket"),
            env: path.as_os_str().to_owned(),
        }
    }

    /// Bound to a unique abstract name; `NOTIFY_SOCKET` is `@name`.
    fn in_abstract_namespace() -> Self {
        use std::os::linux::net::SocketAddrExt;
        let name = unique_temp_path("notify")
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
            .expect("abstract address");
        let std_sock =
            std::os::unix::net::UnixDatagram::bind_addr(&addr).expect("bind abstract socket");
        std_sock.set_nonblocking(true).unwrap();
        Self {
            sock: tokio::net::UnixDatagram::from_std(std_sock).unwrap(),
            env: format!("@{name}").into(),
        }
    }

    /// The next message from `serve` (bounded; a timeout shows its log).
    async fn recv(&self, serve: &ServeProcess) -> String {
        let mut buf = vec![0u8; 4096];
        let n = tokio::time::timeout(SERVE_DEADLINE, self.sock.recv(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("no sd_notify message arrived:\n{}", serve.stderr()))
            .expect("recv on the notify socket");
        String::from_utf8(buf[..n].to_vec()).expect("sd_notify messages are UTF-8")
    }

    /// Whether a message is waiting (doesn't wait).
    fn pending(&self) -> Option<String> {
        let mut buf = vec![0u8; 4096];
        match self.sock.try_recv(&mut buf) {
            Ok(n) => Some(String::from_utf8_lossy(&buf[..n]).into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(e) => panic!("try_recv on the notify socket: {e}"),
        }
    }
}

fn has_line(message: &str, line: &str) -> bool {
    message.lines().any(|l| l == line)
}

/// How long the `slowstart` loadout's prelude takes, so its startup probe
/// (which runs the prelude) holds startup for at least this long.
const PROBE_DELAY: Duration = Duration::from_millis(1500);

/// A loadout whose prelude sleeps for [`PROBE_DELAY`] and writes what its
/// worker sees of `NOTIFY_SOCKET` to `seen` (a probe worker, started before
/// READY, is where an inherited variable would show up first).
fn write_slow_loadout(root: &Path, seen: &Path) {
    let dir = root.join("slowstart");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: slowstart\ndescription: Starts slowly.\n---\n# slowstart\n",
    )
    .unwrap();
    std::fs::write(dir.join("loadout.toml"), "prelude = \"prelude.py\"\n").unwrap();
    let seen = seen.to_str().unwrap();
    assert!(!seen.contains(['\'', '\\']), "{seen}");
    std::fs::write(
        dir.join("prelude.py"),
        format!(
            "import os, time\n\
             with open('{seen}', 'w') as f:\n    f.write(repr(os.environ.get('NOTIFY_SOCKET')))\n\
             time.sleep({})\n",
            PROBE_DELAY.as_secs_f64()
        ),
    )
    .unwrap();
}

/// READY=1 comes only once the runtime has started (the loadout probes are
/// done) and the MCP socket answers at once; its STATUS names the socket.
/// Workers, the probe workers included, never see NOTIFY_SOCKET. SIGTERM
/// sends STOPPING=1, and the process still exits cleanly.
#[tokio::test]
async fn ready_comes_after_startup_and_stopping_on_sigterm() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let notify = NotifySocket::at_path(&dir.path().join("notify"));
    let loadouts = dir.path().join("loadouts");
    let seen = dir.path().join("probe-saw-notify-socket");
    write_slow_loadout(&loadouts, &seen);
    let mut cmd = scry_command();
    cmd.arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--no-sandbox")
        .arg("--loadouts")
        .arg(&loadouts)
        .env("NOTIFY_SOCKET", &notify.env);
    let started = Instant::now();
    let mut serve = ServeProcess::spawn_cmd(cmd, &socket);

    let ready = notify.recv(&serve).await;
    let elapsed = started.elapsed();
    // Before anything else: does the socket answer now? (Within a second,
    // which a READY sent before the PROBE_DELAY-long startup would miss.)
    let answers = http_answers(&socket).await;
    assert!(has_line(&ready, "READY=1"), "{ready:?}");
    assert!(
        answers,
        "READY=1 arrived but the socket did not answer at once:\n{}",
        serve.stderr()
    );
    assert!(
        elapsed >= PROBE_DELAY,
        "READY=1 after {elapsed:?}, before the slowstart probe ({PROBE_DELAY:?}) could finish"
    );
    let status = ready
        .lines()
        .find_map(|l| l.strip_prefix("STATUS="))
        .unwrap_or_else(|| panic!("no STATUS= in {ready:?}"));
    assert!(status.contains(socket.to_str().unwrap()), "{status}");
    assert_eq!(notify.pending(), None, "one message at startup");

    assert_eq!(
        std::fs::read_to_string(&seen).expect("the probe ran the prelude"),
        "None",
        "a probe worker inherited NOTIFY_SOCKET"
    );
    let client = uds_client(&socket).await;
    let r = call(
        &client,
        python_call(json!({
            "notebook": "env",
            "code": "import os\nprint('NOTIFY_SOCKET =', os.environ.get('NOTIFY_SOCKET'))",
        })),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    assert!(
        result_text(&r).contains("NOTIFY_SOCKET = None"),
        "a notebook worker inherited NOTIFY_SOCKET: {r}"
    );
    client.cancel().await.expect("cancel");

    let exit = serve.signal_and_wait(libc::SIGTERM).await;
    assert!(exit.success(), "{exit}\n{}", serve.stderr());
    let stopping = notify.recv(&serve).await;
    assert!(has_line(&stopping, "STOPPING=1"), "{stopping:?}");
    assert_eq!(notify.pending(), None, "nothing after STOPPING=1");
}

/// `NOTIFY_SOCKET=@name` (an abstract socket, as systemd may hand out)
/// works the same.
#[tokio::test]
async fn an_abstract_notify_socket_gets_ready_and_stopping() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let notify = NotifySocket::in_abstract_namespace();
    let mut cmd = scry_command();
    cmd.arg("serve")
        .arg("--socket")
        .arg(&socket)
        .env("NOTIFY_SOCKET", &notify.env);
    let mut serve = ServeProcess::start_cmd(cmd, &socket).await;
    assert!(has_line(&notify.recv(&serve).await, "READY=1"));
    let exit = serve.signal_and_wait(libc::SIGINT).await;
    assert!(exit.success(), "{exit}\n{}", serve.stderr());
    assert!(has_line(&notify.recv(&serve).await, "STOPPING=1"));
}

/// A NOTIFY_SOCKET scry can't use (relative, `vsock:`, empty, a bare `@`)
/// is a startup error naming it, before the MCP socket is even attempted
/// (no lock file either): otherwise systemd would wait out TimeoutStartSec
/// for a READY=1 that can never come.
#[tokio::test]
async fn an_unusable_notify_socket_stops_startup() {
    let _wd = Watchdog::new(WATCHDOG);
    for bad in ["relative/notify", "vsock:2:1234", "", "@"] {
        let dir = private_dir();
        let socket = dir.path().join("mcp.sock");
        let mut cmd = scry_command();
        cmd.arg("serve")
            .arg("--socket")
            .arg(&socket)
            .env("NOTIFY_SOCKET", bad);
        let (status, stderr) = serve_expecting_failure(cmd).await;
        assert!(!status.success(), "{bad:?}");
        assert!(stderr.contains("NOTIFY_SOCKET"), "{bad:?}: {stderr}");
        assert!(stderr.contains(&format!("{bad:?}")), "{bad:?}: {stderr}");
        assert!(!socket.exists(), "{bad:?}: no socket was created");
        assert!(
            !dir.path().join("mcp.sock.lock").exists(),
            "{bad:?}: the socket was never attempted"
        );
    }
}

/// A notify socket nobody listens on (the manager went away) is logged as
/// an error, and scry keeps serving: systemd, if it is still there, times
/// the start out instead.
#[tokio::test]
async fn a_failed_notify_is_logged_and_serving_goes_on() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let socket = dir.path().join("mcp.sock");
    let gone = dir.path().join("notify-gone");
    let mut cmd = scry_command();
    cmd.arg("serve")
        .arg("--socket")
        .arg(&socket)
        .env("NOTIFY_SOCKET", &gone);
    let mut serve = ServeProcess::start_cmd(cmd, &socket).await;
    let log = serve.wait_for_log("READY=1").await;
    assert!(log.contains("ERROR"), "{log}");
    assert!(log.contains(gone.to_str().unwrap()), "{log}");
    let client = uds_client(&socket).await;
    client.cancel().await.expect("cancel");
    let exit = serve.signal_and_wait(libc::SIGTERM).await;
    assert!(exit.success(), "{exit}\n{}", serve.stderr());
}

// --- restarts, as Restart=on-failure does them -------------------------------------

/// The unit's own paths, with temporary XDG dirs: `serve --socket
/// $XDG_RUNTIME_DIR/scry/mcp.sock` and the default archive under
/// `$XDG_STATE_HOME`. After SIGKILL (no cleanup at all) the next start
/// replaces the stale socket, takes the default state dir's lock again,
/// lists the archived boards, and the first cell in an old notebook says its
/// namespace is new.
#[tokio::test]
async fn after_sigkill_a_restart_on_the_unit_paths_serves_the_archive() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let runtime_dir = tmp.path().join("run");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime_dir)
        .unwrap();
    let state_home = tmp.path().join("state");
    let socket = runtime_dir.join("scry").join("mcp.sock");
    let unit_cmd = || {
        let mut cmd = scry_command();
        cmd.arg("serve")
            .arg("--socket")
            .arg(&socket)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_STATE_HOME", &state_home);
        cmd
    };
    let archive_line = |client: &Client| {
        let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
        instructions
            .lines()
            .find(|l| l.contains("Archive: ON, in "))
            .unwrap_or_else(|| panic!("no archive line: {instructions}"))
            .to_string()
    };

    let mut first = ServeProcess::start_cmd(unit_cmd(), &socket).await;
    let client = uds_client(&socket).await;
    let archive = archive_line(&client);
    assert!(
        archive.contains(state_home.join("scry").to_str().unwrap()),
        "{archive}"
    );
    let r = call(
        &client,
        python_call(json!({ "notebook": "nb", "code": "x = 41" })),
    )
    .await;
    assert_eq!(cell_id(&r), "nb#1");
    assert!(!is_error(
        &call(&client, whiteboard_call("kept", VALID_SVG_CODE)).await
    ));
    client.cancel().await.expect("cancel");
    let workers = children_of(first.pid());
    assert_eq!(workers.len(), 2, "one worker per notebook: {workers:?}");

    let status = first.signal_and_wait(libc::SIGKILL).await;
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");
    assert!(
        std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket(),
        "SIGKILL leaves the socket behind"
    );
    for pid in workers {
        assert!(
            eventually(Duration::from_secs(5), || pid_not_running(pid)).await,
            "worker {pid} outlived its server"
        );
    }

    let mut second = ServeProcess::start_cmd(unit_cmd(), &socket).await;
    second.wait_for_log("removed stale MCP socket").await;
    let client = uds_client(&socket).await;
    assert_eq!(archive_line(&client), archive, "same default state dir");
    let list = result_text(&call(&client, CallToolRequestParams::new("whiteboard_list")).await);
    assert!(list.contains("Board: kept\nVersion: 1"), "{list}");
    let r = call(
        &client,
        python_call(json!({ "notebook": "nb", "code": "print('x' in globals())" })),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    assert_eq!(cell_id(&r), "nb#2", "numbering continues from the log");
    let text = result_text(&r);
    assert!(
        text.contains("NOTE: notebook 'nb' has a new, empty Python namespace"),
        "{text}"
    );
    assert!(text.contains("scry was restarted"), "{text}");
    assert!(text.contains("False"), "nothing was restored: {text}");
    client.cancel().await.expect("cancel");
    let exit = second.signal_and_wait(libc::SIGTERM).await;
    assert!(exit.success(), "{exit}\n{}", second.stderr());
}
