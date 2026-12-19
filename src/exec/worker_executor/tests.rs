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

    assert!(
        bounded("drop_notebook", T, ex.drop_notebook("a"))
            .await
            .unwrap()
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
