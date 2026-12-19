//! [`WorkerExecutor`]: one `scry-mcp worker` process per notebook.
//!
//! Channels: the worker's fd 0 is one end of a socketpair carrying protocol
//! frames; its fds 1 and 2 are pipes whose read ends this process owns, so
//! cell output never mixes with the protocol and survives the worker's death.
//! When `Done` arrives the worker has already flushed, so draining the pipes
//! to empty collects everything the cell wrote. (Output from threads or
//! un-awaited subprocesses that keep writing after the cell returns lands in
//! the next cell's output.)
//!
//! Signals: only the task driving a cell ever signals its worker, and it
//! clears its own record of the cell before reaping. `interrupt()` and a
//! dropped `run()` future just notify that task, so nothing can signal a pid
//! after it has been reaped and reused.
//!
//! Process hygiene:
//! - Each worker leads its own process group, so when we kill a worker the
//!   SIGKILL to the group also takes down anything the cell started (ffmpeg,
//!   subprocesses).
//! - `PR_SET_PDEATHSIG(SIGKILL)` (set in `pre_exec`, then `getppid()` checked
//!   to close the race with a parent that already died) kills workers with
//!   the server. It covers the worker only: subprocesses a cell started
//!   outlive a server that dies abruptly. Forks happen on a dedicated thread;
//!   see [`super::spawner`].
//! - Workers are only reaped right after their group is SIGKILLed, so the
//!   pgid can't be reused by an unrelated process while we still signal it.
//!   Dropped workers are killed and reaped by tokio's `kill_on_drop`.

use super::protocol::{self, CellResult, FromWorker, KIND_LOG, KIND_MSG, ToWorker};
use super::spawner;
use super::{
    Captured, ExecError, Executor, InterruptCause, Outcome, Restart, RunOutput, RunRequest,
};
use futures_core::future::BoxFuture;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::Child;
use tokio::sync::{Notify, mpsc};

/// Per-stream output kept for one cell. More is counted and dropped.
pub const MAX_CAPTURE_BYTES: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// The `scry-mcp` binary to run as `<bin> worker`: `current_exe()` in
    /// production, `env!("CARGO_BIN_EXE_scry-mcp")` in integration tests.
    pub worker_bin: PathBuf,
    pub sandbox: bool,
    /// Most notebooks (each owning one worker slot, alive or dead) at once.
    pub max_workers: usize,
    /// How long a cell gets to stop after SIGINT before its worker's process
    /// group is SIGKILLed.
    pub interrupt_grace: Duration,
    /// How long a fresh worker gets to start Python and report ready.
    pub startup_timeout: Duration,
}

impl WorkerConfig {
    pub const DEFAULT_MAX_WORKERS: usize = 16;
    pub const DEFAULT_INTERRUPT_GRACE: Duration = Duration::from_secs(3);
    pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

    /// Defaults: sandbox on, 16 workers, 3 s grace, 30 s startup.
    pub fn new(worker_bin: impl Into<PathBuf>) -> Self {
        Self {
            worker_bin: worker_bin.into(),
            sandbox: true,
            max_workers: Self::DEFAULT_MAX_WORKERS,
            interrupt_grace: Self::DEFAULT_INTERRUPT_GRACE,
            startup_timeout: Self::DEFAULT_STARTUP_TIMEOUT,
        }
    }
}

/// What the reader task forwards from a worker's protocol channel.
enum Event {
    Msg(FromWorker),
    /// The worker closed the channel (it exited).
    Eof,
    /// The channel carried something that isn't a valid frame or message.
    Broken(String),
}

/// The read end of one of the worker's output pipes (fd 1 or fd 2).
struct OutputPipe {
    rx: pipe::Receiver,
    open: bool,
}

