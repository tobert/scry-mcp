//! End-to-end tests against the real `scry-mcp` binary.
//!
//! These spawn child processes, each with its own interpreter, so they don't
//! need `PYTHON_LOCK`.

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::ProtocolVersion;
use rmcp::transport::TokioChildProcess;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_scry-mcp");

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
