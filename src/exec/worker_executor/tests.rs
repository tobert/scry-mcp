//! Failure paths only the test hooks (`crate::exec::hooks`) can produce: a
//! worker the kernel won't let go of after SIGKILL. Unit tests, because the
//! hooks are `cfg(test)`; the workers are fake (a Python script speaking
//! the protocol), since `current_exe()` here is the test harness.

use super::*;
use std::path::Path;

const PRELUDE: &str = include_str!("../../../tests/common/fake_worker_prelude.py");
const T: Duration = Duration::from_secs(20);
/// Scheduling allowance on top of a requested bound.
const SLACK: Duration = Duration::from_secs(2);

/// An executable file in the temp dir, removed on drop.
struct Script(PathBuf);

impl Script {
    fn new(tag: &str, contents: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("scry-unit-{}-{n}-{tag}", std::process::id()));
        std::fs::write(&path, contents).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod script");
        Self(path)
    }

    /// A fake worker: the shared prelude (reads Init) then `body`.
    fn fake_worker(tag: &str, body: &str) -> Self {
        Self::new(&format!("{tag}.py"), &format!("{PRELUDE}{body}\n"))
    }

    fn config(&self) -> WorkerConfig {
        let mut config = WorkerConfig::new(&self.0);
        config.interrupt_grace = Duration::from_secs(1);
        config.startup_timeout = Duration::from_secs(10);
        config
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn eventually(within: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = tokio::time::Instant::now() + within;
    while !cond() {
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')')?.1.trim_start().chars().next())
        == Some('Z')
}

fn pid_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

async fn bounded<F: std::future::Future>(what: &str, within: Duration, f: F) -> F::Output {
    tokio::time::timeout(within, f)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within {within:?}"))
}

/// An executor whose workers look stuck in the kernel after SIGKILL until
/// the returned sender says otherwise; reaping gives up after 200 ms.
fn stalling_executor(fake: &Script) -> (WorkerExecutor, watch::Sender<bool>) {
    let (stall, stalled) = watch::channel(true);
    let mut config = fake.config();
    config.hooks.stall_reap = Some(stalled);
    config.hooks.reap_timeout = Some(Duration::from_millis(200));
    (WorkerExecutor::new(config), stall)
}

/// Dropping a notebook whose worker isn't reaped in time returns, but keeps
/// the name and slot reserved until the worker is actually reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_notebook_keeps_its_slot_until_its_worker_is_reaped() {
    let fake = Script::fake_worker("serve", "ready()\nserve_runs()");
    let (ex, stall) = stalling_executor(&fake);
    ex.create("a").await.unwrap();
    let pid = ex.worker_pid("a").await.unwrap();

    assert_eq!(
        bounded("drop_notebook", T, ex.drop_notebook("a"))
            .await
            .unwrap(),
        Dropped::Lingering,
        "the caller is told the slot isn't free yet"
    );
    assert!(
        eventually(T, || is_zombie(pid)).await,
        "the worker was SIGKILLed and is not reaped"
    );
    assert_eq!(ex.notebooks(), ["a"], "the name stays reserved");
    let err = ex.create("a").await.unwrap_err();
    assert!(matches!(err, ExecError::Closing(_)), "{err:?}");

    stall.send_replace(false);
    assert!(
        eventually(T, || ex.notebooks().is_empty()).await,
        "the slot is released once the worker is reaped"
    );
    assert!(!pid_exists(pid), "the worker was reaped");
    ex.create("a").await.unwrap();
    let report = ex.shutdown(Duration::from_secs(5)).await;
    assert_eq!(report.closed, ["a"], "{report:?}");
}

