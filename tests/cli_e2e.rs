//! End-to-end tests against the real `scry-mcp` binary.
//!
//! These spawn the server as a child process; it spawns its own workers.

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::ProtocolVersion;
use rmcp::transport::TokioChildProcess;
use std::process::Stdio;
use std::time::Duration;

/// Bound every child interaction so a regression (e.g. bare `scry-mcp`
/// starting an MCP server and waiting on stdin) fails instead of hanging.
const DEADLINE: Duration = Duration::from_secs(30);

#[tokio::test]
async fn stdio_verb_serves_mcp() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut cmd = scry_command();
    cmd.arg("stdio").env("RUST_LOG", "warn");
    let (transport, _stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn scry-mcp stdio");

    let run = async {
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .expect("initialize with the real binary");
        let info = client.peer_info().expect("server info");
        assert_eq!(info.server_info.as_ref().unwrap().name, "scry-mcp");

        let names: Vec<String> = client
            .list_all_tools()
            .await
            .expect("tools/list")
            .into_iter()
            .map(|t| t.name.into_owned())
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

        let result = to_json(
            &client
                .call_tool(whiteboard_call("e2e", VALID_SVG_CODE))
                .await
                .expect("tools/call"),
        );
        assert!(!is_error(&result), "{result}");
        assert!(
            result["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["type"] == "image" && c["mimeType"] == "image/png"),
            "{result}"
        );
        assert!(result_text(&result).contains("Board: e2e"), "{result}");
        client.cancel().await.expect("cancel");
    };
    tokio::time::timeout(DEADLINE, run)
        .await
        .expect("stdio e2e timed out");
}

#[tokio::test]
async fn bare_invocation_prints_help_and_fails() {
    let _wd = Watchdog::new(WATCHDOG);
    // stdin is left open (piped, never written) on purpose: if a bare
    // invocation ever starts an MCP server again, it blocks reading stdin and
    // the deadline fails the test instead of EOF quietly ending the session.
    // `wait_with_output` would close stdin first, so hold our end open
    // explicitly until the child has exited.
    let mut child = scry_command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn bare scry-mcp");
    let stdin_held_open = child.stdin.take().expect("piped stdin");
    let mut child_stdout = child.stdout.take().expect("piped stdout");
    let mut child_stderr = child.stderr.take().expect("piped stderr");
    let collect = async {
        use tokio::io::AsyncReadExt;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (r1, r2, status) = tokio::join!(
            child_stdout.read_to_end(&mut out),
            child_stderr.read_to_end(&mut err),
            child.wait(),
        );
        r1.expect("read stdout");
        r2.expect("read stderr");
        (status.expect("wait for bare scry-mcp"), out, err)
    };
    let (status, out, err) = tokio::time::timeout(Duration::from_secs(10), collect)
        .await
        .expect("bare scry-mcp must exit promptly, not wait on stdin");
    drop(stdin_held_open);
    let output = std::process::Output {
        status,
        stdout: out,
        stderr: err,
    };

    assert!(!output.status.success(), "bare scry-mcp must exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let usage = format!("{stdout}{stderr}");
    assert!(
        usage.contains("Usage: scry-mcp <COMMAND>"),
        "no usage: {usage}"
    );
    assert!(
        usage.contains("stdio"),
        "usage lists the stdio verb: {usage}"
    );
    assert!(
        !stdout.contains("jsonrpc"),
        "bare scry-mcp must not speak MCP on stdout: {stdout}"
    );
}

/// SIGKILLs leftover pids on drop, so a failing test doesn't leak a
/// spinning worker. Armed before anything can panic, then extended as pids
/// are discovered.
#[derive(Default)]
struct KillOnDrop(std::sync::Mutex<Vec<u32>>);

impl KillOnDrop {
    fn add(&self, pid: u32) {
        self.0.lock().unwrap().push(pid);
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for &pid in self.0.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            if !pid_not_running(pid) {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        }
    }
}

/// Aborts a task on drop (a failing test must not leave it running).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Workers die with the server: kill -9 the stdio server and every worker it
/// started must vanish. An idle worker sees its protocol socket close and
/// exits; a busy one never reads the socket, so only PR_SET_PDEATHSIG can
/// stop it.
#[tokio::test]
async fn workers_die_when_the_server_is_killed() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut cmd = scry_command();
    // Unsandboxed so the busy cell can say it is running by creating a file.
    cmd.args(["stdio", "--exec-timeout", "600", "--no-sandbox"])
        .env("RUST_LOG", "warn");
    let (transport, _stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn scry-mcp stdio");
    let server_pid = transport.id().expect("server pid");
    // Armed before anything can panic; workers are added as they're found.
    let cleanup = KillOnDrop::default();
    cleanup.add(server_pid);
    let running = Marker::new("busy");

    let run = async {
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .expect("initialize");
        let result = to_json(
            &client
                .call_tool(whiteboard_call("idle", "x = 1"))
                .await
                .expect("tools/call"),
        );
        assert!(!is_error(&result), "{result}");
        // Never answers: the worker spins until something kills it.
        let peer = client.peer().clone();
        let spin = format!("{}\nwhile True: pass", running.touch_py());
        let busy_call =
            tokio::spawn(async move { peer.call_tool(whiteboard_call("busy", &spin)).await });
        let _abort_busy = AbortOnDrop(busy_call);

        let find_workers = || -> Vec<u32> {
            children_of(server_pid)
                .into_iter()
                .filter(|pid| {
                    std::fs::read(format!("/proc/{pid}/cmdline"))
                        .map(|c| c.ends_with(b"worker\0"))
                        .unwrap_or(false)
                })
                .collect()
        };
        assert!(
            eventually(Duration::from_secs(10), || find_workers().len() == 2).await,
            "one worker per board: {:?}",
            find_workers()
        );
        let workers = find_workers();
        for &pid in &workers {
            cleanup.add(pid);
        }
        for &pid in &workers {
            assert_eq!(
                stat_field(pid, 5),
                Some(pid as i64),
                "worker leads its own process group"
            );
        }
        // The busy worker is in its loop: it will never read its socket
        // again, so only PR_SET_PDEATHSIG can stop it.
        running.wait(Duration::from_secs(10)).await;

        unsafe { libc::kill(server_pid as libc::pid_t, libc::SIGKILL) };
        for pid in workers {
            // Reparented, so not ours to reap: "not running" is the claim.
            assert!(
                eventually(Duration::from_secs(10), || pid_not_running(pid)).await,
                "worker {pid} outlived its server"
            );
        }
        drop(client);
    };
    tokio::time::timeout(DEADLINE, run)
        .await
        .expect("parent-death test timed out");
}

/// `scry-mcp worker` is internal; run by hand it refuses clearly.
#[tokio::test]
async fn worker_verb_refuses_to_run_without_the_server() {
    let _wd = Watchdog::new(WATCHDOG);
    let output = scry_command()
        .arg("worker")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(DEADLINE, output)
        .await
        .expect("scry-mcp worker must exit promptly")
        .expect("run scry-mcp worker");
    assert_eq!(output.status.code(), Some(70));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("only the scry server starts it"),
        "{stderr}"
    );
}

/// When the client hangs up, `stdio` shuts the executor down in order: a
/// busy cell that ignores SIGINT is killed and the server exits promptly,
/// instead of waiting out the cell's 600 s deadline.
#[tokio::test]
async fn stdio_session_end_stops_busy_workers() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut cmd = scry_command();
    cmd.args(["stdio", "--exec-timeout", "600", "--no-sandbox"])
        .env("RUST_LOG", "scry_mcp=info");
    let (transport, stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scry-mcp stdio");
    let mut stderr = stderr.expect("piped stderr");
    let log = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut log = String::new();
        let _ = stderr.read_to_string(&mut log).await;
        log
    });
    let server_pid = transport.id().expect("server pid");
    let cleanup = KillOnDrop::default();
    cleanup.add(server_pid);
    let running = Marker::new("stdio-busy");

    let run = async {
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .expect("initialize");
        let peer = client.peer().clone();
        let spin = format!(
            "import signal\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\n{}\nwhile True: pass",
            running.touch_py()
        );
        let _busy = AbortOnDrop(tokio::spawn(async move {
            peer.call_tool(whiteboard_call("busy", &spin)).await
        }));
        running.wait(Duration::from_secs(10)).await;
        let workers = children_of(server_pid);
        assert_eq!(workers.len(), 1, "one worker: {workers:?}");
        cleanup.add(workers[0]);

        client.cancel().await.expect("hang up");
        assert!(
            eventually(Duration::from_secs(20), || pid_not_running(server_pid)).await,
            "the server exited after the session ended"
        );
        assert!(pid_not_running(workers[0]), "its busy worker was stopped");
    };
    tokio::time::timeout(DEADLINE, run)
        .await
        .expect("session-end test timed out");
    // The server stopped its worker itself (rather than dying and leaving
    // it to PR_SET_PDEATHSIG): rmcp's client closes stdin, waits 3 s, then
    // sends SIGTERM, which scry turns into a short orderly shutdown.
    let log = tokio::time::timeout(DEADLINE, log)
        .await
        .expect("server stderr closes")
        .unwrap();
    assert!(log.contains("shutting down"), "{log}");
    assert!(log.contains("worker killed by signal 9"), "{log}");
    assert!(!log.contains("still busy"), "{log}");
}

