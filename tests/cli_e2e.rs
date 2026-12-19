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
use tokio::process::Command;

/// Bound every child interaction so a regression (e.g. bare `scry-mcp`
/// starting an MCP server and waiting on stdin) fails instead of hanging.
const DEADLINE: Duration = Duration::from_secs(30);

#[tokio::test]
async fn stdio_verb_serves_mcp() {
    let mut cmd = Command::new(BIN);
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
        assert_eq!(names, ["whiteboard", "whiteboard_list"]);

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
    // stdin is left open (piped, never written) on purpose: if a bare
    // invocation ever starts an MCP server again, it blocks reading stdin and
    // the deadline fails the test instead of EOF quietly ending the session.
    // `wait_with_output` would close stdin first, so hold our end open
    // explicitly until the child has exited.
    let mut child = Command::new(BIN)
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
/// spinning worker.
struct KillOnDrop(Vec<u32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if !pid_gone(pid) {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        }
    }
}

/// Workers die with the server: kill -9 the stdio server and every worker it
/// started must vanish. An idle worker sees its protocol socket close and
/// exits; a busy one never reads the socket, so only PR_SET_PDEATHSIG can
/// stop it.
#[tokio::test]
async fn workers_die_when_the_server_is_killed() {
    let mut cmd = Command::new(BIN);
    cmd.args(["stdio", "--exec-timeout", "600"])
        .env("RUST_LOG", "warn");
    let (transport, _stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn scry-mcp stdio");
    let server_pid = transport.id().expect("server pid");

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
        let busy_call = tokio::spawn(async move {
            peer.call_tool(whiteboard_call("busy", "while True: pass"))
                .await
        });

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
        let _cleanup = KillOnDrop(workers.clone());
        for &pid in &workers {
            assert_eq!(
                stat_field(pid, 5),
                Some(pid as i64),
                "worker leads its own process group"
            );
        }
        // Let the busy worker get into its loop.
        tokio::time::sleep(Duration::from_millis(300)).await;

        unsafe { libc::kill(server_pid as libc::pid_t, libc::SIGKILL) };
        for pid in workers {
            assert!(
                eventually(Duration::from_secs(10), || pid_gone(pid)).await,
                "worker {pid} outlived its server"
            );
        }
        busy_call.abort();
        drop(client);
    };
    tokio::time::timeout(DEADLINE, run)
        .await
        .expect("parent-death test timed out");
}

/// `scry-mcp worker` is internal; run by hand it refuses clearly.
#[tokio::test]
async fn worker_verb_refuses_to_run_without_the_server() {
    let output = Command::new(BIN)
        .arg("worker")
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run scry-mcp worker");
    assert_eq!(output.status.code(), Some(70));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("only the scry server starts it"),
        "{stderr}"
    );
}