/// shutdown() reports a worker that isn't reaped in time as abandoned, not
/// closed, and keeps doing so until it is reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_reports_an_unreaped_worker_as_abandoned() {
    let fake = Script::fake_worker("serve", "ready()\nserve_runs()");
    let (ex, stall) = stalling_executor(&fake);
    ex.create("a").await.unwrap();
    let pid = ex.worker_pid("a").await.unwrap();

    let within = Duration::from_secs(5);
    let started = Instant::now();
    let report = bounded("shutdown", T, ex.shutdown(within)).await;
    assert!(
        started.elapsed() < within + SLACK,
        "{:?}",
        started.elapsed()
    );
    assert_eq!(report.abandoned, ["a"], "{report:?}");
    assert!(report.closed.is_empty(), "{report:?}");
    assert!(report.unfinished.is_empty(), "{report:?}");
    assert!(is_zombie(pid), "SIGKILLed, not reaped");
    assert_eq!(ex.notebooks(), ["a"], "the slot stays reserved");

    let again = bounded("a second shutdown", T, ex.shutdown(within)).await;
    assert_eq!(again.abandoned, ["a"], "{again:?}");
    assert!(again.closed.is_empty(), "{again:?}");

    stall.send_replace(false);
    assert!(
        eventually(T, || ex.notebooks().is_empty()).await,
        "the slot is released once the worker is reaped"
    );
    assert!(!pid_exists(pid), "the worker was reaped");
    let last = bounded("a last shutdown", T, ex.shutdown(within)).await;
    assert!(
        last.closed.is_empty() && last.abandoned.is_empty() && last.unfinished.is_empty(),
        "{last:?}"
    );
}

// --- the spawn phase ---------------------------------------------------------

use crate::exec::hooks::{Gate, SpawnHold};

/// The spawner thread is shared by the whole test process: tests that hold
/// it take turns.
static SPAWNER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Opens the gate when dropped, so a failing test can't leave the shared
/// spawner thread blocked.
struct ReleaseOnDrop(Arc<Gate>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn gated(script: &Script, at: SpawnHold) -> (WorkerConfig, Arc<Gate>, ReleaseOnDrop) {
    let gate = Arc::new(Gate::default());
    let mut config = script.config();
    config.hooks.spawn_gate = Some((at, gate.clone()));
    (config, gate.clone(), ReleaseOnDrop(gate))
}

fn temp_path(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("scry-unit-{}-{n}-{tag}", std::process::id()))
}

fn read_pid(path: &Path) -> u32 {
    let text = std::fs::read_to_string(path).expect("pid file");
    text.trim()
        .parse()
        .unwrap_or_else(|_| panic!("a pid in {text:?}"))
}

/// Pid files a test's script writes; on drop (also when the test fails)
/// kills any `sleep 1000` they name that is still running, and removes them.
struct PidFiles(Vec<PathBuf>);

impl Drop for PidFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<u32>()
                && std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|c| c == b"sleep\x001000\x00")
            {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Not running: gone, or a zombie (e.g. reparented, awaiting its reaper).
fn pid_not_running(pid: u32) -> bool {
    !pid_exists(pid) || is_zombie(pid)
}

fn count(n: &AtomicUsize) -> usize {
    n.load(Ordering::SeqCst)
}

/// A shutdown that begins while the spawner thread is still forking a
/// worker doesn't wait for it: the create gives up at once, the spawn is
/// reported unfinished, and once the fork completes, the child nobody wants
/// is killed with its process group and reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_gives_up_on_a_spawn_in_progress_and_kills_the_late_child() {
    let _serial = SPAWNER.lock().await;
    let files = PidFiles(vec![temp_path("leader"), temp_path("child")]);
    let (leader_file, child_file) = (&files.0[0], &files.0[1]);
    let script = Script::new(
        "late.sh",
        &format!(
            "#!/bin/sh\n\
             echo $$ > {l}.tmp && mv {l}.tmp {l}\n\
             sleep 1000 &\n\
             echo $! > {c}.tmp && mv {c}.tmp {c}\n\
             exec sleep 1000\n",
            l = leader_file.display(),
            c = child_file.display()
        ),
    );
    let (config, gate, _release) = gated(&script, SpawnHold::AfterSpawn);
    let ex = Arc::new(WorkerExecutor::new(config));
    let create = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.create("a").await })
    };
    assert!(eventually(T, || gate.reached()).await, "the spawn is held");
    assert!(
        eventually(T, || child_file.exists()).await,
        "the forked worker started a process in its group"
    );
    let leader = read_pid(leader_file);
    let grandchild = read_pid(child_file);

    let within = Duration::from_secs(1);
    let started = Instant::now();
    let report = bounded("shutdown", T, ex.shutdown(within)).await;
    assert!(
        started.elapsed() < within + SLACK,
        "{:?}",
        started.elapsed()
    );
    assert_eq!(report.unfinished, ["a"], "{report:?}");
    assert!(
        report.closed.is_empty() && report.abandoned.is_empty(),
        "{report:?}"
    );
    // The create gave up when shutdown began, not when the spawner let go.
    let err = bounded("the create", SLACK, create)
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(err, ExecError::ShuttingDown), "{err:?}");
    assert!(!pid_not_running(leader) && !pid_not_running(grandchild));

    gate.release();
    assert!(
        eventually(T, || !pid_exists(leader)).await,
        "the late child was killed and reaped"
    );
    assert!(
        eventually(T, || pid_not_running(grandchild)).await,
        "the late child's process group was killed"
    );
    assert!(
        eventually(T, || ex.notebooks().is_empty()).await,
        "the name is released once the late child is reaped"
    );
    let again = bounded("a second shutdown", T, ex.shutdown(within)).await;
    assert!(
        again.closed.is_empty() && again.abandoned.is_empty() && again.unfinished.is_empty(),
        "{again:?}"
    );
}