/// Run `scry-mcp <args>` expecting it to refuse to start; its stderr.
async fn startup_error(args: &[&str], config_home: Option<&std::path::Path>) -> String {
    let mut cmd = scry_command();
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    if let Some(c) = config_home {
        cmd.env("XDG_CONFIG_HOME", c);
    }
    let output = tokio::time::timeout(DEADLINE, cmd.output())
        .await
        .expect("scry-mcp must exit promptly")
        .expect("run scry-mcp");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{args:?} must fail: {stderr}");
    stderr
}

/// A malformed, unknown or unusable loadout stops startup, naming what's
/// wrong (crash > a silently missing loadout).
#[tokio::test]
async fn bad_loadouts_stop_startup_with_the_reason() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let bad = dir.path().join("bad");
    std::fs::create_dir_all(bad.join("oops")).unwrap();
    std::fs::write(
        bad.join("oops/SKILL.md"),
        "---\nname: oops\ndescription: x\n---\n",
    )
    .unwrap();
    std::fs::write(
        bad.join("oops/loadout.toml"),
        "preload = [\"json\"]\nimprts = \"open\"\n",
    )
    .unwrap();
    let bad_dir = bad.to_str().unwrap();
    let err = startup_error(&["stdio", "--loadouts", bad_dir], None).await;
    let toml = bad.join("oops/loadout.toml");
    assert!(
        err.contains(toml.to_str().unwrap()),
        "names the file: {err}"
    );
    assert!(err.contains("imprts"), "{err}");

    // The same mistake in $XDG_CONFIG_HOME/scry/loadouts.
    let config = dir.path().join("config");
    std::fs::create_dir_all(config.join("scry")).unwrap();
    std::os::unix::fs::symlink(&bad, config.join("scry/loadouts")).unwrap();
    let err = startup_error(&["stdio"], Some(&config)).await;
    assert!(err.contains("imprts"), "{err}");

    let missing = dir.path().join("missing");
    let err = startup_error(&["stdio", "--loadouts", missing.to_str().unwrap()], None).await;
    assert!(err.contains(missing.to_str().unwrap()), "{err}");

    let err = startup_error(&["stdio", "--default-loadout", "nope"], None).await;
    assert!(
        err.contains("--default-loadout nope: no such loadout") && err.contains("svg"),
        "{err}"
    );

    // Under the sandbox, `open` can't be the default; and a default whose
    // preload can't import is refused with the import error.
    let err = startup_error(&["stdio", "--default-loadout", "open"], None).await;
    assert!(err.contains("--no-sandbox"), "{err}");
    let broken = dir.path().join("broken");
    std::fs::create_dir_all(broken.join("gone")).unwrap();
    std::fs::write(
        broken.join("gone/SKILL.md"),
        "---\nname: gone\ndescription: Missing module.\n---\n",
    )
    .unwrap();
    std::fs::write(
        broken.join("gone/loadout.toml"),
        "preload = [\"scry_no_such_module_xyz\"]\n",
    )
    .unwrap();
    let err = startup_error(
        &[
            "stdio",
            "--loadouts",
            broken.to_str().unwrap(),
            "--default-loadout",
            "gone",
        ],
        None,
    )
    .await;
    assert!(
        err.contains("default loadout gone is unavailable")
            && err.contains("scry_no_such_module_xyz"),
        "{err}"
    );
}