impl OutputPipe {
    /// Read everything buffered in the pipe right now, without waiting.
    ///
    /// Raw `read(2)` on purpose: tokio's `try_read` answers WouldBlock
    /// whenever the reactor hasn't *yet* seen the pipe become readable,
    /// which would drop output that is already there.
    fn drain_now(&mut self, into: &mut CaptureBuf) {
        let mut buf = [0u8; 16 * 1024];
        while self.open {
            let n = unsafe { libc::read(self.rx.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                into.push(&buf[..n as usize]);
                continue;
            }
            if n == 0 {
                self.open = false; // every write end is closed
                break;
            }
            match io::Error::last_os_error().kind() {
                io::ErrorKind::WouldBlock => break,
                io::ErrorKind::Interrupted => continue,
                kind => {
                    tracing::warn!("reading worker output failed: {kind}");
                    self.open = false;
                }
            }
        }
    }
}

struct Worker {
    child: Child,
    proto: OwnedWriteHalf,
    events: mpsc::Receiver<Event>,
    stdout: OutputPipe,
    stderr: OutputPipe,
    pid: u32,
    next_id: u64,
    reaped: bool,
}

impl Worker {
    async fn send(&mut self, msg: &ToWorker) -> io::Result<()> {
        self.write_frame(&protocol::encode_msg(msg)?).await
    }

    async fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.proto.write_all(frame).await?;
        self.proto.flush().await
    }

    /// SIGKILL the whole process group, then reap the leader. The group id
    /// is still held by the unreaped leader when we signal it, so it can't
    /// name anyone else's processes.
    async fn kill_and_reap(&mut self) -> String {
        if self.reaped {
            return "already reaped".into();
        }
        killpg(self.pid, libc::SIGKILL);
        let status = match self.child.wait().await {
            Ok(status) => describe_status(status),
            Err(e) => format!("unknown exit status ({e})"),
        };
        self.reaped = true;
        status
    }

    /// Whatever is sitting in the output pipes, as text (for diagnostics).
    fn drain_text(&mut self) -> (Captured, Captured) {
        let (mut out, mut err) = (CaptureBuf::default(), CaptureBuf::default());
        self.stdout.drain_now(&mut out);
        self.stderr.drain_now(&mut err);
        (out.finish(), err.finish())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !self.reaped {
            // The Child's kill_on_drop SIGKILLs the leader and tokio reaps it;
            // this takes the rest of the group with it.
            killpg(self.pid, libc::SIGKILL);
        }
    }
}

fn killpg(pgid: u32, sig: libc::c_int) {
    if unsafe { libc::killpg(pgid as libc::pid_t, sig) } != 0 {
        let e = io::Error::last_os_error();
        // ESRCH: the group is already empty, which is fine.
        if e.raw_os_error() != Some(libc::ESRCH) {
            tracing::error!(pgid, "killpg({sig}) failed: {e}");
        }
    }
}

fn describe_status(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(sig)) => format!("killed by signal {sig} ({})", signal_name(sig)),
        _ => format!("{status}"),
    }
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        libc::SIGFPE => "SIGFPE",
        libc::SIGILL => "SIGILL",
        _ => "other",
    }
}

/// Owns the protocol read half: decodes frames, logs worker diagnostics,
/// forwards messages. Ends after EOF or the first broken frame.
async fn reader_loop(mut proto: OwnedReadHalf, notebook: String, tx: mpsc::Sender<Event>) {
    loop {
        let event = match protocol::read_frame(&mut proto).await {
            Ok(None) => Event::Eof,
            // The worker exited with data we sent still unread.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => Event::Eof,
            Ok(Some((KIND_LOG, line))) => {
                let line = String::from_utf8_lossy(&line);
                tracing::info!(notebook, "worker: {}", line.trim_end());
                continue;
            }
            Ok(Some((KIND_MSG, bytes))) => match serde_json::from_slice(&bytes) {
                Ok(msg) => Event::Msg(msg),
                Err(e) => Event::Broken(format!("undecodable message: {e}")),
            },
            Ok(Some((kind, _))) => Event::Broken(format!("unknown frame kind {kind}")),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Event::Broken("the channel closed in the middle of a frame".into())
            }
            Err(e) => Event::Broken(format!("bad frame: {e}")),
        };
        let last = matches!(event, Event::Eof | Event::Broken(_));
        if tx.send(event).await.is_err() || last {
            return;
        }
    }
}

