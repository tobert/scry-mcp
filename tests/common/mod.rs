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
        AppState::new(None),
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

/// Build a `tools/call` for `whiteboard_write`.
pub fn whiteboard_call(name: &str, code: &str) -> CallToolRequestParams {
    let Value::Object(args) = json!({ "name": name, "code": code }) else {
        unreachable!("json! object literal is an object");
    };
    CallToolRequestParams::new("whiteboard_write").with_arguments(args)
}

/// Build a `tools/call` for any tool from a JSON object of arguments.
pub fn tool_call(tool: &'static str, args: Value) -> CallToolRequestParams {
    let Value::Object(args) = args else {
        panic!("{tool} arguments must be a JSON object: {args}");
    };
    CallToolRequestParams::new(tool).with_arguments(args)
}

/// Build a `tools/call` for `scry_cell` from a JSON object of arguments.
pub fn scry_cell_call(args: Value) -> CallToolRequestParams {
    let Value::Object(args) = args else {
        panic!("scry_cell arguments must be a JSON object: {args}");
    };
    CallToolRequestParams::new("scry_cell").with_arguments(args)
}

/// Build a `tools/call` for `notebook_close`.
pub fn close_call(notebook: &str) -> CallToolRequestParams {
    let Value::Object(args) = json!({ "notebook": notebook }) else {
        unreachable!("json! object literal is an object");
    };
    CallToolRequestParams::new("notebook_close").with_arguments(args)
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

/// The text after the leading `Cell: <board>#<n>` paragraph, which every
/// result of a cell that ran starts with.
pub fn after_cell_line<'a>(text: &'a str, board: &str) -> &'a str {
    let (first, rest) = text
        .split_once("\n\n")
        .unwrap_or_else(|| panic!("no cell line paragraph: {text}"));
    assert!(
        first.starts_with(&format!("Cell: {board}#")),
        "result starts with its cell id: {text}"
    );
    rest
}

/// The cell id a result reports (`Cell: <id>` line), checked against its
/// `_meta`.
pub fn cell_id(result: &Value) -> String {
    let text = result_text(result);
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("Cell: "))
        .unwrap_or_else(|| panic!("no Cell: line: {text}"))
        .to_string();
    assert_eq!(
        result["_meta"]["scry/cell"]["id"], line,
        "_meta carries the same cell id: {result}"
    );
    line
}

pub fn is_error(result: &Value) -> bool {
    result["isError"].as_bool().unwrap_or(false)
}

/// Whether `pid` is no longer *running*: it has no /proc entry, or it is a
/// zombie awaiting its reaper. This says nothing about who reaps it; use
/// [`pid_exists`] to assert that a process we own was reaped.
pub fn pid_not_running(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        // ESRCH: the process vanished between open and read.
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => true,
        Err(e) => panic!("reading /proc/{pid}/stat: {e}"),
        Ok(stat) => stat_state(&stat) == Some('Z'),
    }
}

/// Whether `pid` is a zombie (exited, not yet reaped).
pub fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| stat_state(&s))
        == Some('Z')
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

/// Aborts the whole test process if the test that created it is still running
/// after `limit`. Independent of tokio: it fires even when a runtime thread is
/// stuck in a synchronous loop, where `tokio::time::timeout` never would.
/// Hold it for the test's lifetime: `let _wd = Watchdog::new(WATCHDOG);`.
pub struct Watchdog {
    _done: std::sync::mpsc::Sender<()>,
}

/// The default per-test watchdog limit.
pub const WATCHDOG: Duration = Duration::from_secs(90);

impl Watchdog {
    pub fn new(limit: Duration) -> Self {
        let name = std::thread::current()
            .name()
            .unwrap_or("<unnamed test>")
            .to_string();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                eprintln!("\nWATCHDOG: test `{name}` still running after {limit:?}; aborting");
                std::process::abort();
            }
        });
        Self { _done: tx }
    }
}

/// A path in the temp dir unique to this test process and call.
pub fn unique_temp_path(tag: &str) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("scry-test-{}-{n}-{tag}", std::process::id()))
}

/// A file a cell creates to say "I got here", so tests wait on a state
/// transition rather than sleeping and hoping. Removed on drop.
pub struct Marker {
    path: std::path::PathBuf,
}