/// Spawn jobs whose requester gave up (shutdown, or the spawn timeout)
/// while they waited in the spawner's queue are skipped, never forked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_spawns_whose_requester_gave_up_never_run() {
    let _serial = SPAWNER.lock().await;
    let sleeper = Script::new("sleeper.sh", "#!/bin/sh\nexec sleep 1000\n");
    // Holds the spawner thread, so the jobs below queue behind it.
    let (config, gate, _release) = gated(&sleeper, SpawnHold::AfterSpawn);
    let holder = Arc::new(WorkerExecutor::new(config));
    let held = {
        let ex = holder.clone();
        tokio::spawn(async move { ex.create("held").await })
    };
    assert!(
        eventually(T, || gate.reached()).await,
        "the spawner is held"
    );

    // Given up by shutdown.
    let by_shutdown = Arc::new(WorkerExecutor::new(sleeper.config()));
    let b_hooks = by_shutdown.config().hooks.clone();
    let b = {
        let ex = by_shutdown.clone();
        tokio::spawn(async move { ex.create("b").await })
    };
    assert!(eventually(T, || count(&b_hooks.queued) == 1).await);
    let report = bounded("shutdown", T, by_shutdown.shutdown(Duration::from_secs(1))).await;
    assert_eq!(report.unfinished, ["b"], "{report:?}");
    let err = bounded("create b", SLACK, b).await.unwrap().unwrap_err();
    assert!(matches!(err, ExecError::ShuttingDown), "{err:?}");

    // Given up by the spawn timeout.
    let mut config = sleeper.config();
    config.startup_timeout = Duration::from_millis(300);
    let by_timeout = WorkerExecutor::new(config);
    let c_hooks = by_timeout.config().hooks.clone();
    let err = bounded("create c", T, by_timeout.create("c"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ExecError::Spawn { message, .. } if message.contains("did not complete")),
        "{err:?}"
    );
    assert_eq!(count(&c_hooks.queued), 1);

    // A sentinel queued last: once it is forked, the spawner (FIFO) has
    // dealt with b and c.
    let sentinel = WorkerExecutor::new(sleeper.config());
    let s_hooks = sentinel.config().hooks.clone();
    let s = sentinel.create("s");
    tokio::pin!(s);
    tokio::select! {
        r = &mut s => panic!("the sentinel finished before the spawner was released: {r:?}"),
        ok = eventually(T, || count(&s_hooks.queued) == 1) => assert!(ok),
    }
    gate.release();
    tokio::select! {
        r = &mut s => panic!("the sentinel never readies, yet: {r:?}"),
        ok = eventually(T, || count(&s_hooks.spawned) == 1) => assert!(ok),
    }
    assert_eq!(count(&b_hooks.spawned), 0, "b was skipped, not forked");
    assert_eq!(count(&c_hooks.spawned), 0, "c was skipped, not forked");

    for ex in [&*holder, &*by_shutdown, &by_timeout, &sentinel] {
        let report = bounded("shutdown", T, ex.shutdown(Duration::from_secs(5))).await;
        assert!(report.unfinished.is_empty(), "{report:?}");
    }
    let held = held.await.unwrap().unwrap_err();
    assert!(matches!(held, ExecError::ShuttingDown), "{held:?}");
}