/// Bytes kept from one stream, up to [`MAX_CAPTURE_BYTES`].
#[derive(Default)]
struct CaptureBuf {
    bytes: Vec<u8>,
    dropped: u64,
}

impl CaptureBuf {
    fn push(&mut self, chunk: &[u8]) {
        let room = MAX_CAPTURE_BYTES.saturating_sub(self.bytes.len());
        let keep = room.min(chunk.len());
        self.bytes.extend_from_slice(&chunk[..keep]);
        self.dropped += (chunk.len() - keep) as u64;
    }

    fn finish(self) -> Captured {
        Captured {
            text: String::from_utf8_lossy(&self.bytes).into_owned(),
            truncated_bytes: self.dropped,
        }
    }
}

enum SlotState {
    /// `create` holds the lock while the worker starts.
    Starting,
    Live(Box<Worker>),
    Dead {
        reason: String,
    },
    /// Dropped, or failed to start. No longer in the map.
    Gone,
}

struct Slot {
    state: Arc<tokio::sync::Mutex<SlotState>>,
    /// While a cell is in flight, the way to ask its driving task to
    /// interrupt it. One `Notify` per cell, so a request that arrives as a
    /// cell finishes can't leak into the next one.
    running: Mutex<Option<Arc<Notify>>>,
}

impl Slot {
    fn new() -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(SlotState::Starting)),
            running: Mutex::new(None),
        }
    }
}

type Notebooks = Arc<Mutex<HashMap<String, Arc<Slot>>>>;

/// One `run` call's handle on its own cell, so dropping that call's future
/// cancels exactly that cell: skipped if still queued; if running,
/// interrupted with the same SIGINT → grace → SIGKILL escalation as a
/// deadline.
#[derive(Default)]
struct Ticket {
    cancelled: AtomicBool,
    /// `notify_one` stores a permit, so a cancel that lands between the
    /// "not cancelled" check and the cell loop's first poll isn't missed.
    cancel: Notify,
}

/// Cancels its ticket when dropped before [`CancelOnDrop::disarm`].
struct CancelOnDrop(Option<Arc<Ticket>>);

impl CancelOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(ticket) = self.0.take() else {
            return;
        };
        ticket.cancelled.store(true, Ordering::SeqCst);
        ticket.cancel.notify_one();
    }
}

/// A task's panic is a bug; re-raise it in the caller rather than turning
/// it into an error message.
fn join<T>(result: Result<T, tokio::task::JoinError>) -> T {
    match result {
        Ok(v) => v,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => panic!("an executor task was cancelled: {e}"),
    }
}

pub struct WorkerExecutor {
    config: Arc<WorkerConfig>,
    notebooks: Notebooks,
}