impl Marker {
    pub fn new(tag: &str) -> Self {
        let path = unique_temp_path(tag);
        let _ = std::fs::remove_file(&path);
        Self { path }
    }

    /// The path as a Python string literal.
    pub fn py(&self) -> String {
        let s = self.path.to_str().expect("utf-8 temp path");
        assert!(!s.contains(['\'', '\\']), "unexpected temp path {s}");
        format!("'{s}'")
    }

    /// A Python statement that creates the marker (needs `open`, so an
    /// unrestricted notebook).
    pub fn touch_py(&self) -> String {
        format!("open({}, 'w').close()", self.py())
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn touch(&self) {
        std::fs::write(&self.path, b"").expect("create marker");
    }

    /// Wait until the marker exists; panics after `within`.
    #[track_caller]
    pub fn wait(&self, within: Duration) -> impl std::future::Future<Output = ()> + '_ {
        let caller = std::panic::Location::caller();
        async move {
            assert!(
                eventually(within, || self.exists()).await,
                "marker {} not created within {within:?} (waited at {caller})",
                self.path.display()
            );
        }
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A fake `scry-mcp worker`: a Python script that speaks the worker protocol
/// on fd 0 and then misbehaves as `body` says. The prelude reads `Init` and
/// defines `ready()`, `send(msg)`, `send_raw(bytes)`, `recv()` and
/// `serve_runs()`. Point `WorkerConfig::worker_bin` at [`FakeWorker::path`].
pub struct FakeWorker {
    path: std::path::PathBuf,
}

/// Shared with the crate's unit tests (`src/exec/worker_executor/tests.rs`).
const FAKE_PRELUDE: &str = include_str!("fake_worker_prelude.py");

impl FakeWorker {
    pub fn new(tag: &str, body: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let path = unique_temp_path(&format!("fake-{tag}.py"));
        std::fs::write(&path, format!("{FAKE_PRELUDE}{body}\n")).expect("write fake worker");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod fake worker");
        Self { path }
    }

    pub fn config(&self) -> WorkerConfig {
        let mut config = WorkerConfig::new(&self.path);
        config.interrupt_grace = Duration::from_secs(1);
        config.startup_timeout = Duration::from_secs(10);
        config
    }
}

impl Drop for FakeWorker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// --- `scry-mcp serve` over a Unix socket -------------------------------------

/// Upper bound for any single wait on a child process or socket.
pub const SERVE_DEADLINE: Duration = Duration::from_secs(30);

/// A private (0700) scratch directory, short enough for sun_path.
pub fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("scry")
        .tempdir()
        .expect("create temp dir")
}

/// A running `scry-mcp serve`, killed on drop. Its stderr is collected.
pub struct ServeProcess {
    pub child: tokio::process::Child,
    pub socket: std::path::PathBuf,
    stderr: Arc<std::sync::Mutex<String>>,
    /// The collector of `stderr`; done once the pipe is closed.
    stderr_closed: Option<tokio::task::JoinHandle<()>>,
}

impl ServeProcess {
    /// `scry-mcp serve --socket <socket> <extra...>`, ready to accept.
    pub async fn start(socket: &std::path::Path, extra: &[&str]) -> Self {
        let mut cmd = scry_command();
        cmd.arg("serve").arg("--socket").arg(socket).args(extra);
        Self::start_cmd(cmd, socket).await
    }

    /// Spawn `cmd` (a `serve` invocation) and wait until `socket` accepts.
    /// Unless `cmd` sets `XDG_STATE_HOME` itself, its default archive goes
    /// under the socket's (temporary) directory, never the real one.
    pub async fn start_cmd(cmd: tokio::process::Command, socket: &std::path::Path) -> Self {
        let mut me = Self::spawn_cmd(cmd, socket);
        me.wait_ready().await;
        me
    }

