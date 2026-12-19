//! [`WorkerExecutor`]: one `scry-mcp worker` process per notebook.
//!
//! Channels: the worker's fd 0 is one end of a socketpair carrying protocol
//! frames; its fds 1 and 2 are pipes whose read ends this process owns, so
//! cell output never mixes with the protocol and survives the worker's death.
//! When `Done` arrives the worker has already flushed, so what is buffered in
//! the pipes at that moment is the rest of the cell's output. Draining takes
//! exactly that (a `FIONREAD` snapshot) and stops: output from threads or
//! un-awaited subprocesses that keep writing after the cell returns lands in
//! the next cell's output, and can't keep a drain going forever.
//!
//! One state machine drives a cell from the first byte of its `Run` frame to
//! `Done`: delivery, execution and the deadline, `interrupt()`, cancellation,
//! worker exit and output all live in one `select!`. A frame that was only
//! partly written when its cell was abandoned is never followed by another:
//! the worker is killed and the notebook marked dead.
//!
//! Worker exit is observed through a pidfd, not through protocol EOF: a
//! process the cell forked inherits the socket (CLOEXEC only covers exec)
//! and can hold it open after the worker is gone. The pidfd turns readable
//! when the worker exits but doesn't reap it, which keeps the invariant
//! below: observe the exit → SIGKILL the original process group → reap.
//!
//! Signals: only the task driving a cell ever signals its worker, and it
//! clears its own record of the cell before reaping. `interrupt()` and a
//! dropped `run()` future just notify that task, so nothing can signal a pid
//! after it has been reaped and reused.
//!
//! Process hygiene:
//! - Each worker leads its own process group, so when we kill a worker the
//!   SIGKILL to the group also takes down anything the cell started (ffmpeg,
//!   subprocesses). The leader is also SIGKILLed directly (through its
//!   pidfd), since unrestricted code can move it to another group.
//! - **Process groups are not containment.** A descendant that calls
//!   `setsid()`/`setpgid()` (daemons, `start_new_session=True`) leaves the
//!   group and survives the kill. Containing a whole process tree needs a
//!   cgroup, which scry doesn't set up.
//! - `PR_SET_PDEATHSIG(SIGKILL)` (set in `pre_exec`, then `getppid()` checked
//!   to close the race with a parent that already died) kills workers with
//!   the server. It covers the worker only: subprocesses a cell started
//!   outlive a server that dies abruptly. Forks happen on a dedicated thread;
//!   see [`super::spawner`].
//! - Workers are only reaped after the leader and its group are SIGKILLed,
//!   so neither the pid nor the pgid can be reused by an unrelated process
//!   while we still signal them. Reaping is bounded ([`REAP_TIMEOUT`]); a
//!   worker stuck in the kernel past that is left to tokio's orphan reaper
//!   and never signalled again. Dropped workers are killed and reaped by
//!   tokio's `kill_on_drop`.

use super::protocol::{self, CellResult, FromWorker, KIND_LOG, KIND_MSG, ToWorker};
use super::spawner;
use super::{
    Captured, DisplayItem, ExecError, Executor, InterruptCause, NotebookSpec, Outcome, Restart,
    RunOutput, RunRequest, ShutdownReport,
};
use futures_core::future::BoxFuture;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::unix::pipe;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::Child;
use tokio::sync::{Notify, mpsc, watch};

/// Per-stream output kept for one cell. More is counted and dropped.
pub const MAX_CAPTURE_BYTES: usize = 1 << 20;

/// Per-stream output kept from a worker's startup, for the log or the
/// startup error.
const STARTUP_DIAG_BYTES: usize = 64 << 10;

/// How long reaping may take after SIGKILL. Only a task stuck in the
/// kernel (uninterruptible sleep) takes longer.
pub const REAP_TIMEOUT: Duration = Duration::from_secs(10);

/// After the protocol channel closes, how long the worker gets to finish
/// exiting before it is killed, so its own exit status is what we report.
/// (Python closes the socket during finalization, before it exits.)
const EXIT_AFTER_EOF: Duration = Duration::from_secs(1);

/// errno the `pre_exec` hook returns when the server died before the worker
/// could set `PR_SET_PDEATHSIG`. A constant, so the hook needn't allocate.
const ERRNO_PARENT_GONE: i32 = libc::EOWNERDEAD;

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
    /// Read what is buffered in the pipe right now, and no more: the byte
    /// count is snapshotted first (`FIONREAD`), so a writer that keeps the
    /// pipe full can't keep this going. Never waits.
    ///
    /// Raw `read(2)` on purpose: tokio's `try_read` answers WouldBlock
    /// whenever the reactor hasn't *yet* seen the pipe become readable,
    /// which would drop output that is already there.
    fn drain_buffered(&mut self, into: &mut CaptureBuf) {
        if !self.open {
            return;
        }
        let fd = self.rx.as_raw_fd();
        let mut avail: libc::c_int = 0;
        if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut avail) } != 0 {
            let e = io::Error::last_os_error();
            tracing::warn!("FIONREAD on a worker output pipe failed: {e}");
            self.open = false;
            return;
        }
        let mut left = usize::try_from(avail).unwrap_or(0);
        let mut buf = [0u8; 16 * 1024];
        while left > 0 {
            let want = left.min(buf.len());
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), want) };
            if n > 0 {
                into.push(&buf[..n as usize]);
                left -= n as usize;
                continue;
            }
            if n == 0 {
                self.open = false; // every write end is closed
                break;
            }
            match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => break,
                kind => {
                    tracing::warn!("reading worker output failed: {kind}");
                    self.open = false;
                    break;
                }
            }
        }
    }
}