impl WorkerExecutor {
    pub fn new(config: WorkerConfig) -> Self {
        Self {
            config: Arc::new(config),
            notebooks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    fn slot(&self, notebook: &str) -> Option<Arc<Slot>> {
        self.notebooks.lock().unwrap().get(notebook).cloned()
    }

    /// The pid of the notebook's live worker, if it has one. Waits for an
    /// in-flight cell. For tests and diagnostics.
    pub async fn worker_pid(&self, notebook: &str) -> Option<u32> {
        let slot = self.slot(notebook)?;
        match &*slot.state.lock().await {
            SlotState::Live(w) => Some(w.pid),
            _ => None,
        }
    }

    /// Names of all notebooks (alive or dead), sorted.
    pub fn notebooks(&self) -> Vec<String> {
        let mut names: Vec<_> = self.notebooks.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }
}

async fn spawn_worker(config: &WorkerConfig, notebook: &str) -> Result<Worker, ExecError> {
    let spawn_err = |message: String| ExecError::Spawn {
        notebook: notebook.to_string(),
        message,
    };
    let io_err = |what: &str, e: io::Error| spawn_err(format!("{what}: {e}"));

    // Protocol: a socketpair; the worker gets its end as fd 0.
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()
        .map_err(|e| io_err("creating the protocol socketpair", e))?;
    ours.set_nonblocking(true)
        .map_err(|e| io_err("configuring the protocol socket", e))?;
    // Output: pipes whose read ends we keep; the worker's fds 1 and 2.
    let (out_w, out_r) = pipe::pipe().map_err(|e| io_err("creating the stdout pipe", e))?;
    let (err_w, err_r) = pipe::pipe().map_err(|e| io_err("creating the stderr pipe", e))?;
    let out_w = out_w
        .into_blocking_fd()
        .map_err(|e| io_err("configuring the stdout pipe", e))?;
    let err_w = err_w
        .into_blocking_fd()
        .map_err(|e| io_err("configuring the stderr pipe", e))?;

    let mut cmd = tokio::process::Command::new(&config.worker_bin);
    cmd.arg("worker")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(out_w))
        .stderr(Stdio::from(err_w))
        .kill_on_drop(true)
        .process_group(0);
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the closure runs between fork and exec and only makes
    // async-signal-safe calls (prctl, getppid) on the success path.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            // If the server died between fork and prctl, the death
            // signal will never come: we've already been reparented.
            if libc::getppid() != parent {
                return Err(io::Error::other("server exited before the worker started"));
            }
            Ok(())
        });
    }
    // The command (and with it our copies of the worker's ends) is
    // dropped on the spawner thread right after the fork, so the pipes
    // and socket see EOF when the worker's side closes.
    // Bounded too: a wedged fork must not hold the notebook forever. A child
    // that appears after we gave up is dropped, and so killed.
    let child = match tokio::time::timeout(config.startup_timeout, spawner::spawn(cmd)).await {
        Ok(spawned) => {
            spawned.map_err(|e| spawn_err(format!("{}: {e}", config.worker_bin.display())))?
        }
        Err(_) => {
            return Err(spawn_err(format!(
                "spawning did not complete within {:?}",
                config.startup_timeout
            )));
        }
    };
    let pid = child
        .id()
        .ok_or_else(|| spawn_err("worker exited before its pid was read".into()))?;
    let ours = tokio::net::UnixStream::from_std(ours)
        .map_err(|e| io_err("registering the protocol socket", e))?;
    let (read_half, write_half) = ours.into_split();
    let (tx, events) = mpsc::channel(16);
    tokio::spawn(reader_loop(read_half, notebook.to_string(), tx));
    let mut worker = Worker {
        child,
        proto: write_half,
        events,
        stdout: OutputPipe {
            rx: out_r,
            open: true,
        },
        stderr: OutputPipe {
            rx: err_r,
            open: true,
        },
        pid,
        next_id: 1,
        reaped: false,
    };

    let init = ToWorker::Init {
        notebook: notebook.to_string(),
        sandbox: config.sandbox,
    };
    let ready = async {
        worker.send(&init).await.map_err(|e| {
            // A worker that dies at once (bad binary, missing Python) can
            // close its end before init is written; that is the same
            // failure as EOF below, so say so.
            if matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) {
                format!("the worker exited during startup (sending init: {e})")
            } else {
                format!("sending init: {e}")
            }
        })?;
        match worker.events.recv().await {
            Some(Event::Msg(FromWorker::Ready {
                pid: reported,
                python,
            })) => {
                tracing::info!(
                    notebook,
                    pid,
                    sandbox = config.sandbox,
                    "worker ready (Python {})",
                    python.lines().next().unwrap_or("")
                );
                if reported != pid {
                    return Err(format!("worker reported pid {reported}, expected {pid}"));
                }
                Ok(())
            }
            Some(Event::Msg(FromWorker::Fatal { message })) => Err(message),
            Some(Event::Msg(other)) => Err(format!("unexpected message before ready: {other:?}")),
            Some(Event::Broken(e)) => Err(e),
            Some(Event::Eof) | None => Err("the worker exited during startup".into()),
        }
    };
    let failure = match tokio::time::timeout(config.startup_timeout, ready).await {
        Ok(Ok(())) => {
            // Anything printed while Python started is noise for the
            // server log, not output of the first cell.
            let (out, err) = worker.drain_text();
            for (name, text) in [("stdout", out), ("stderr", err)] {
                if !text.is_empty() {
                    tracing::warn!(notebook, "worker {name} during startup: {}", text.render());
                }
            }
            return Ok(worker);
        }
        Ok(Err(message)) => message,
        Err(_) => format!(
            "the worker did not become ready within {:?}",
            config.startup_timeout
        ),
    };
    let status = worker.kill_and_reap().await;
    let (out, err) = worker.drain_text();
    let mut message = format!("{failure} [{status}]");
    for (name, text) in [("stdout", out), ("stderr", err)] {
        if !text.is_empty() {
            message.push_str(&format!("\n--- worker {name} ---\n{}", text.render()));
        }
    }
    Err(spawn_err(message))
}