/// A failed create releases its name before it returns: the spawner thread
/// must not still hold the job's claim once the requester has its answer.
#[tokio::test]
async fn a_failed_spawn_releases_the_name_before_create_returns() {
    let _turn = SPAWNER.lock().await;
    let gate = Arc::new(Gate::default());
    let _release = ReleaseOnDrop(gate.clone());
    let mut config = WorkerConfig::new("/nonexistent/scry-mcp");
    config.hooks.spawn_gate = Some((SpawnHold::AfterReply, gate.clone()));
    let ex = WorkerExecutor::new(config);
    let err = tokio::time::timeout(Duration::from_secs(5), ex.create("x"))
        .await
        .expect("create answers while the spawner thread is held after its reply")
        .unwrap_err();
    assert!(matches!(err, ExecError::Spawn { .. }), "{err:?}");
    assert!(
        ex.notebooks().is_empty(),
        "a failed spawn left its name reserved: {:?}",
        ex.notebooks()
    );
}

/// A worker whose setup fails after it was forked (here its pidfd, failed by
/// a test hook) is killed with its process group, and its notebook's name
/// stays reserved, closing, until the worker is confirmed reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_failing_setup_after_the_fork_keeps_its_name_until_reaped() {
    let _serial = SPAWNER.lock().await;
    let files = PidFiles(vec![temp_path("leader"), temp_path("child")]);
    let (leader_file, child_file) = (&files.0[0], &files.0[1]);
    let script = Script::new(
        "setup-fails.sh",
        &format!(
            "#!/bin/sh\n\
             echo $$ > {l}.tmp && mv {l}.tmp {l}\n\
             sleep 1000 &\n\
             echo $! > {c}.tmp && mv {c}.tmp {c}\n\
             exec sleep 1000\n",
            l = leader_file.display(),
            c = child_file.display()
        ),
    );
    // Held after the fork until the worker has started a group member.
    let (mut config, gate, _release) = gated(&script, SpawnHold::AfterSpawn);
    let (stall, stalled) = watch::channel(true);
    config.hooks.stall_reap = Some(stalled);
    // Long enough to look at the teardown while it waits.
    config.hooks.reap_timeout = Some(Duration::from_secs(3));
    config.hooks.fail_setup_after_spawn = true;
    let ex = Arc::new(WorkerExecutor::new(config));
    let create = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.create("a").await })
    };
    assert!(eventually(T, || gate.reached()).await, "the spawn is held");
    assert!(
        eventually(T, || child_file.exists()).await,
        "the forked worker started a process in its group"
    );
    let leader = read_pid(leader_file);
    let grandchild = read_pid(child_file);
    gate.release();

    assert!(
        eventually(T, || is_zombie(leader)).await,
        "the worker was SIGKILLed and is not reaped"
    );
    // While its teardown waits to reap it, the spawn claim is still held.
    let spawning = ex.tasks.is_spawning("a");
    assert!(
        !create.is_finished(),
        "the create finished before the check; the reap timeout is too short"
    );
    assert!(
        spawning,
        "the spawn claim ended before the worker was settled"
    );
    let err = bounded("the create", T, create).await.unwrap().unwrap_err();
    assert!(
        matches!(&err, ExecError::Spawn { message, .. } if message.contains("injected")),
        "{err:?}"
    );
    assert_eq!(
        ex.notebooks(),
        ["a"],
        "the name stays reserved while the worker isn't confirmed reaped"
    );
    let again = ex.create("a").await.unwrap_err();
    assert!(matches!(again, ExecError::Closing(_)), "{again:?}");
    let run = ex.run("a", RunRequest::new("1", T)).await.unwrap_err();
    assert!(matches!(run, ExecError::Closing(_)), "{run:?}");
    assert!(
        eventually(T, || pid_not_running(grandchild)).await,
        "the worker's process group was killed"
    );
    assert!(is_zombie(leader), "still SIGKILLed and not reaped");
    assert!(!ex.tasks.is_spawning("a"), "settled as lingering: {err:?}");

    stall.send_replace(false);
    assert!(
        eventually(T, || ex.notebooks().is_empty()).await,
        "the name is released once the worker is reaped"
    );
    assert!(!pid_exists(leader), "the worker was reaped");
    let report = bounded("shutdown", T, ex.shutdown(Duration::from_secs(5))).await;
    assert!(
        report.closed.is_empty() && report.abandoned.is_empty() && report.unfinished.is_empty(),
        "{report:?}"
    );
}

// --- late children with no runtime to reap them on (N2) ------------------------