fn pidfd_open(pid: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

fn pidfd_send_signal(pidfd: &OwnedFd, sig: libc::c_int) -> io::Result<()> {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Worker {
    child: Child,
    /// The leader's pidfd: readable once it exits, before it is reaped.
    exit: AsyncFd<OwnedFd>,
    proto: OwnedWriteHalf,
    events: mpsc::Receiver<Event>,
    /// The protocol reader task. Aborted when the worker is killed: a fork
    /// child can keep the socket open, so it might never see EOF.
    reader: tokio::task::JoinHandle<()>,
    stdout: OutputPipe,
    stderr: OutputPipe,
    pid: u32,
    next_id: u64,
    /// Reaped, or handed to tokio's orphan reaper: either way no longer
    /// ours to signal.
    reaped: bool,
}

impl Worker {
    /// Whether the leader has exited, without waiting or reaping.
    fn exited(&self) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.exit.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            match unsafe { libc::poll(&mut pfd, 1, 0) } {
                0 => return Ok(false),
                n if n > 0 => return Ok(pfd.revents & libc::POLLIN != 0),
                _ => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// SIGKILL the leader (directly: it may have left its group) and its
    /// original process group (what the cell started), then reap the leader.
    /// Both signals go out while the leader is unreaped, so neither its pid
    /// nor the pgid can name anyone else's processes.
    async fn kill_and_reap(&mut self) -> String {
        if self.reaped {
            return "already reaped".into();
        }
        if let Err(e) = pidfd_send_signal(self.exit.get_ref(), libc::SIGKILL)
            && e.raw_os_error() != Some(libc::ESRCH)
        {
            tracing::error!(pid = self.pid, "SIGKILL to the worker failed: {e}");
        }
        killpg(self.pid, libc::SIGKILL);
        self.reader.abort();
        let status = match tokio::time::timeout(REAP_TIMEOUT, self.child.wait()).await {
            Ok(Ok(status)) => describe_status(status),
            Ok(Err(e)) => format!("unknown exit status ({e})"),
            Err(_) => {
                tracing::error!(
                    pid = self.pid,
                    "worker did not exit within {REAP_TIMEOUT:?} of SIGKILL; leaving it to \
                     the runtime's orphan reaper"
                );
                format!("did not exit within {REAP_TIMEOUT:?} of SIGKILL")
            }
        };
        self.reaped = true;
        status
    }

    /// Wait (bounded) for the leader to exit on its own: after the channel
    /// closes, so the status we report is its own rather than our SIGKILL.
    async fn await_exit(&self, within: Duration) {
        let _ = tokio::time::timeout(within, self.exit.readable()).await;
    }

    /// Kill and reap, then take what's buffered in the output pipes.
    async fn kill_and_drain(&mut self, out: &mut CaptureBuf, err: &mut CaptureBuf) -> String {
        let status = self.kill_and_reap().await;
        self.stdout.drain_buffered(out);
        self.stderr.drain_buffered(err);
        status
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.reader.abort();
        if !self.reaped {
            // The Child's kill_on_drop SIGKILLs the leader and tokio reaps
            // it; this takes the rest of the group with it.
            let _ = pidfd_send_signal(self.exit.get_ref(), libc::SIGKILL);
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

/// Bytes kept from one stream, up to a limit ([`MAX_CAPTURE_BYTES`] for a
/// cell); the rest is counted.
struct CaptureBuf {
    bytes: Vec<u8>,
    dropped: u64,
    limit: usize,
}

impl Default for CaptureBuf {
    fn default() -> Self {
        Self::with_limit(MAX_CAPTURE_BYTES)
    }
}

impl CaptureBuf {
    fn with_limit(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            dropped: 0,
            limit,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let room = self.limit.saturating_sub(self.bytes.len());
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
    /// How the notebook's namespace is set up, for every worker it gets.
    spec: Arc<NotebookSpec>,
    state: Arc<tokio::sync::Mutex<SlotState>>,
    /// While a cell is in flight, the way to ask its driving task to
    /// interrupt it. One `Notify` per cell, so a request that arrives as a
    /// cell finishes can't leak into the next one.
    running: Mutex<Option<Arc<Notify>>>,
    /// Being dropped (or shut down): queued calls must not start. The slot
    /// stays in the registry, holding its name and its place under the cap,
    /// until its worker is reaped.
    closing: AtomicBool,
    /// Set once teardown is complete.
    gone: watch::Sender<bool>,
}

impl Slot {
    fn new(spec: Arc<NotebookSpec>) -> Self {
        Self {
            spec,
            state: Arc::new(tokio::sync::Mutex::new(SlotState::Starting)),
            running: Mutex::new(None),
            closing: AtomicBool::new(false),
            gone: watch::Sender::new(false),
        }
    }
}

#[derive(Default)]
struct Registry {
    slots: HashMap<String, Arc<Slot>>,
    /// Set by `shutdown()`: nothing new is created or run.
    closing: bool,
}

impl Registry {
    /// Remove `name` if it still maps to this `slot`.
    fn release(&mut self, name: &str, slot: &Arc<Slot>) {
        if self.slots.get(name).is_some_and(|s| Arc::ptr_eq(s, slot)) {
            self.slots.remove(name);
        }
    }
}

type Notebooks = Arc<Mutex<Registry>>;

/// Counts the executor's detached tasks (creates, runs, teardowns), so
/// `shutdown()` can wait for them.
#[derive(Default)]
struct Tasks {
    count: AtomicUsize,
    idle: Notify,
}

struct TaskGuard(Arc<Tasks>);

impl Tasks {
    fn enter(self: &Arc<Self>) -> TaskGuard {
        self.count.fetch_add(1, Ordering::SeqCst);
        TaskGuard(self.clone())
    }

    async fn idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// `None` until `shutdown()`; then the instant by which running cells must
/// be killed if they haven't stopped.
type ShutdownRx = watch::Receiver<Option<tokio::time::Instant>>;

/// Resolves once `shutdown()` has been called, with its kill-by instant.
/// (Never, if the executor is dropped without it: dropping kills workers
/// anyway.)
async fn shutting_down(rx: &mut ShutdownRx) -> tokio::time::Instant {
    loop {
        if let Some(kill_by) = *rx.borrow_and_update() {
            return kill_by;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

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
    tasks: Arc<Tasks>,
    shutdown: watch::Sender<Option<tokio::time::Instant>>,
}

impl WorkerExecutor {
    pub fn new(config: WorkerConfig) -> Self {
        Self {
            config: Arc::new(config),
            notebooks: Arc::new(Mutex::new(Registry::default())),
            tasks: Arc::new(Tasks::default()),
            shutdown: watch::Sender::new(None),
        }
    }

    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    fn slot(&self, notebook: &str) -> Option<Arc<Slot>> {
        self.notebooks.lock().unwrap().slots.get(notebook).cloned()
    }

    /// The notebook's slot, if it can take a call.
    fn usable_slot(&self, notebook: &str) -> Result<Arc<Slot>, ExecError> {
        let reg = self.notebooks.lock().unwrap();
        if reg.closing {
            return Err(ExecError::ShuttingDown);
        }
        let slot = reg
            .slots
            .get(notebook)
            .cloned()
            .ok_or_else(|| ExecError::NoSuchNotebook(notebook.to_string()))?;
        if slot.closing.load(Ordering::SeqCst) {
            return Err(ExecError::Closing(notebook.to_string()));
        }
        Ok(slot)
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

    /// Names of all notebooks holding a worker slot (alive, dead, or
    /// closing), sorted.
    pub fn notebooks(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .notebooks
            .lock()
            .unwrap()
            .slots
            .keys()
            .cloned()
            .collect();
        names.sort();
        names
    }
}

/// Kill a dropped notebook's worker, then release its name and slot.
async fn teardown(notebooks: Notebooks, notebook: String, slot: Arc<Slot>) {
    // Waits for the in-flight cell; queued calls get the lock first (it is
    // fair) and leave at once, since the slot is closing.
    let mut state = slot.state.lock().await;
    if let SlotState::Live(worker) = &mut *state {
        let status = worker.kill_and_reap().await;
        tracing::info!(notebook, "dropped notebook; worker {status}");
    }
    *state = SlotState::Gone;
    drop(state);
    notebooks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .release(&notebook, &slot);
    slot.gone.send_replace(true);
}

/// Refuse unrestricted imports under the sandbox: choosing a loadout must
/// never quietly turn the sandbox off.
fn check_spec(config: &WorkerConfig, spec: &NotebookSpec) -> Result<(), String> {
    if config.sandbox && spec.allow.is_none() {
        return Err(crate::loadout::open_refusal(&spec.loadout));
    }
    Ok(())
}

async fn spawn_worker(
    config: &WorkerConfig,
    notebook: &str,
    spec: &NotebookSpec,
    shutdown: &mut ShutdownRx,
) -> Result<Worker, ExecError> {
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

    check_spec(config, spec).map_err(spawn_err)?;
    let mut cmd = tokio::process::Command::new(&config.worker_bin);
    cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
    cmd.arg("worker")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(out_w))
        .stderr(Stdio::from(err_w))
        .kill_on_drop(true)
        .process_group(0);
    let parent = std::process::id() as libc::pid_t;
    let rlimits = spec.rlimits;
    // SAFETY: the closure runs between fork and exec and only makes
    // async-signal-safe calls (prctl, getppid, setrlimit), and allocates
    // nothing on any path: errors are raw errnos, explained in the parent.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            // If the server died between fork and prctl, the death
            // signal will never come: we've already been reparented.
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(ERRNO_PARENT_GONE));
            }
            for (resource, limit) in [
                (libc::RLIMIT_AS, rlimits.address_space_bytes),
                (libc::RLIMIT_CPU, rlimits.cpu_seconds),
            ] {
                if let Some(limit) = limit {
                    let rl = libc::rlimit {
                        rlim_cur: limit as libc::rlim_t,
                        rlim_max: limit as libc::rlim_t,
                    };
                    if libc::setrlimit(resource, &rl) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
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
        Ok(Ok(child)) => child,
        Ok(Err(e)) if e.raw_os_error() == Some(ERRNO_PARENT_GONE) => {
            return Err(spawn_err(
                "the server exited before the worker could set its parent-death signal".into(),
            ));
        }
        Ok(Err(e)) => return Err(spawn_err(format!("{}: {e}", config.worker_bin.display()))),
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
    // Still our unreaped child (nothing waits on it yet), so the pid can't
    // have been reused.
    let exit = pidfd_open(pid)
        // SAFETY: the OwnedFd is moved into the AsyncFd, which keeps it
        // open (and unreplaced) for as long as it is registered.
        .and_then(|fd| {
            unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                .map_err(io::Error::from)
        })
        .map_err(|e| io_err("opening a pidfd for the worker", e))?;
    let ours = tokio::net::UnixStream::from_std(ours)
        .map_err(|e| io_err("registering the protocol socket", e))?;
    let (read_half, write_half) = ours.into_split();
    let (tx, events) = mpsc::channel(16);
    let reader = tokio::spawn(reader_loop(read_half, notebook.to_string(), tx));
    let mut worker = Worker {
        child,
        exit,
        proto: write_half,
        events,
        reader,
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

    let init = protocol::encode_msg(&ToWorker::Init {
        notebook: notebook.to_string(),
        sandbox: config.sandbox,
        loadout: spec.loadout.clone(),
        preload: spec.preload.clone(),
        allow: spec.allow.clone(),
        prelude: spec.prelude.clone(),
    })
    .map_err(|e| io_err("encoding init", e))?;
    // What Python prints while it starts (site hooks, warnings) is drained
    // as we wait, so it can't fill a pipe and block the worker before it
    // says it's ready. Kept, bounded, for the log or the error.
    let mut out = CaptureBuf::with_limit(STARTUP_DIAG_BYTES);
    let mut err = CaptureBuf::with_limit(STARTUP_DIAG_BYTES);
    let failure = match tokio::time::timeout(
        config.startup_timeout,
        await_ready(
            &mut worker,
            &init,
            &mut out,
            &mut err,
            config,
            notebook,
            shutdown,
        ),
    )
    .await
    {
        Ok(Ok(())) => {
            worker.stdout.drain_buffered(&mut out);
            worker.stderr.drain_buffered(&mut err);
            // Startup noise is for the server log, not the first cell.
            for (name, text) in [("stdout", out.finish()), ("stderr", err.finish())] {
                if !text.is_empty() {
                    tracing::warn!(notebook, "worker {name} during startup: {}", text.render());
                }
            }
            return Ok(worker);
        }
        Ok(Err(StartupError::Shutdown)) => {
            let status = worker.kill_and_reap().await;
            tracing::info!(
                notebook,
                "abandoned a starting worker for shutdown; {status}"
            );
            return Err(ExecError::ShuttingDown);
        }
        Ok(Err(StartupError::Failed(message))) => message,
        Err(_) => format!(
            "the worker did not become ready within {:?}",
            config.startup_timeout
        ),
    };
    let status = worker.kill_and_drain(&mut out, &mut err).await;
    let mut message = format!("{failure} [{status}]");
    for (name, text) in [("stdout", out.finish()), ("stderr", err.finish())] {
        if !text.is_empty() {
            message.push_str(&format!("\n--- worker {name} ---\n{}", text.render()));
        }
    }
    Err(spawn_err(message))
}

enum StartupError {
    Failed(String),
    Shutdown,
}

impl From<String> for StartupError {
    fn from(message: String) -> Self {
        StartupError::Failed(message)
    }
}

impl From<&str> for StartupError {
    fn from(message: &str) -> Self {
        StartupError::Failed(message.to_string())
    }
}

/// One wakeup of the startup loop.
enum Boot {
    Shutdown,
    Event(Option<Event>),
    Exited(io::Result<()>),
    Sent(io::Result<usize>),
    Stdout(io::Result<usize>),
    Stderr(io::Result<usize>),
}

/// Send `init` and wait for `Ready`, draining both output pipes meanwhile.
async fn await_ready(
    worker: &mut Worker,
    init: &[u8],
    out: &mut CaptureBuf,
    err: &mut CaptureBuf,
    config: &WorkerConfig,
    notebook: &str,
    shutdown: &mut ShutdownRx,
) -> Result<(), StartupError> {
    let mut sent = 0;
    let mut out_buf = vec![0u8; 16 * 1024];
    let mut err_buf = vec![0u8; 16 * 1024];
    loop {
        let step = tokio::select! {
            biased;
            _ = shutting_down(shutdown) => Boot::Shutdown,
            ev = worker.events.recv() => Boot::Event(ev),
            r = worker.exit.readable() => Boot::Exited(r.map(drop)),
            // write() is cancel-safe: if another branch wins, nothing was written.
            n = worker.proto.write(&init[sent..]), if sent < init.len() => Boot::Sent(n),
            n = worker.stdout.rx.read(&mut out_buf), if worker.stdout.open => Boot::Stdout(n),
            n = worker.stderr.rx.read(&mut err_buf), if worker.stderr.open => Boot::Stderr(n),
        };
        match step {
            Boot::Shutdown => return Err(StartupError::Shutdown),
            Boot::Sent(Ok(0)) => return Err("the protocol socket accepted no bytes".into()),
            Boot::Sent(Ok(n)) => sent += n,
            Boot::Sent(Err(e)) => {
                // A worker that dies at once (bad binary, missing Python)
                // can close its end before init is written; that is the
                // same failure as an exit, so say so.
                return Err(StartupError::Failed(
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) {
                        format!("the worker exited during startup (sending init: {e})")
                    } else {
                        format!("sending init: {e}")
                    },
                ));
            }
            Boot::Stdout(Ok(0)) => worker.stdout.open = false,
            Boot::Stdout(Ok(n)) => out.push(&out_buf[..n]),
            Boot::Stderr(Ok(0)) => worker.stderr.open = false,
            Boot::Stderr(Ok(n)) => err.push(&err_buf[..n]),
            Boot::Stdout(Err(e)) | Boot::Stderr(Err(e)) => {
                return Err(format!("reading the worker's output: {e}").into());
            }
            Boot::Exited(Ok(())) => return Err("the worker exited during startup".into()),
            Boot::Exited(Err(e)) => {
                return Err(format!("watching the worker process: {e}").into());
            }
            Boot::Event(Some(Event::Msg(FromWorker::Ready {
                pid: reported,
                python,
            }))) => {
                tracing::info!(
                    notebook,
                    pid = worker.pid,
                    sandbox = config.sandbox,
                    "worker ready (Python {})",
                    python.lines().next().unwrap_or("")
                );
                if reported != worker.pid {
                    return Err(
                        format!("worker reported pid {reported}, expected {}", worker.pid).into(),
                    );
                }
                return Ok(());
            }
            Boot::Event(Some(Event::Msg(FromWorker::Fatal { message }))) => {
                return Err(message.into());
            }
            Boot::Event(Some(Event::Msg(other))) => {
                return Err(format!("unexpected message before ready: {other:?}").into());
            }
            Boot::Event(Some(Event::Broken(e))) => return Err(e.into()),
            Boot::Event(Some(Event::Eof) | None) => {
                worker.await_exit(EXIT_AFTER_EOF).await;
                return Err("the worker exited during startup".into());
            }
        }
    }
}

async fn create_on(
    notebooks: Notebooks,
    config: Arc<WorkerConfig>,
    notebook: String,
    spec: Arc<NotebookSpec>,
    mut shutdown: ShutdownRx,
) -> Result<(), ExecError> {
    check_spec(&config, &spec).map_err(ExecError::Request)?;
    let (slot, mut guard) = {
        let mut reg = notebooks.lock().unwrap();
        if reg.closing {
            return Err(ExecError::ShuttingDown);
        }
        if let Some(existing) = reg.slots.get(&notebook) {
            return Err(if existing.closing.load(Ordering::SeqCst) {
                ExecError::Closing(notebook)
            } else {
                ExecError::AlreadyExists(notebook)
            });
        }
        if reg.slots.len() >= config.max_workers {
            let mut existing: Vec<_> = reg.slots.keys().cloned().collect();
            existing.sort();
            return Err(ExecError::LimitReached {
                notebook,
                max: config.max_workers,
                existing,
            });
        }
        let slot = Arc::new(Slot::new(spec.clone()));
        // Uncontended: nobody else can see the slot yet. Taking the lock
        // before publishing makes concurrent runs wait for startup.
        let guard = slot
            .state
            .clone()
            .try_lock_owned()
            .expect("a new slot's lock is free");
        reg.slots.insert(notebook.clone(), slot.clone());
        (slot, guard)
    };
    // Unpublishes the slot unless startup succeeds, even if it panics.
    let mut unpublish = Unpublish {
        notebooks: &notebooks,
        notebook: &notebook,
        slot: &slot,
        armed: true,
    };
    match spawn_worker(&config, &notebook, &spec, &mut shutdown).await {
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
        self.notebooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(self.notebook, self.slot);
        self.slot.gone.send_replace(true);
    }
}

/// If the worker died while idle, reap it and say why. Exit is seen through
/// the pidfd (a fork child can hold the protocol socket open, so EOF may
/// never come); a broken or chatty channel through the reader task.
async fn idle_death(worker: &mut Worker) -> Option<String> {
    use tokio::sync::mpsc::error::TryRecvError;
    let what = match worker.events.try_recv() {
        Err(TryRecvError::Empty) => match worker.exited() {
            Ok(false) => return None,
            Ok(true) => "exited while idle".to_string(),
            Err(e) => format!("could not be watched ({e})"),
        },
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
    mut shutdown: ShutdownRx,
) -> Result<Option<RunOutput>, ExecError> {
    let mut state = tokio::select! {
        biased;
        _ = shutting_down(&mut shutdown) => return Err(ExecError::ShuttingDown),
        state = slot.state.clone().lock_owned() => state,
    };
    if ticket.cancelled.load(Ordering::SeqCst) {
        return Ok(None); // gave up while queued: don't run it, don't restart for it
    }
    if shutdown.borrow().is_some() {
        return Err(ExecError::ShuttingDown);
    }
    if slot.closing.load(Ordering::SeqCst) {
        return Err(ExecError::Closing(notebook)); // dropped while we queued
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
            let worker = spawn_worker(&config, &notebook, &slot.spec, &mut shutdown).await?;
            *state = SlotState::Live(Box::new(worker));
            Some(Restart { reason })
        }
    };
    let SlotState::Live(worker) = &mut *state else {
        unreachable!("state is Live after the match above");
    };

    let started = Instant::now();
    let result = drive_cell(worker, &slot, &ticket, request, &config, &mut shutdown).await;
    *slot.running.lock().unwrap() = None;

    let CellParts {
        outcome,
        stdout,
        stderr,
        svg,
        outputs,
        notices,
    } = match result {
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
        // Nothing was sent; the worker is untouched. If it was started for
        // this request, keep the notebook "dead" so the restart notice
        // reaches the next call: nothing ran here either.
        Err(DriveError::Request(message)) => {
            if let Some(Restart { reason }) = restarted {
                let status = worker.kill_and_reap().await;
                tracing::info!(notebook, "request refused after a restart; worker {status}");
                *state = SlotState::Dead { reason };
            }
            return Err(ExecError::Request(message));
        }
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
        outputs,
        notices,
        restarted,
        elapsed: started.elapsed(),
    }))
}

fn death_reason(outcome: &Outcome) -> Option<String> {
    match outcome {
        Outcome::Killed {
            cause,
            grace,
            delivered: true,
        } => Some(format!(
            "its worker was killed (SIGKILL) after {} and the cell did not stop within {}s \
             of SIGINT",
            cause.describe(),
            grace.as_secs_f64()
        )),
        Outcome::Killed {
            cause,
            grace,
            delivered: false,
        } => Some(format!(
            "its worker was killed (SIGKILL) after {}: it had stopped reading, and took no \
             more of the cell within {}s of SIGINT",
            cause.describe(),
            grace.as_secs_f64()
        )),
        Outcome::Crashed { status } => Some(format!("its worker exited unexpectedly ({status})")),
        _ => None,
    }
}

/// What [`drive_cell`] collected.
struct CellParts {
    outcome: Outcome,
    stdout: Captured,
    stderr: Captured,
    svg: Option<String>,
    outputs: Vec<DisplayItem>,
    notices: Vec<String>,
}

impl CellParts {
    /// A cell that ended without a result from the worker.
    fn without_result(outcome: Outcome, stdout: CaptureBuf, stderr: CaptureBuf) -> Self {
        Self {
            outcome,
            stdout: stdout.finish(),
            stderr: stderr.finish(),
            svg: None,
            outputs: Vec::new(),
            notices: Vec::new(),
        }
    }
}

enum DriveError {
    /// The request couldn't be encoded; nothing was sent.
    Request(String),
    /// The worker misbehaved; the caller kills it.
    Worker(String),
}

/// One wakeup of the cell loop.
enum Step {
    Shutdown(tokio::time::Instant),
    Event(Option<Event>),
    Exited(io::Result<()>),
    Sent(io::Result<usize>),
    Stdout(io::Result<usize>),
    Stderr(io::Result<usize>),
    Interrupt(InterruptCause),
    GraceOver,
}

/// Deliver one cell and collect its output until `Done`. Delivery is part
/// of the cell: the deadline, interrupts and cancellation apply while the
/// frame is still being written, and output is drained meanwhile.
/// `Ok(None)`: cancelled before any byte was sent.
async fn drive_cell(
    worker: &mut Worker,
    slot: &Slot,
    ticket: &Ticket,
    request: RunRequest,
    config: &WorkerConfig,
    shutdown: &mut ShutdownRx,
) -> Result<Option<CellParts>, DriveError> {
    let id = worker.next_id;
    let timeout = request.timeout;
    let frame = protocol::encode_msg(&ToWorker::Run {
        id,
        code: request.code,
        globals: request.globals,
        label: request.label,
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
    let mut interrupted_at: Option<tokio::time::Instant> = None;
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
        // Tagged with the cell id, so a worker still reading this cell's
        // frame raises as soon as the cell starts.
        if let Err(e) = crate::worker::signals::interrupt(pid, id) {
            tracing::warn!(pid, "sending SIGINT failed: {e}");
        }
        interrupted.get_or_insert(cause);
        let now = tokio::time::Instant::now();
        interrupted_at = Some(now);
        *grace_deadline = Some(now + config.interrupt_grace);
    };

    let deadline = tokio::time::Instant::now() + timeout;
    let mut shutdown_seen = false;
    let mut sent = 0;
    let mut out_buf = vec![0u8; 64 * 1024];
    let mut err_buf = vec![0u8; 64 * 1024];

    loop {
        // Biased: a finished cell wins over a simultaneous interrupt, and
        // timers and requests are never starved by a cell flooding output.
        let step = tokio::select! {
            biased;
            ev = worker.events.recv() => Step::Event(ev),
            r = worker.exit.readable() => Step::Exited(r.map(drop)),
            _ = tokio::time::sleep_until(grace_deadline.unwrap_or(deadline)), if grace_deadline.is_some() => Step::GraceOver,
            _ = tokio::time::sleep_until(deadline), if grace_deadline.is_none() => Step::Interrupt(InterruptCause::Deadline(timeout)),
            _ = interrupt.notified() => Step::Interrupt(InterruptCause::Request),
            _ = ticket.cancel.notified() => Step::Interrupt(InterruptCause::Cancelled),
            kill_by = shutting_down(shutdown), if !shutdown_seen => Step::Shutdown(kill_by),
            // write() and read() are cancel-safe: if another branch wins,
            // nothing was written or read.
            n = worker.proto.write(&frame[sent..]), if sent < frame.len() => Step::Sent(n),
            n = worker.stdout.rx.read(&mut out_buf), if worker.stdout.open => Step::Stdout(n),
            n = worker.stderr.rx.read(&mut err_buf), if worker.stderr.open => Step::Stderr(n),
        };
        match step {
            Step::Sent(Ok(0)) => {
                return Err(DriveError::Worker(
                    "the protocol socket accepted no bytes".into(),
                ));
            }
            Step::Sent(Ok(n)) => sent += n,
            Step::Sent(Err(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                // The worker closed its end: it died before taking the cell
                // (between the idle check and now) or while reading it.
                tracing::warn!(pid, "sending the cell failed: {e}");
                *slot.running.lock().unwrap() = None;
                let status = worker.kill_and_drain(&mut stdout, &mut stderr).await;
                let outcome = Outcome::Crashed { status };
                return Ok(Some(CellParts::without_result(outcome, stdout, stderr)));
            }
            Step::Sent(Err(e)) => {
                return Err(DriveError::Worker(format!("sending the cell: {e}")));
            }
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
            Step::Shutdown(kill_by) => {
                shutdown_seen = true;
                sigint(InterruptCause::Shutdown, &mut grace_deadline);
                // Shutdown is bounded: the grace period ends by its kill-by
                // time, whichever cause started it.
                grace_deadline = grace_deadline.map(|g| g.min(kill_by));
            }
            Step::GraceOver => {
                let grace = grace_deadline
                    .zip(interrupted_at)
                    .map(|(end, start)| end.saturating_duration_since(start))
                    .expect("the grace period follows an interrupt");
                tracing::warn!(
                    pid,
                    "cell ignored SIGINT for {grace:?} ({sent} of {} bytes of it delivered); \
                     killing the worker and its process group",
                    frame.len()
                );
                *slot.running.lock().unwrap() = None;
                let status = worker.kill_and_drain(&mut stdout, &mut stderr).await;
                tracing::warn!(pid, "worker {status}");
                let outcome = Outcome::Killed {
                    cause: interrupted.expect("the grace period follows an interrupt"),
                    grace,
                    delivered: sent == frame.len(),
                };
                return Ok(Some(CellParts::without_result(outcome, stdout, stderr)));
            }
            // A worker answers only after reading the whole frame.
            Step::Event(Some(Event::Msg(FromWorker::Done {
                id: done,
                mut result,
            }))) if done == id && sent == frame.len() => {
                *slot.running.lock().unwrap() = None;
                // The worker flushed before sending Done: what's buffered in
                // the pipes now is the rest of this cell's output.
                worker.stdout.drain_buffered(&mut stdout);
                worker.stderr.drain_buffered(&mut stderr);
                let svg = result.svg.clone();
                let outputs = std::mem::take(&mut result.outputs);
                let notices = std::mem::take(&mut result.notices);
                let outcome = cell_outcome(result, interrupted);
                let svg = if outcome.is_ok() { svg } else { None };
                return Ok(Some(CellParts {
                    outcome,
                    stdout: stdout.finish(),
                    stderr: stderr.finish(),
                    svg,
                    outputs,
                    notices,
                }));
            }
            Step::Event(Some(Event::Msg(FromWorker::Fatal { message }))) => {
                return Err(DriveError::Worker(format!(
                    "it reported a fatal error: {message}"
                )));
            }
            Step::Event(Some(Event::Msg(other))) => {
                return Err(DriveError::Worker(format!(
                    "unexpected message during cell {id} ({sent} of {} bytes sent): {other:?}",
                    frame.len()
                )));
            }
            Step::Event(Some(Event::Broken(e))) => return Err(DriveError::Worker(e)),
            // Exit seen through the pidfd, or the channel closing: either
            // way the worker is gone. Clean up its group, reap it, and
            // report its real exit status.
            Step::Exited(Ok(())) | Step::Event(Some(Event::Eof) | None) => {
                *slot.running.lock().unwrap() = None;
                worker.await_exit(EXIT_AFTER_EOF).await;
                let status = worker.kill_and_drain(&mut stdout, &mut stderr).await;
                let outcome = Outcome::Crashed { status };
                return Ok(Some(CellParts::without_result(outcome, stdout, stderr)));
            }
            Step::Exited(Err(e)) => {
                return Err(DriveError::Worker(format!(
                    "watching the worker process: {e}"
                )));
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

    fn create_with<'a>(
        &'a self,
        notebook: &'a str,
        spec: Arc<NotebookSpec>,
    ) -> BoxFuture<'a, Result<(), ExecError>> {
        // In a task, so a caller that gives up mid-startup can't strand the
        // notebook half-created; it finishes (or cleans up) on its own.
        let guard = self.tasks.enter();
        let task = tokio::spawn({
            let create = create_on(
                self.notebooks.clone(),
                self.config.clone(),
                notebook.to_string(),
                spec,
                self.shutdown.subscribe(),
            );
            async move {
                let _guard = guard;
                create.await
            }
        });
        Box::pin(async move { join(task.await) })
    }

    fn run<'a>(
        &'a self,
        notebook: &'a str,
        request: RunRequest,
    ) -> BoxFuture<'a, Result<RunOutput, ExecError>> {
        Box::pin(async move {
            // Validate everything before anything can be restarted on this
            // request's behalf. The largest possible cell id stands in for
            // the real one, so a request that fits here fits with any id.
            if request.globals.contains_key("__builtins__") {
                return Err(ExecError::Request(
                    "a global named __builtins__ would replace the notebook's builtins".into(),
                ));
            }
            protocol::encode_msg(&ToWorker::Run {
                id: u64::MAX,
                code: request.code.clone(),
                globals: request.globals.clone(),
                label: request.label.clone(),
            })
            .map_err(|e| ExecError::Request(e.to_string()))?;
            let slot = self.usable_slot(notebook)?;
            let ticket = Arc::new(Ticket::default());
            // The cell runs in its own task so the worker's protocol state
            // never depends on this future being polled to completion.
            let guard = self.tasks.enter();
            let run = run_on(
                slot,
                self.config.clone(),
                notebook.to_string(),
                request,
                ticket.clone(),
                self.shutdown.subscribe(),
            );
            let task = tokio::spawn(async move {
                let _guard = guard;
                run.await
            });
            let cancel = CancelOnDrop(Some(ticket));
            let result = join(task.await);
            cancel.disarm();
            match result? {
                Some(output) => Ok(output),
                None => unreachable!("only a dropped caller cancels its ticket"),
            }
        })
    }

    fn notebook_loadout(&self, notebook: &str) -> Option<String> {
        let slot = self.slot(notebook)?;
        if slot.closing.load(Ordering::SeqCst) {
            return None;
        }
        Some(slot.spec.loadout.clone())
    }

    fn probe(&self, spec: Arc<NotebookSpec>) -> BoxFuture<'_, Result<Duration, String>> {
        let guard = self.tasks.enter();
        let config = self.config.clone();
        let mut shutdown = self.shutdown.subscribe();
        let task = tokio::spawn(async move {
            let _guard = guard;
            let label = format!("probe:{}", spec.loadout);
            let started = Instant::now();
            match spawn_worker(&config, &label, &spec, &mut shutdown).await {
                Ok(mut worker) => {
                    let took = started.elapsed();
                    let status = worker.kill_and_reap().await;
                    tracing::debug!(loadout = spec.loadout, "probe worker {status}");
                    Ok(took)
                }
                Err(ExecError::Spawn { message, .. }) => Err(message),
                Err(e) => Err(e.to_string()),
            }
        });
        Box::pin(async move { join(task.await) })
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
            let slot = {
                let reg = self.notebooks.lock().unwrap();
                if reg.closing {
                    return Err(ExecError::ShuttingDown);
                }
                match reg.slots.get(notebook) {
                    Some(slot) => slot.clone(),
                    None => return Ok(false),
                }
            };
            let mut gone = slot.gone.subscribe();
            if !slot.closing.swap(true, Ordering::SeqCst) {
                // The first dropper starts teardown, in a task of its own so
                // it completes whether or not anyone keeps waiting.
                let guard = self.tasks.enter();
                let teardown = teardown(self.notebooks.clone(), notebook.to_string(), slot);
                tokio::spawn(async move {
                    let _guard = guard;
                    teardown.await
                });
            }
            // Every dropper waits for the same teardown.
            if gone.wait_for(|gone| *gone).await.is_err() {
                unreachable!("the slot (and its sender) outlives this borrow");
            }
            Ok(true)
        })
    }

    fn shutdown(&self, within: Duration) -> BoxFuture<'_, ShutdownReport> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + within;
            let slots: Vec<(String, Arc<Slot>)> = {
                let mut reg = self.notebooks.lock().unwrap();
                reg.closing = true;
                for slot in reg.slots.values() {
                    slot.closing.store(true, Ordering::SeqCst);
                }
                reg.slots
                    .iter()
                    .map(|(name, slot)| (name.clone(), slot.clone()))
                    .collect()
            };
            // Running cells are interrupted and escalate on their own, with
            // the grace period cut to end halfway to the deadline, leaving
            // the rest for killing and reaping. Queued calls and starting
            // workers give up.
            let kill_by = tokio::time::Instant::now() + within / 2;
            self.shutdown.send_if_modified(|state| {
                // A second shutdown keeps the first one's (earlier) kill-by.
                let first = state.is_none();
                state.get_or_insert(kill_by);
                first
            });
            if tokio::time::timeout_at(deadline, self.tasks.idle())
                .await
                .is_err()
            {
                tracing::warn!("executor tasks still busy at the shutdown deadline");
            }
            let mut report = ShutdownReport::default();
            for (name, slot) in slots {
                let stopped = async {
                    let mut state = slot.state.clone().lock_owned().await;
                    if let SlotState::Live(worker) = &mut *state {
                        let status = worker.kill_and_reap().await;
                        tracing::info!(notebook = name, "shutdown: worker {status}");
                    }
                    *state = SlotState::Gone;
                };
                match tokio::time::timeout_at(deadline, stopped).await {
                    Ok(()) => {
                        self.notebooks.lock().unwrap().release(&name, &slot);
                        slot.gone.send_replace(true);
                        report.closed.push(name);
                    }
                    Err(_) => {
                        tracing::error!(notebook = name, "shutdown: worker not stopped in time");
                        report.unfinished.push(name);
                    }
                }
            }
            report.closed.sort();
            report.unfinished.sort();
            report
        })
    }
}