async fn create_on(
    notebooks: Notebooks,
    config: Arc<WorkerConfig>,
    notebook: String,
) -> Result<(), ExecError> {
    let (slot, mut guard) = {
        let mut map = notebooks.lock().unwrap();
        if map.contains_key(&notebook) {
            return Err(ExecError::AlreadyExists(notebook));
        }
        if map.len() >= config.max_workers {
            let mut existing: Vec<_> = map.keys().cloned().collect();
            existing.sort();
            return Err(ExecError::LimitReached {
                notebook,
                max: config.max_workers,
                existing,
            });
        }
        let slot = Arc::new(Slot::new());
        // Uncontended: nobody else can see the slot yet. Taking the lock
        // before publishing makes concurrent runs wait for startup.
        let guard = slot
            .state
            .clone()
            .try_lock_owned()
            .expect("a new slot's lock is free");
        map.insert(notebook.clone(), slot.clone());
        (slot, guard)
    };
    // Unpublishes the slot unless startup succeeds, even if it panics.
    let mut unpublish = Unpublish {
        notebooks: &notebooks,
        notebook: &notebook,
        slot: &slot,
        armed: true,
    };
    match spawn_worker(&config, &notebook).await {
        Ok(worker) => {
            *guard = SlotState::Live(Box::new(worker));
            unpublish.armed = false;
            Ok(())
        }
        Err(e) => {
            *guard = SlotState::Gone;
            Err(e)
        }
    }
}

/// Removes a half-created notebook from the map on drop, unless disarmed.
struct Unpublish<'a> {
    notebooks: &'a Notebooks,
    notebook: &'a str,
    slot: &'a Arc<Slot>,
    armed: bool,
}

impl Drop for Unpublish<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut map = self.notebooks.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(self.notebook)
            .is_some_and(|s| Arc::ptr_eq(s, self.slot))
        {
            map.remove(self.notebook);
        }
    }
}

/// If the worker died while idle, reap it and say why. A dead worker is
/// noticed through its protocol channel: the reader task queues EOF.
async fn idle_death(worker: &mut Worker) -> Option<String> {
    use tokio::sync::mpsc::error::TryRecvError;
    let what = match worker.events.try_recv() {
        Err(TryRecvError::Empty) => return None,
        Ok(Event::Eof) | Err(TryRecvError::Disconnected) => "exited while idle".to_string(),
        Ok(Event::Broken(e)) => format!("broke the protocol while idle ({e})"),
        Ok(Event::Msg(m)) => format!("sent an unexpected message while idle ({m:?})"),
    };
    let status = worker.kill_and_reap().await;
    Some(format!("its worker {what} [{status}]"))
}