/// A `sleep 1000` in its own process group, as a stand-in for a worker
/// forked for a requester that gave up, with a claim on `notebook`.
fn late_child(
    rt: &tokio::runtime::Runtime,
    notebook: &str,
) -> (Arc<Tasks>, Arc<SpawnClaim>, Child, u32) {
    let tasks = Arc::new(Tasks::default());
    let claim = Arc::new(tasks.claim_spawn(notebook));
    let child = rt.block_on(async {
        tokio::process::Command::new("sleep")
            .arg("1000")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep")
    });
    let pid = child.id().expect("pid");
    (tasks, claim, child, pid)
}

/// Killed, it no longer runs (it may stay a zombie: nobody can reap it).
fn assert_killed(pid: u32) {
    let end = std::time::Instant::now() + T;
    while !is_zombie(pid) && pid_exists(pid) {
        assert!(std::time::Instant::now() < end, "{pid} was never killed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// With no runtime to reap a late child on, its claim must not end with
/// the child unaccounted for: it is recorded as lingering, so the name
/// stays reserved (and shutdown reports it abandoned).
#[test]
fn a_late_child_with_no_runtime_lingers() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tasks, claim, child, pid) = late_child(&rt, "late");
    kill_late_child(child, None, claim);
    assert!(!tasks.is_spawning("late"), "the claim ended");
    assert!(
        tasks.has_lingering("late"),
        "the claim ended with the child not confirmed reaped and not recorded as lingering"
    );
    assert_killed(pid);
}

/// The same with a runtime that has shut down: spawning the reap on it
/// drops the task unrun.
#[test]
fn a_late_child_on_a_shut_down_runtime_lingers() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tasks, claim, child, pid) = late_child(&rt, "late");
    let dead = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let handle = dead.handle().clone();
    drop(dead);
    kill_late_child(child, Some(&handle), claim);
    assert!(!tasks.is_spawning("late"), "the claim ended");
    assert!(
        tasks.has_lingering("late"),
        "the claim ended with the child not confirmed reaped and not recorded as lingering"
    );
    assert_killed(pid);
}

/// A run that restarts a dead notebook and is cancelled while the
/// replacement worker starts gives the startup up at once, rather than
/// holding the notebook (and whoever waits to settle it) until the startup
/// timeout. The notebook stays dead for the same reason, so the next run
/// restarts it and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_run_gives_up_its_replacement_workers_startup() {
    let first = temp_path("first");
    let go = temp_path("go");
    let fake = Script::fake_worker(
        "slow-restart",
        &format!(
            "if not os.path.exists('{first}'):\n    open('{first}', 'w').close()\n    \
             ready()\n    serve_runs()\nwhile not os.path.exists('{go}'):\n    \
             time.sleep(0.02)\nready()\nserve_runs()",
            first = first.display(),
            go = go.display(),
        ),
    );
    let mut config = fake.config();
    let startup_timeout = Duration::from_secs(30);
    config.startup_timeout = startup_timeout;
    let hooks = config.hooks.clone();
    let ex = Arc::new(WorkerExecutor::new(config));
    ex.create("a").await.unwrap();
    let pid = ex.worker_pid("a").await.unwrap();
    // SAFETY: our own unreaped child; the pid can't have been reused.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    assert!(
        eventually(T, || is_zombie(pid)).await,
        "the worker died idle"
    );

    let run = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("a", RunRequest::new("x = 1", T)).await })
    };
    assert!(
        eventually(T, || count(&hooks.spawned) == 2).await,
        "the replacement worker was forked"
    );
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    let started = Instant::now();
    bounded("settle", Duration::from_secs(5), ex.settle("a")).await;
    assert!(
        started.elapsed() < startup_timeout / 2,
        "{:?}",
        started.elapsed()
    );
    let ns = ex.namespace("a").unwrap();
    assert!(ns.restart_reason.is_none(), "no new namespace: {ns:?}");

    std::fs::write(&go, "").unwrap();
    let out = bounded("run", T, ex.run("a", RunRequest::new("x = 1", T)))
        .await
        .unwrap();
    let reason = out.restarted.expect("the next run restarted it").reason;
    assert!(reason.contains("exited while idle"), "{reason}");
    assert_eq!(count(&hooks.spawned), 3);
    let report = bounded("shutdown", T, ex.shutdown(Duration::from_secs(5))).await;
    assert_eq!(report.closed, ["a"], "{report:?}");
    assert!(report.abandoned.is_empty(), "{report:?}");
    assert!(report.unfinished.is_empty(), "{report:?}");
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::remove_file(&go);
}