    /// Spawn `cmd` (a `serve` invocation) without waiting for it to serve.
    /// The state dir is isolated as in [`Self::start_cmd`].
    pub fn spawn_cmd(mut cmd: tokio::process::Command, socket: &std::path::Path) -> Self {
        isolate_state_home(&mut cmd, socket);
        cmd.env("RUST_LOG", "scry_mcp=info")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().expect("spawn scry-mcp serve");
        let stderr = Arc::new(std::sync::Mutex::new(String::new()));
        let mut pipe = child.stderr.take().expect("piped stderr");
        let sink = stderr.clone();
        let collector = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(&mut pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("[serve] {line}");
                let mut s = sink.lock().unwrap();
                s.push_str(&line);
                s.push('\n');
            }
        });
        Self {
            child,
            socket: socket.to_path_buf(),
            stderr,
            stderr_closed: Some(collector),
        }
    }

    /// Wait until the socket answers HTTP; panics if serve exits first or
    /// after [`SERVE_DEADLINE`].
    pub async fn wait_ready(&mut self) {
        let end = tokio::time::Instant::now() + SERVE_DEADLINE;
        loop {
            // Ready means the application answers HTTP, not just that the
            // socket accepts: bind (and the backlog) come before chmod and
            // before the server starts serving.
            if http_answers(&self.socket).await {
                return;
            }
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                self.wait_stderr_closed().await;
                panic!(
                    "scry-mcp serve exited ({status}) before its socket was ready:\n{}",
                    self.stderr()
                );
            }
            assert!(
                tokio::time::Instant::now() < end,
                "socket {} never became ready:\n{}",
                self.socket.display(),
                self.stderr()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    pub fn pid(&self) -> u32 {
        self.child.id().expect("serve pid")
    }

    /// Wait (bounded) for stderr to contain `needle`.
    pub async fn wait_for_log(&self, needle: &str) -> String {
        let ok = eventually(SERVE_DEADLINE, || self.stderr().contains(needle)).await;
        assert!(ok, "never logged {needle:?}:\n{}", self.stderr());
        self.stderr()
    }

    /// Send `sig` and wait (bounded) for exit, and for its whole stderr:
    /// the process exiting doesn't mean its last lines have been read.
    pub async fn signal_and_wait(&mut self, sig: libc::c_int) -> std::process::ExitStatus {
        unsafe { libc::kill(self.pid() as libc::pid_t, sig) };
        let status = tokio::time::timeout(SERVE_DEADLINE, self.child.wait())
            .await
            .expect("serve did not exit after the signal")
            .expect("wait");
        self.wait_stderr_closed().await;
        status
    }

    /// Wait (bounded) until every line of stderr has been collected.
    async fn wait_stderr_closed(&mut self) {
        if let Some(collector) = self.stderr_closed.take() {
            tokio::time::timeout(SERVE_DEADLINE, collector)
                .await
                .expect("serve's stderr never closed")
                .expect("the stderr collector failed");
        }
    }
}

/// Point `cmd`'s `XDG_STATE_HOME` (where `serve` archives by default) at
/// `<socket dir>/xdg-state` unless it sets one already, so tests never write
/// to the real state directory.
pub fn isolate_state_home(cmd: &mut tokio::process::Command, socket: &std::path::Path) {
    let dir = socket.parent().expect("socket has a parent");
    let set = cmd
        .as_std()
        .get_envs()
        .any(|(k, _)| k == std::ffi::OsStr::new("XDG_STATE_HOME"));
    if !set {
        cmd.env("XDG_STATE_HOME", dir.join("xdg-state"));
    }
}

/// `scry-mcp` as a command, with `XDG_CONFIG_HOME` pointed at a directory
/// that doesn't exist, so the user's own loadouts
/// (`~/.config/scry/loadouts`) never leak into a test. Every test that runs
/// the binary starts here.
///
/// `NOTIFY_SOCKET` is removed too: when the tests run inside a systemd
/// service (an agent's shell, CI), an inherited one would have every test
/// server tell that service manager it is READY or STOPPING. Tests that want
/// readiness set their own.
pub fn scry_command() -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(BIN);
    cmd.env("XDG_CONFIG_HOME", no_config_home())
        .env_remove("NOTIFY_SOCKET");
    cmd
}

/// A config home with nothing in it (it doesn't exist).
pub fn no_config_home() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("scry-no-xdg-config")
}