/// `Ok(None)`: the caller cancelled before the cell started; nothing ran.
async fn run_on(
    slot: Arc<Slot>,
    config: Arc<WorkerConfig>,
    notebook: String,
    request: RunRequest,
    ticket: Arc<Ticket>,
) -> Result<Option<RunOutput>, ExecError> {
    let mut state = slot.state.clone().lock_owned().await;
    if ticket.cancelled.load(Ordering::SeqCst) {
        return Ok(None); // gave up while queued: don't run it, don't restart for it
    }

    let dead_reason = match &mut *state {
        SlotState::Live(worker) => idle_death(worker).await,
        SlotState::Dead { reason } => Some(reason.clone()),
        // Dropped, or its creation failed (or panicked), while we waited.
        SlotState::Gone | SlotState::Starting => return Err(ExecError::NoSuchNotebook(notebook)),
    };
    let restarted = match dead_reason {
        None => None,
        Some(reason) => {
            *state = SlotState::Dead {
                reason: reason.clone(),
            };
            tracing::warn!(notebook, "restarting dead notebook: {reason}");
            let worker = spawn_worker(&config, &notebook).await?;
            *state = SlotState::Live(Box::new(worker));
            Some(Restart { reason })
        }
    };
    let SlotState::Live(worker) = &mut *state else {
        unreachable!("state is Live after the match above");
    };

    let started = Instant::now();
    let result = drive_cell(worker, &slot, &ticket, request, &config).await;
    *slot.running.lock().unwrap() = None;

    let (outcome, stdout, stderr, svg) = match result {
        Ok(Some(r)) => r,
        // Cancelled between the restart and the send. A restart notice
        // would be lost with this result, so keep the notebook "dead"
        // for the next caller: nothing ran in the new worker yet.
        Ok(None) => {
            if let Some(Restart { reason }) = restarted {
                let status = worker.kill_and_reap().await;
                tracing::info!(notebook, "cancelled before running; worker {status}");
                *state = SlotState::Dead { reason };
            }
            return Ok(None);
        }
        // Nothing was sent; the worker is untouched.
        Err(DriveError::Request(message)) => return Err(ExecError::Request(message)),
        Err(DriveError::Worker(message)) => {
            let status = worker.kill_and_reap().await;
            *state = SlotState::Dead {
                reason: format!("its worker failed: {message} [{status}]"),
            };
            return Err(ExecError::WorkerFailed { notebook, message });
        }
    };
    if let Some(reason) = death_reason(&outcome) {
        *state = SlotState::Dead { reason };
    }
    Ok(Some(RunOutput {
        outcome,
        stdout,
        stderr,
        svg,
        restarted,
        elapsed: started.elapsed(),
    }))
}

fn death_reason(outcome: &Outcome) -> Option<String> {
    match outcome {
        Outcome::Killed { cause, grace } => Some(format!(
            "its worker was killed (SIGKILL) after {} and the cell ignored SIGINT for {}s",
            cause.describe(),
            grace.as_secs_f64()
        )),
        Outcome::Crashed { status } => Some(format!("its worker exited unexpectedly ({status})")),
        _ => None,
    }
}

type CellParts = (Outcome, Captured, Captured, Option<String>);

enum DriveError {
    /// The request couldn't be encoded; nothing was sent.
    Request(String),
    /// The worker misbehaved; the caller kills it.
    Worker(String),
}

/// One wakeup of the cell loop.
enum Step {
    Event(Option<Event>),
    Stdout(io::Result<usize>),
    Stderr(io::Result<usize>),
    Interrupt(InterruptCause),
    GraceOver,
}

/// Send one cell and collect its output until `Done`, enforcing the
/// deadline and serving interrupt/cancel requests. `Ok(None)`: cancelled
/// before sending.
async fn drive_cell(
    worker: &mut Worker,
    slot: &Slot,
    ticket: &Ticket,
    request: RunRequest,
    config: &WorkerConfig,
) -> Result<Option<CellParts>, DriveError> {
    let id = worker.next_id;
    let timeout = request.timeout;
    let frame = protocol::encode_msg(&ToWorker::Run {
        id,
        code: request.code,
        globals: request.globals,
    })
    .map_err(|e| DriveError::Request(e.to_string()))?;
    if ticket.cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    worker.next_id += 1;
    let interrupt = Arc::new(Notify::new());
    *slot.running.lock().unwrap() = Some(interrupt.clone());
    let mut stdout = CaptureBuf::default();
    let mut stderr = CaptureBuf::default();

    // Only this function signals the worker, and only before it reaps it.
    let pid = worker.pid;
    let mut interrupted: Option<InterruptCause> = None;
    let mut grace_deadline: Option<tokio::time::Instant> = None;
    let mut sigint = |cause: InterruptCause, grace_deadline: &mut Option<tokio::time::Instant>| {
        if grace_deadline.is_some() {
            return; // already interrupting; the grace period runs
        }
        tracing::warn!(
            pid,
            cell = id,
            "interrupting the cell: {}",
            cause.describe()
        );
        if let Err(e) = crate::worker::signals::interrupt(pid, id) {
            tracing::warn!(pid, "sending SIGINT failed: {e}");
        }
        interrupted.get_or_insert(cause);
        *grace_deadline = Some(tokio::time::Instant::now() + config.interrupt_grace);
    };

    if let Err(e) = worker.write_frame(&frame).await {
        // The worker died before taking the cell (between the idle check
        // and now). The reader has, or will have, EOF; report it as a crash.
        tracing::warn!(pid, "sending the cell failed: {e}");
        *slot.running.lock().unwrap() = None;
        let status = worker.kill_and_reap().await;
        worker.stdout.drain_now(&mut stdout);
        worker.stderr.drain_now(&mut stderr);
        let outcome = Outcome::Crashed { status };
        return Ok(Some((outcome, stdout.finish(), stderr.finish(), None)));
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let mut out_buf = vec![0u8; 64 * 1024];
    let mut err_buf = vec![0u8; 64 * 1024];

    loop {
        // Biased: a finished cell wins over a simultaneous interrupt, and
        // timers and requests are never starved by a cell flooding output.
        let step = tokio::select! {
            biased;
            ev = worker.events.recv() => Step::Event(ev),
            _ = tokio::time::sleep_until(grace_deadline.unwrap_or(deadline)), if grace_deadline.is_some() => Step::GraceOver,
            _ = tokio::time::sleep_until(deadline), if grace_deadline.is_none() => Step::Interrupt(InterruptCause::Deadline(timeout)),
            _ = interrupt.notified() => Step::Interrupt(InterruptCause::Request),
            _ = ticket.cancel.notified() => Step::Interrupt(InterruptCause::Cancelled),
            // read() is cancel-safe: if another branch wins, nothing was read.
            n = worker.stdout.rx.read(&mut out_buf), if worker.stdout.open => Step::Stdout(n),
            n = worker.stderr.rx.read(&mut err_buf), if worker.stderr.open => Step::Stderr(n),
        };
        match step {
            Step::Stdout(Ok(0)) => worker.stdout.open = false,
            Step::Stdout(Ok(n)) => stdout.push(&out_buf[..n]),
            Step::Stderr(Ok(0)) => worker.stderr.open = false,
            Step::Stderr(Ok(n)) => stderr.push(&err_buf[..n]),
            Step::Stdout(Err(e)) | Step::Stderr(Err(e)) => {
                return Err(DriveError::Worker(format!(
                    "reading the worker's output: {e}"
                )));
            }
            Step::Interrupt(cause) => sigint(cause, &mut grace_deadline),
            Step::GraceOver => {
                tracing::warn!(
                    pid,
                    "cell ignored SIGINT for {:?}; killing its process group",
                    config.interrupt_grace
                );
                *slot.running.lock().unwrap() = None;
                let status = worker.kill_and_reap().await;
                tracing::warn!(pid, "worker {status}");
                worker.stdout.drain_now(&mut stdout);
                worker.stderr.drain_now(&mut stderr);
                let outcome = Outcome::Killed {
                    cause: interrupted.expect("the grace period follows an interrupt"),
                    grace: config.interrupt_grace,
                };
                return Ok(Some((outcome, stdout.finish(), stderr.finish(), None)));
            }
            Step::Event(Some(Event::Msg(FromWorker::Done { id: done, result }))) if done == id => {
                *slot.running.lock().unwrap() = None;
                // The worker flushed before sending Done: what's left in the
                // pipes is the rest of this cell's output.
                worker.stdout.drain_now(&mut stdout);
                worker.stderr.drain_now(&mut stderr);
                let svg = result.svg.clone();
                let outcome = cell_outcome(result, interrupted);
                let svg = if outcome.is_ok() { svg } else { None };
                return Ok(Some((outcome, stdout.finish(), stderr.finish(), svg)));
            }
            Step::Event(Some(Event::Msg(FromWorker::Fatal { message }))) => {
                return Err(DriveError::Worker(format!(
                    "it reported a fatal error: {message}"
                )));
            }
            Step::Event(Some(Event::Msg(other))) => {
                return Err(DriveError::Worker(format!(
                    "unexpected message during cell {id}: {other:?}"
                )));
            }
            Step::Event(Some(Event::Broken(e))) => return Err(DriveError::Worker(e)),
            Step::Event(Some(Event::Eof) | None) => {
                *slot.running.lock().unwrap() = None;
                let status = worker.kill_and_reap().await;
                // Everything the worker wrote before dying is in our pipes.
                worker.stdout.drain_now(&mut stdout);
                worker.stderr.drain_now(&mut stderr);
                let outcome = Outcome::Crashed { status };
                return Ok(Some((outcome, stdout.finish(), stderr.finish(), None)));
            }
        }
    }
}

/// An interrupted cell counts as interrupted even if it swallowed the
/// KeyboardInterrupt and returned, or raised something else instead.
fn cell_outcome(result: CellResult, interrupted: Option<InterruptCause>) -> Outcome {
    match (result.error, interrupted) {
        (error, Some(cause)) => Outcome::Interrupted {
            cause,
            traceback: error.map(|e| e.traceback),
        },
        (Some(e), None) => Outcome::Error {
            traceback: e.traceback,
        },
        (None, None) => Outcome::Ok,
    }
}

impl Executor for WorkerExecutor {
    fn sandboxed(&self) -> bool {
        self.config.sandbox
    }

    fn create<'a>(&'a self, notebook: &'a str) -> BoxFuture<'a, Result<(), ExecError>> {
        // In a task, so a caller that gives up mid-startup can't strand the
        // notebook half-created; it finishes (or cleans up) on its own.
        let task = tokio::spawn(create_on(
            self.notebooks.clone(),
            self.config.clone(),
            notebook.to_string(),
        ));
        Box::pin(async move { join(task.await) })
    }

    fn run<'a>(
        &'a self,
        notebook: &'a str,
        request: RunRequest,
    ) -> BoxFuture<'a, Result<RunOutput, ExecError>> {
        Box::pin(async move {
            // Before anything can be restarted on this request's behalf.
            let limit = protocol::MAX_FRAME - 64 * 1024; // room for the envelope
            if request.code.len() > limit {
                return Err(ExecError::Request(format!(
                    "code is {} bytes; the limit is {limit} bytes",
                    request.code.len()
                )));
            }
            if request.globals.contains_key("__builtins__") {
                return Err(ExecError::Request(
                    "a global named __builtins__ would replace the notebook's builtins".into(),
                ));
            }
            let slot = self
                .slot(notebook)
                .ok_or_else(|| ExecError::NoSuchNotebook(notebook.to_string()))?;
            let ticket = Arc::new(Ticket::default());
            // The cell runs in its own task so the worker's protocol state
            // never depends on this future being polled to completion.
            let task = tokio::spawn(run_on(
                slot,
                self.config.clone(),
                notebook.to_string(),
                request,
                ticket.clone(),
            ));
            let guard = CancelOnDrop(Some(ticket));
            let result = join(task.await);
            guard.disarm();
            match result? {
                Some(output) => Ok(output),
                None => unreachable!("only a dropped caller cancels its ticket"),
            }
        })
    }

    fn interrupt(&self, notebook: &str) -> Result<bool, ExecError> {
        let slot = self
            .slot(notebook)
            .ok_or_else(|| ExecError::NoSuchNotebook(notebook.to_string()))?;
        // The cell's own task sends the signal (and escalates); see the
        // module docs for why nothing else signals a worker.
        match &*slot.running.lock().unwrap() {
            Some(cell) => {
                cell.notify_one();
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn drop_notebook<'a>(&'a self, notebook: &'a str) -> BoxFuture<'a, Result<bool, ExecError>> {
        Box::pin(async move {
            let Some(slot) = self.notebooks.lock().unwrap().remove(notebook) else {
                return Ok(false);
            };
            let mut state = slot.state.lock().await;
            if let SlotState::Live(worker) = &mut *state {
                let status = worker.kill_and_reap().await;
                tracing::info!(notebook, "dropped notebook; worker {status}");
            }
            *state = SlotState::Gone;
            Ok(true)
        })
    }
}