/// `--state-dir` beside `socket`, for tests that look inside the archive.
pub fn state_dir_beside(socket: &std::path::Path) -> std::path::PathBuf {
    socket.parent().expect("socket has a parent").join("state")
}

/// Whether an HTTP request on `socket` gets any response within a second
/// (async, so a full backlog can't block a runtime thread).
pub async fn http_answers(socket: &std::path::Path) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let probe = async {
        let mut s = tokio::net::UnixStream::connect(socket).await?;
        s.write_all(b"GET /mcp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut head = [0u8; 12];
        s.read_exact(&mut head).await?;
        Ok::<_, std::io::Error>(head.starts_with(b"HTTP/1.1 "))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(1), probe).await,
        Ok(Ok(true))
    )
}

/// Run a `serve` invocation that is expected to fail; return (status, stderr).
pub async fn serve_expecting_failure(
    mut cmd: tokio::process::Command,
) -> (std::process::ExitStatus, String) {
    // Should it get as far as archiving, keep that out of the real state dir.
    let state_home = private_dir();
    let set = cmd
        .as_std()
        .get_envs()
        .any(|(k, _)| k == std::ffi::OsStr::new("XDG_STATE_HOME"));
    if !set {
        cmd.env("XDG_STATE_HOME", state_home.path());
    }
    cmd.env("RUST_LOG", "scry_mcp=info")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(SERVE_DEADLINE, cmd.output())
        .await
        .expect("serve should fail promptly, not keep running")
        .expect("run scry-mcp serve");
    (
        out.status,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A minimal HTTP/1.1 response.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One request on a fresh connection (`Connection: close`), by hand, so
/// tests control every header. `headers` must include `Host` if wanted.
pub async fn http_on<S>(
    mut stream: S,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut req = format!("{method} {target} HTTP/1.1\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let io = async {
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(body).await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        Ok::<_, std::io::Error>(raw)
    };
    let raw = tokio::time::timeout(SERVE_DEADLINE, io)
        .await
        .expect("HTTP exchange timed out")
        .expect("HTTP exchange");
    parse_http_response(&raw, method == "HEAD")
}

pub async fn http_unix(
    socket: &std::path::Path,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .unwrap_or_else(|e| panic!("connect {}: {e}", socket.display()));
    http_on(stream, method, target, headers, body).await
}

pub async fn http_tcp(
    addr: &str,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .unwrap_or_else(|e| panic!("connect {addr}: {e}"));
    http_on(stream, method, target, headers, body).await
}

fn parse_http_response(raw: &[u8], head_only: bool) -> HttpResponse {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no header end in {:?}", String::from_utf8_lossy(raw)));
    let head = std::str::from_utf8(&raw[..split]).expect("ASCII headers");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line {status_line:?}"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked")
    });
    if chunked && !head_only {
        body = dechunk(&body);
    }
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size line");
        let size_str = std::str::from_utf8(&data[..eol]).expect("chunk size");
        let size = usize::from_str_radix(size_str.split(';').next().unwrap().trim(), 16)
            .expect("hex chunk size");
        data = &data[eol + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

// --- long-lived HTTP connections ---------------------------------------------

/// Send one request on `stream` without `Connection: close` and read just
/// the response head (and a Content-Length body, if any), leaving the
/// connection open. Returns the status.
pub async fn request_keep_open<S>(
    stream: &mut S,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
) -> u16
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut req = format!("{method} {target} HTTP/1.1\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    let io = async {
        stream.write_all(req.as_bytes()).await?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await? == 0 {
                return Err(std::io::Error::other(format!(
                    "EOF in the response head: {:?}",
                    String::from_utf8_lossy(&head)
                )));
            }
            head.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let len = text
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        Ok::<_, std::io::Error>(text)
    };
    let head = tokio::time::timeout(SERVE_DEADLINE, io)
        .await
        .expect("response head timed out")
        .expect("response head");
    head.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line in {head:?}"))
}

/// Whether the peer closes `stream` within `within` (reading and discarding
/// anything it still sends, e.g. SSE keep-alives).
pub async fn closed_within<S>(stream: &mut S, within: Duration) -> bool
where
    S: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let drain = async {
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    };
    tokio::time::timeout(within, drain).await.is_ok()
}
