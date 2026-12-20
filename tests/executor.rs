//! The worker executor, through the real `scry-mcp worker` binary.
//!
//! Every notebook here is its own process, so these tests run in parallel
//! with no shared interpreter and no lock.

mod common;

use common::*;
use scry_mcp::exec::{
    Dropped, ExecError, Executor, InterruptCause, Outcome, RunOutput, RunRequest, WorkerExecutor,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);
/// A deadline no test should reach: hitting it means an interrupt or
/// cancellation didn't work (the watchdog fires first).
const LONG: Duration = Duration::from_secs(600);
/// Scheduling allowance on top of a bound the executor promises.
const SLACK: Duration = Duration::from_secs(2);

/// Poll `call` until `running` exists, then drop it, as a client giving up
/// on a cell that is known to be executing. Panics if `call` finishes.
async fn drop_once<F: std::future::Future>(running: &Marker, call: F)
where
    F::Output: std::fmt::Debug,
{
    tokio::pin!(call);
    tokio::select! {
        r = &mut call => panic!("the cell finished before it was dropped: {r:?}"),
        _ = running.wait(T) => {}
    }
}

async fn run(ex: &WorkerExecutor, nb: &str, code: &str) -> RunOutput {
    run_with(ex, nb, code, T).await
}

async fn run_with(ex: &WorkerExecutor, nb: &str, code: &str, timeout: Duration) -> RunOutput {
    match ex.create(nb).await {
        Ok(()) | Err(ExecError::AlreadyExists(_)) => {}
        Err(e) => panic!("create {nb}: {e}"),
    }
    ex.run(nb, RunRequest::new(code, timeout))
        .await
        .unwrap_or_else(|e| panic!("run in {nb}: {e}"))
}

#[track_caller]
fn ok(out: &RunOutput) -> &str {
    assert!(out.outcome.is_ok(), "expected success, got {out:#?}");
    &out.stdout.text
}

#[track_caller]
fn traceback(out: &RunOutput) -> &str {
    match &out.outcome {
        Outcome::Error { traceback } => traceback,
        other => panic!("expected a Python error, got {other:?} in {out:#?}"),
    }
}

// --- basics (ported from the old in-process python.rs tests) ----------------

#[tokio::test]
async fn stdout_svg_and_persistence() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    assert_eq!(
        ok(&run(&ex, "nb", "print('hello world')").await).trim(),
        "hello world"
    );
    let out = run(&ex, "nb", "svg('<svg></svg>')").await;
    ok(&out);
    assert_eq!(out.svg.as_deref(), Some("<svg></svg>"));
    // svg() output belongs to one cell only.
    assert_eq!(run(&ex, "nb", "x = 1").await.svg, None);
    run(&ex, "nb", "counter = 1").await;
    assert_eq!(
        ok(&run(&ex, "nb", "counter += 1\nprint(counter)").await).trim(),
        "2"
    );
    // A cell that shadows svg() doesn't break the next one.
    run(&ex, "nb", "svg = None").await;
    assert_eq!(
        run(&ex, "nb", "svg('<svg/>')").await.svg.as_deref(),
        Some("<svg/>")
    );
}

#[tokio::test]
async fn globals_are_set_before_the_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    ex.create("g").await.unwrap();
    let req = RunRequest::new("print(WIDTH * HEIGHT, NAME)", T)
        .with_global("WIDTH", 800)
        .with_global("HEIGHT", 600)
        .with_global("NAME", "board");
    let out = ex.run("g", req).await.unwrap();
    assert_eq!(ok(&out).trim(), "480000 board");
}

#[tokio::test]
async fn errors_carry_tracebacks_and_keep_stdout() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    let code = "def boom():\n    raise ValueError('nope')\n\nboom()\n";
    let out = run(&ex, "e", code).await;
    let tb = traceback(&out);
    assert!(tb.contains("Traceback (most recent call last):"), "{tb}");
    assert!(tb.contains("line 2, in boom"), "{tb}");
    assert!(tb.trim_end().ends_with("ValueError: nope"), "{tb}");
    assert_eq!(out.svg, None);

    let out = run(&ex, "e", "print('before')\n1/0").await;
    assert!(traceback(&out).contains("ZeroDivisionError"));
    assert_eq!(out.stdout.text.trim(), "before", "stdout kept on error");
    // The notebook survives a Python error.
    assert_eq!(ok(&run(&ex, "e", "print('alive')").await).trim(), "alive");
}

// --- sandbox ON (the shipped default) ----------------------------------------

#[tokio::test]
async fn sandbox_blocks_imports_outside_the_allowlist() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    for code in [
        "import os",
        "import subprocess",
        "from os import path",
        "import os.path",
    ] {
        let out = run(&ex, "sb", code).await;
        let tb = traceback(&out);
        assert!(tb.contains("ImportError"), "{code}: {tb}");
        assert!(tb.contains("blocked by the scry sandbox"), "{code}: {tb}");
        assert!(
            tb.contains("Allowed modules: collections"),
            "names the allowlist: {tb}"
        );
    }
    let out = run(&ex, "sb", "__import__('socket')").await;
    assert!(traceback(&out).contains("blocked by the scry sandbox"));
}

#[tokio::test]
async fn sandbox_allows_import_statements_for_allowlisted_modules() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    let code = "import math\nfrom collections import Counter\nimport collections.abc\n\
                import random\nrandom.seed(1)\nx = random.random()\n\
                print(math.sqrt(16), Counter('aab')['a'], 0 <= x < 1)";
    assert_eq!(ok(&run(&ex, "sa", code).await).trim(), "4.0 2 True");
    // Preimports are still there without an import statement.
    assert_eq!(
        ok(&run(&ex, "sa", "print(json.dumps([textwrap.dedent(' a')]))").await).trim(),
        "[\"a\"]"
    );
}

/// The hook filters only the notebook's own imports. A library function that
/// imports lazily (functools.singledispatch does `import types, weakref`)
/// uses the real importer, even though neither module is allowlisted.
#[tokio::test]
async fn sandbox_does_not_filter_imports_inside_libraries() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    let code = "f = functools.singledispatch(lambda x: 'base')\n\
                @f.register\ndef _(x: int): return 'int'\nprint(f(1), f('s'))";
    assert_eq!(ok(&run(&ex, "lib", code).await).trim(), "int base");
    let out = run(&ex, "lib", "import types").await;
    assert!(
        traceback(&out).contains("blocked by the scry sandbox"),
        "but the notebook still can't"
    );
}

#[tokio::test]
async fn sandbox_disables_dangerous_builtins() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    for code in [
        "open('/etc/passwd')",
        "exec('x = 1')",
        "eval('1+1')",
        "compile('1', 'f', 'eval')",
        "input()",
        "breakpoint()",
    ] {
        let out = run(&ex, "bi", code).await;
        let tb = traceback(&out);
        assert!(tb.contains("PermissionError"), "{code}: {tb}");
        assert!(
            tb.contains("is disabled by the scry sandbox"),
            "{code}: {tb}"
        );
    }
}

// --- sandbox OFF ------------------------------------------------------------

#[tokio::test]
async fn no_sandbox_gives_normal_python() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run(
        &ex,
        "open",
        "import os, subprocess\nprint(callable(open), os.getpid() > 0)",
    )
    .await;
    assert_eq!(ok(&out).trim(), "True True");
    let out = run(&ex, "open", "print(eval('6*7'))").await;
    assert_eq!(ok(&out).trim(), "42");
}

#[tokio::test]
async fn no_sandbox_imports_numpy() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let probe = run(
        &ex,
        "np",
        "import importlib.util\nprint(importlib.util.find_spec('numpy') is not None)",
    )
    .await;
    if ok(&probe).trim() != "True" {
        eprintln!(
            "\n\n!!!!!!!!!!!!!!!! SKIPPED no_sandbox_imports_numpy: numpy is not importable by \
             the embedded Python. Install numpy to run this test. !!!!!!!!!!!!!!!!\n\n"
        );
        return;
    }
    let out = run(
        &ex,
        "np",
        "import numpy as np\nprint(int(np.arange(5).sum()))",
    )
    .await;
    assert_eq!(ok(&out).trim(), "10");
}

// --- protocol channel isolation --------------------------------------------

#[tokio::test]
async fn fd_writes_are_captured_and_do_not_corrupt_the_protocol() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    // A fake frame header, raw fd writes, C stdio, and enough volume to
    // overflow a pipe buffer several times.
    let code = r#"
import os, sys, ctypes
os.write(1, b"\x00\x00\x00\x05\x00{}garbage-fd1\n")
os.write(2, b"garbage-fd2\n")
libc = ctypes.CDLL(None)
libc.printf(b"c-printf-line\n")
sys.stdout.buffer.write(b"buffer-write\n")
print("py-print")
print("e" * 100, file=sys.stderr)
for i in range(3000):
    print(f"bulk-{i:05d}-" + "x" * 64)
print("tail-marker")
"#;
    let out = run(&ex, "fd", code).await;
    let stdout = ok(&out);
    for needle in [
        "garbage-fd1",
        "c-printf-line",
        "buffer-write",
        "py-print",
        "bulk-02999-",
        "tail-marker",
    ] {
        assert!(stdout.contains(needle), "stdout missing {needle}");
    }
    assert!(out.stderr.text.contains("garbage-fd2"), "{:?}", out.stderr);
    assert!(
        out.stderr.text.contains(&"e".repeat(100)),
        "{:?}",
        out.stderr
    );
    assert!(!stdout.contains("garbage-fd2"), "stderr kept separate");
    // The channel is intact: the same worker answers the next cell.
    assert_eq!(
        ok(&run(&ex, "fd", "print('still-framed')").await).trim(),
        "still-framed"
    );
}

#[tokio::test]
async fn subprocess_output_is_captured() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run(&ex, "sp", "import subprocess\nsubprocess.run(['echo', 'from-child'])\nsubprocess.run('echo child-err >&2', shell=True)").await;
    assert!(ok(&out).contains("from-child"), "{out:#?}");
    assert!(out.stderr.text.contains("child-err"), "{out:#?}");
}

#[tokio::test]
async fn stdin_is_dev_null() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run(&ex, "in", "input()").await;
    let tb = traceback(&out);
    assert!(
        tb.contains("EOFError"),
        "input() hits EOF, not the protocol: {tb}"
    );
    let out = run(
        &ex,
        "in",
        "import os, sys\nprint(repr(sys.stdin.read()), repr(os.read(0, 100)))",
    )
    .await;
    assert_eq!(ok(&out).trim(), "'' b''");
    assert_eq!(ok(&run(&ex, "in", "print('ok')").await).trim(), "ok");
}

#[tokio::test]
async fn huge_output_is_truncated_and_counted() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run(
        &ex,
        "big",
        "import sys\nsys.stdout.write('y' * (3 * 1024 * 1024))",
    )
    .await;
    ok(&out);
    assert_eq!(out.stdout.text.len(), 1 << 20);
    assert_eq!(out.stdout.truncated_bytes, 2 << 20);
    assert!(
        out.stdout
            .render()
            .ends_with("[... 2097152 more bytes truncated]")
    );
}

// --- parallelism and serialization -----------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_notebooks_keep_their_own_stdout() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor());
    const N: usize = 8;
    // Warm every worker first, so only execution is being compared.
    for i in 0..N {
        ok(&run(&ex, &format!("par-{i}"), "pass").await);
    }
    // A barrier: each cell announces itself, then waits until all N have.
    // If notebooks ran one at a time the first would wait forever (and hit
    // its deadline), so finishing at all proves they overlapped; no
    // stopwatch needed.
    let arrived: Vec<Marker> = (0..N).map(|i| Marker::new(&format!("par-{i}"))).collect();
    let all = arrived
        .iter()
        .map(Marker::py)
        .collect::<Vec<_>>()
        .join(", ");
    let mut tasks = tokio::task::JoinSet::new();
    for (i, me) in arrived.iter().enumerate() {
        let ex = ex.clone();
        let code = format!(
            "import os, time\n{}\nwhile not all(os.path.exists(p) for p in [{all}]):\n    \
             time.sleep(0.01)\nfor j in range(50):\n    print('nb-{i}-line', j)\n",
            me.touch_py()
        );
        tasks.spawn(async move { (i, run(&ex, &format!("par-{i}"), &code).await) });
    }
    while let Some(joined) = tasks.join_next().await {
        let (i, out) = joined.unwrap();
        let lines: Vec<&str> = ok(&out).lines().collect();
        assert_eq!(lines.len(), 50, "notebook {i}: {lines:?}");
        let mine = format!("nb-{i}-line");
        assert!(
            lines.iter().all(|l| l.starts_with(&mine)),
            "notebook {i} got foreign output: {lines:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_to_one_notebook_queue() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor());
    ex.create("q").await.unwrap();
    let code = "import time\nt0 = time.monotonic()\ntime.sleep(0.4)\nprint(t0, time.monotonic())";
    let (a, b) = tokio::join!(
        ex.run("q", RunRequest::new(code, T)),
        ex.run("q", RunRequest::new(code, T))
    );
    let span = |out: RunOutput| -> (f64, f64) {
        let text = ok(&out).to_string();
        let v: Vec<f64> = text
            .split_whitespace()
            .map(|x| x.parse().unwrap())
            .collect();
        (v[0], v[1])
    };
    let (a, b) = (span(a.unwrap()), span(b.unwrap()));
    assert!(a.1 <= b.0 || b.1 <= a.0, "runs overlapped: {a:?} {b:?}");
}

// --- deadline, interrupt, kill, restart --------------------------------------

#[tokio::test]
async fn deadline_interrupts_and_state_survives() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config()); // sandbox on: works without imports
    run(&ex, "loop", "x = 41").await;
    let pid = ex.worker_pid("loop").await.unwrap();
    let out = run_with(
        &ex,
        "loop",
        "print('started')\nwhile True: pass",
        Duration::from_secs(1),
    )
    .await;
    let Outcome::Interrupted { cause, traceback } = &out.outcome else {
        panic!("expected interrupted, got {out:#?}");
    };
    assert_eq!(*cause, InterruptCause::Deadline(Duration::from_secs(1)));
    assert!(
        traceback
            .as_deref()
            .unwrap_or("")
            .contains("KeyboardInterrupt"),
        "{traceback:?}"
    );
    assert_eq!(out.stdout.text.trim(), "started");

    let after = run(&ex, "loop", "print(x + 1)").await;
    assert_eq!(ok(&after).trim(), "42", "state survives an interrupt");
    assert!(after.restarted.is_none());
    assert_eq!(ex.worker_pid("loop").await, Some(pid), "same worker");
}

#[tokio::test]
async fn sleeping_cell_is_interrupted() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run_with(
        &ex,
        "zz",
        "import time\ntime.sleep(60)",
        Duration::from_millis(500),
    )
    .await;
    assert!(
        matches!(out.outcome, Outcome::Interrupted { .. }),
        "{out:#?}"
    );
}

#[tokio::test]
async fn cell_ignoring_sigint_is_killed_with_its_process_group_then_restarted() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor(); // 1 s grace
    run(&ex, "stubborn", "x = 'old state'").await;
    let pid = ex.worker_pid("stubborn").await.unwrap();
    assert_eq!(
        stat_field(pid, 5),
        Some(pid as i64),
        "worker leads its own process group"
    );

    // SIG_IGN rather than try/except: it ignores SIGINT however early the
    // deadline signal lands.
    let code = "import signal, subprocess\n\
                signal.signal(signal.SIGINT, signal.SIG_IGN)\n\
                child = subprocess.Popen(['sleep', '1000'])\n\
                print('child', child.pid, flush=True)\n\
                while True: pass\n";
    let out = run_with(&ex, "stubborn", code, Duration::from_secs(1)).await;
    let Outcome::Killed {
        cause,
        grace,
        delivered: true,
    } = out.outcome.clone()
    else {
        panic!("expected killed, got {out:#?}");
    };
    assert_eq!(cause, InterruptCause::Deadline(Duration::from_secs(1)));
    assert_eq!(grace, Duration::from_secs(1));
    // Partial output streamed before the kill survives it.
    let child: u32 = out
        .stdout
        .text
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no child pid in {:?}", out.stdout));
    assert!(!pid_exists(pid), "worker reaped, not a zombie");
    assert!(
        eventually(Duration::from_secs(10), || pid_not_running(child)).await,
        "the cell's subprocess died with the process group (it is reparented, so \
         its reaping is not ours to check)"
    );

    let after = run(&ex, "stubborn", "print('x' in globals())").await;
    assert_eq!(ok(&after).trim(), "False", "state is gone");
    let restart = after.restarted.expect("restart is reported");
    assert!(restart.reason.contains("killed"), "{restart:?}");
    assert!(restart.reason.contains("1s deadline"), "{restart:?}");
    assert_ne!(ex.worker_pid("stubborn").await, Some(pid));
    // Only the first call after the death reports it.
    assert!(run(&ex, "stubborn", "pass").await.restarted.is_none());
}

#[tokio::test]
async fn worker_crash_marks_notebook_dead_and_restart_is_reported() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    run(&ex, "crash", "y = 1").await;
    let out = run(
        &ex,
        "crash",
        "import os\nprint('last words', flush=True)\nos._exit(3)",
    )
    .await;
    match &out.outcome {
        Outcome::Crashed { status } => assert_eq!(status, "exit status 3"),
        other => panic!("expected crashed, got {other:?}"),
    }
    assert_eq!(out.stdout.text.trim(), "last words");
    let after = run(&ex, "crash", "print('y' in globals())").await;
    assert_eq!(ok(&after).trim(), "False");
    let reason = after.restarted.expect("restart reported").reason;
    assert!(
        reason.contains("exited unexpectedly (exit status 3)"),
        "{reason}"
    );
}

#[tokio::test]
async fn segfault_is_a_crash() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run(&ex, "segv", "import ctypes\nctypes.string_at(0)").await;
    match &out.outcome {
        Outcome::Crashed { status } => assert!(status.contains("SIGSEGV"), "{status}"),
        other => panic!("expected crashed, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_request_stops_the_running_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor());
    ex.create("int").await.unwrap();
    assert!(!ex.interrupt("int").unwrap(), "nothing running yet");
    let running = Marker::new("int");
    let code = format!("{}\nwhile True: pass", running.touch_py());
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("int", RunRequest::new(code, T)).await })
    };
    running.wait(T).await;
    assert!(ex.interrupt("int").unwrap(), "the cell is running");
    let out = runner.await.unwrap().unwrap();
    match &out.outcome {
        Outcome::Interrupted {
            cause: InterruptCause::Request,
            traceback,
        } => {
            assert!(traceback.as_deref().unwrap().contains("KeyboardInterrupt"));
        }
        other => panic!("expected an interrupt on request, got {other:?}"),
    }
    assert!(matches!(
        ex.interrupt("missing"),
        Err(ExecError::NoSuchNotebook(_))
    ));
}

/// SIGINTs that arrive while no cell runs (a deadline signal racing the
/// cell's completion, or a stray `kill -INT`) must not interrupt the next
/// cell. A plain Python SIGINT handler would leave the interrupt pending and
/// the next cell would die at its first bytecode.
#[tokio::test]
async fn stale_sigint_between_cells_does_not_hit_the_next_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "stale", "x = 1").await; // cell 1
    let pid = ex.worker_pid("stale").await.unwrap();
    let busy = "total = 0\nfor i in range(200000): total += i\nprint(total)";
    // One signal at a time, each confirmed delivered before the next cell:
    // standard signals don't queue, so two sent back to back can coalesce
    // into one and leave a case untested.
    // Tagged for the finished cell 1, as a late deadline signal would be.
    sigqueue_int(pid, 1);
    wait_sigint_delivered(pid).await;
    assert_eq!(ok(&run(&ex, "stale", busy).await).trim(), "19999900000"); // cell 2
    // Untagged, as from a person.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) }, 0);
    wait_sigint_delivered(pid).await;
    assert_eq!(ok(&run(&ex, "stale", busy).await).trim(), "19999900000"); // cell 3
    assert_eq!(ex.worker_pid("stale").await, Some(pid));
}

/// `sigqueue(pid, SIGINT, id)`: a SIGINT tagged for cell `id`, process-directed.
fn sigqueue_int(pid: u32, id: usize) {
    let value = libc::sigval {
        sival_ptr: std::ptr::without_provenance_mut(id),
    };
    assert_eq!(
        unsafe { libc::sigqueue(pid as libc::pid_t, libc::SIGINT, value) },
        0,
        "sigqueue: {}",
        std::io::Error::last_os_error()
    );
}

/// Wait until no SIGINT is pending for `pid` (process- or thread-directed),
/// i.e. its handler has taken it.
async fn wait_sigint_delivered(pid: u32) {
    let pending = || {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        status.lines().any(|l| {
            (l.starts_with("SigPnd:") || l.starts_with("ShdPnd:"))
                && u64::from_str_radix(l.split_whitespace().nth(1).unwrap(), 16).unwrap()
                    & (1 << (libc::SIGINT - 1))
                    != 0
        })
    };
    assert!(
        eventually(Duration::from_secs(10), || !pending()).await,
        "SIGINT still pending for {pid}"
    );
}

/// White-box: an interrupt tagged for a cell the worker hasn't started yet
/// (it raced the `Run` message) fires as soon as that cell starts, instead
/// of being lost. Cells are numbered from 1 per worker.
#[tokio::test]
async fn interrupt_sent_before_the_cell_starts_is_not_lost() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "early", "pass").await; // cell 1
    let pid = ex.worker_pid("early").await.unwrap();
    sigqueue_int(pid, 2);
    wait_sigint_delivered(pid).await;
    let out = run(&ex, "early", "print('should not run')").await; // cell 2
    assert!(traceback(&out).contains("KeyboardInterrupt"), "{out:#?}");
    assert!(
        out.stdout.is_empty(),
        "interrupted before its first statement: {out:#?}"
    );
    assert_eq!(
        ok(&run(&ex, "early", "print('cell 3 runs')").await).trim(),
        "cell 3 runs"
    );
}

/// Dropping a `run` future (a cancelled request) interrupts that cell; the
/// notebook stays alive with its state, and the next call isn't stuck
/// behind it until the deadline.
#[tokio::test]
async fn dropping_a_running_call_interrupts_its_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    run(&ex, "cxl", "x = 7").await;
    let pid = ex.worker_pid("cxl").await.unwrap();
    let running = Marker::new("cxl");
    let code = format!("{}\nwhile True: pass", running.touch_py());
    drop_once(&running, ex.run("cxl", RunRequest::new(code, LONG))).await;
    // The next call isn't stuck behind the spinning cell until its (long)
    // deadline: the drop interrupted it.
    let out = run(&ex, "cxl", "print(x)").await;
    assert_eq!(ok(&out).trim(), "7");
    assert!(out.restarted.is_none());
    assert_eq!(ex.worker_pid("cxl").await, Some(pid));
}

/// A call dropped while queued behind another never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_queued_call_skips_its_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor());
    run(&ex, "qx", "pass").await;
    let (running, release) = (Marker::new("qx-running"), Marker::new("qx-release"));
    let code = format!(
        "import os, time\n{}\nwhile not os.path.exists({}): time.sleep(0.01)",
        running.touch_py(),
        release.py()
    );
    let first = {
        let ex = ex.clone();
        tokio::spawn(async move { run(&ex, "qx", &code).await })
    };
    running.wait(T).await;
    // The first cell holds the notebook until released, so this one is
    // queued for as long as we keep it.
    let gave_up = tokio::time::timeout(
        Duration::from_millis(100),
        ex.run("qx", RunRequest::new("ran_b = True", T)),
    )
    .await;
    assert!(gave_up.is_err(), "the second call was still queued");
    release.touch();
    ok(&first.await.unwrap());
    let out = run(&ex, "qx", "print('ran_b' in globals())").await;
    assert_eq!(ok(&out).trim(), "False", "the cancelled cell must not run");
}

/// A cell that swallows every interrupt, once it has created `running`
/// (from inside its `try`, so an interrupt sent after that is caught).
fn stubborn(running: &Marker) -> String {
    format!(
        "ready = False\nwhile True:\n    try:\n        if not ready:\n            {}\n            \
         ready = True\n        while True: pass\n    except BaseException:\n        pass\n",
        running.touch_py()
    )
}

/// interrupt() escalates exactly like a deadline: a cell that ignores the
/// SIGINT is killed after the grace period.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_request_escalates_to_kill() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor()); // 1 s grace
    ex.create("esc").await.unwrap();
    let running = Marker::new("esc");
    let code = stubborn(&running);
    let runner = {
        let ex = ex.clone();
        // LONG: only the escalation can end this cell in time.
        tokio::spawn(async move { ex.run("esc", RunRequest::new(code, LONG)).await })
    };
    running.wait(T).await;
    assert!(ex.interrupt("esc").unwrap(), "the cell is running");
    let out = runner.await.unwrap().unwrap();
    match &out.outcome {
        Outcome::Killed {
            cause: InterruptCause::Request,
            ..
        } => {}
        other => panic!("expected killed on request, got {other:?}"),
    }
    let next = run(&ex, "esc", "pass").await;
    assert!(
        next.restarted
            .unwrap()
            .reason
            .contains("an interrupt was requested")
    );
}

/// A cell that catches the KeyboardInterrupt and returns normally still
/// reports that it was interrupted, and its svg() output is discarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swallowed_interrupt_is_still_reported() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor());
    ex.create("sw").await.unwrap();
    let running = Marker::new("sw");
    let code = format!(
        "try:\n    {}\n    while True: pass\nexcept KeyboardInterrupt:\n    pass\n\
         print('swallowed')\nsvg('<svg/>')",
        running.touch_py()
    );
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("sw", RunRequest::new(code, LONG)).await })
    };
    running.wait(T).await; // inside the try block
    assert!(ex.interrupt("sw").unwrap(), "the cell is running");
    let out = runner.await.unwrap().unwrap();
    match &out.outcome {
        Outcome::Interrupted {
            cause: InterruptCause::Request,
            traceback: None,
        } => {}
        other => panic!("expected a swallowed interrupt, got {other:?}"),
    }
    assert_eq!(out.stdout.text.trim(), "swallowed");
    assert_eq!(out.svg, None);
}

/// A cancelled call whose cell ignores SIGINT is killed, and the next caller
/// is told the notebook restarted because of the cancellation.
#[tokio::test]
async fn cancelled_stubborn_cell_is_killed() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor(); // 1 s grace
    run(&ex, "cs", "pass").await;
    let running = Marker::new("cs");
    drop_once(
        &running,
        ex.run("cs", RunRequest::new(stubborn(&running), LONG)),
    )
    .await;
    let out = run(&ex, "cs", "print('fresh')").await;
    assert_eq!(ok(&out).trim(), "fresh");
    let reason = out.restarted.expect("restart reported").reason;
    assert!(reason.contains("the call was cancelled"), "{reason}");
}

/// The namespace is executor state: an id per interpreter, the reason it
/// replaced a dead one, and the first cell delivered to it. A cell
/// cancelled while queued is never delivered, so it isn't recorded.
#[tokio::test]
async fn namespaces_outlive_runs_and_record_their_first_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor());
    ex.create("ns").await.unwrap();
    let first = ex
        .namespace("ns")
        .expect("a created notebook has a namespace");
    assert_eq!(first.restart_reason, None);
    assert_eq!(first.first_cell, None);
    // Queued behind a running cell, then dropped: never delivered.
    let running = Marker::new("ns-queued");
    let busy = {
        let ex = ex.clone();
        let code = format!("{}\nimport time\ntime.sleep(1)", running.touch_py());
        tokio::spawn(async move {
            ex.run("ns", RunRequest::new(code, T).with_label("ns#1"))
                .await
        })
    };
    running.wait(T).await;
    drop_queued(ex.run("ns", RunRequest::new("pass", T).with_label("ns#2"))).await;
    busy.await.unwrap().unwrap();
    ex.settle("ns").await;
    let ns = ex.namespace("ns").unwrap();
    assert_eq!(ns.id, first.id);
    assert_eq!(ns.first_cell.as_deref(), Some("ns#1"));
    // A crash ends it; the next run starts another, with a reason.
    let out = ex
        .run(
            "ns",
            RunRequest::new("import os\nos._exit(3)", T).with_label("ns#3"),
        )
        .await
        .unwrap();
    assert!(out.outcome.notebook_died(), "{out:?}");
    let out = ex
        .run("ns", RunRequest::new("pass", T).with_label("ns#4"))
        .await
        .unwrap();
    assert!(out.restarted.is_some());
    let ns = ex.namespace("ns").unwrap();
    assert_ne!(ns.id, first.id);
    assert!(
        ns.restart_reason
            .as_deref()
            .is_some_and(|r| r.contains("exited unexpectedly")),
        "{ns:?}"
    );
    assert_eq!(ns.first_cell.as_deref(), Some("ns#4"));
}

/// Poll `call` once (so it is queued) and drop it.
async fn drop_queued<F: std::future::Future>(call: F)
where
    F::Output: std::fmt::Debug,
{
    tokio::pin!(call);
    if let Some(r) = futures_poll_once(&mut call).await {
        panic!("the queued call finished at once: {r:?}");
    }
}

async fn futures_poll_once<F: std::future::Future + Unpin>(f: &mut F) -> Option<F::Output> {
    std::future::poll_fn(|cx| match std::pin::Pin::new(&mut *f).poll(cx) {
        std::task::Poll::Ready(v) => std::task::Poll::Ready(Some(v)),
        std::task::Poll::Pending => std::task::Poll::Ready(None),
    })
    .await
}

/// A worker that dies while idle (OOM killer, kill -9) is noticed before the
/// next cell is sent: the cell runs in a fresh worker and the restart is
/// reported, instead of a "crash" of a cell that never ran.
#[tokio::test]
async fn idle_worker_death_restarts_and_runs_the_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "idle", "x = 1").await;
    let pid = ex.worker_pid("idle").await.unwrap();
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    // Exited (and not yet reaped: only the executor reaps it).
    assert!(eventually(T, || is_zombie(pid)).await, "worker exited");
    let out = run(&ex, "idle", "print('x' in globals())").await;
    assert_eq!(ok(&out).trim(), "False", "ran in a fresh worker");
    let reason = out.restarted.expect("restart reported").reason;
    assert!(reason.contains("exited while idle"), "{reason}");
    assert!(reason.contains("SIGKILL"), "{reason}");
    assert!(!pid_exists(pid), "the dead worker was reaped");
}

/// A request that can't be framed is refused without touching the worker,
/// and doesn't wedge the notebook.
#[tokio::test]
async fn unencodable_request_is_refused_and_the_notebook_still_works() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "enc", "x = 5").await;
    let big = "y".repeat(scry_mcp::exec::protocol::MAX_FRAME);
    let req = RunRequest::new("pass", T).with_global("BIG", big);
    let err = tokio::time::timeout(Duration::from_secs(10), ex.run("enc", req))
        .await
        .expect("must not hang")
        .unwrap_err();
    assert!(matches!(err, ExecError::Request(_)), "{err:?}");
    let req = RunRequest::new("pass", T).with_global("__builtins__", 1);
    assert!(matches!(
        ex.run("enc", req).await,
        Err(ExecError::Request(_))
    ));
    let out = run(&ex, "enc", "print(x)").await;
    assert_eq!(ok(&out).trim(), "5");
    assert!(out.restarted.is_none());
}

/// A KeyboardInterrupt raised by the cell itself is an ordinary error.
#[tokio::test]
async fn user_raised_keyboard_interrupt_is_just_an_error() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    let out = run(&ex, "kbi", "raise KeyboardInterrupt").await;
    assert!(traceback(&out).contains("KeyboardInterrupt"));
}

// --- lifecycle and limits ------------------------------------------------------

#[tokio::test]
async fn oversized_code_is_refused_before_anything_runs() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "huge", "pass").await;
    let code = "#".repeat(scry_mcp::exec::protocol::MAX_FRAME);
    let err = ex.run("huge", RunRequest::new(code, T)).await.unwrap_err();
    assert!(matches!(err, ExecError::Request(_)), "{err:?}");
    assert_eq!(ok(&run(&ex, "huge", "print('fine')").await).trim(), "fine");
}

#[tokio::test]
async fn max_workers_cap_fails_creation_without_evicting() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.max_workers = 2;
    let ex = executor(config);
    ex.create("a").await.unwrap();
    ex.create("b").await.unwrap();
    let err = ex.create("c").await.unwrap_err();
    assert!(
        matches!(err, ExecError::LimitReached { max: 2, .. }),
        "{err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("worker limit"), "{msg}");
    assert!(msg.contains("a, b"), "lists existing notebooks: {msg}");
    assert!(msg.contains("--max-workers"), "says how to raise it: {msg}");
    assert!(matches!(
        ex.create("a").await,
        Err(ExecError::AlreadyExists(_))
    ));
    // Nothing was evicted.
    assert_eq!(ok(&run(&ex, "a", "print(1)").await).trim(), "1");
    assert_eq!(ok(&run(&ex, "b", "print(2)").await).trim(), "2");
    assert!(matches!(
        ex.run("c", RunRequest::new("1", T)).await,
        Err(ExecError::NoSuchNotebook(_))
    ));

    // Dropping frees a slot and reaps the worker.
    let pid = ex.worker_pid("a").await.unwrap();
    assert_eq!(ex.drop_notebook("a").await.unwrap(), Dropped::Released);
    assert_eq!(ex.drop_notebook("a").await.unwrap(), Dropped::Absent);
    assert!(!pid_exists(pid), "dropped worker reaped");
    ex.create("c").await.unwrap();
    assert_eq!(ex.notebooks(), ["b", "c"]);
}

#[tokio::test]
async fn dropping_the_executor_kills_and_reaps_workers() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "d1", "pass").await;
    run(&ex, "d2", "pass").await;
    let pids = [
        ex.worker_pid("d1").await.unwrap(),
        ex.worker_pid("d2").await.unwrap(),
    ];
    drop(ex);
    for pid in pids {
        assert!(
            eventually(Duration::from_secs(5), || !pid_exists(pid)).await,
            "worker {pid} still exists after the executor was dropped"
        );
    }
}

#[tokio::test]
async fn missing_worker_binary_is_a_clear_spawn_error() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(scry_mcp::exec::WorkerConfig::new("/nonexistent/scry-mcp"));
    let err = ex.create("x").await.unwrap_err();
    assert!(matches!(err, ExecError::Spawn { .. }), "{err:?}");
    assert!(err.to_string().contains("/nonexistent/scry-mcp"), "{err}");
    assert!(
        ex.notebooks().is_empty(),
        "a failed create leaves no notebook behind"
    );
}

/// Startup latency, for the record (not a pass/fail threshold).
#[tokio::test]
async fn startup_latency_is_reported() {
    let _wd = Watchdog::new(WATCHDOG);
    for sandbox in [true, false] {
        let mut config = worker_config();
        config.sandbox = sandbox;
        let ex = executor(config);
        let started = Instant::now();
        ex.create("lat").await.unwrap();
        let out = ex.run("lat", RunRequest::new("pass", T)).await.unwrap();
        ok(&out);
        eprintln!(
            "worker startup to first result (sandbox {sandbox}): {:?}",
            started.elapsed()
        );
    }
}

#[tokio::test]
async fn startup_failure_reports_the_workers_stderr() {
    let _wd = Watchdog::new(WATCHDOG);
    // `sh worker` fails at once and says why on stderr.
    let ex = executor(scry_mcp::exec::WorkerConfig::new("/bin/sh"));
    let err = ex.create("bad").await.unwrap_err().to_string();
    assert!(err.contains("exited during startup"), "{err}");
    assert!(err.contains("--- worker stderr ---"), "{err}");
    assert!(err.contains("worker"), "{err}");
    assert!(ex.notebooks().is_empty());
}

// --- signal delivery and cell teardown (review findings) ----------------------

/// Formatting an exception runs its `__str__`, which can print. That output
/// belongs to this cell, so it must be flushed after the traceback is built,
/// not left in a buffer for the next cell's flush.
#[tokio::test]
async fn output_while_formatting_the_exception_stays_with_its_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    let code = "class E(Exception):\n    def __str__(self):\n        \
                print('exception-formatting-output', end='')\n        return 'boom'\n\nraise E()\n";
    let out = run(&ex, "fmt", code).await;
    assert!(traceback(&out).contains("E: boom"), "{out:#?}");
    assert_eq!(out.stdout.text, "exception-formatting-output", "{out:#?}");
    let next = run(&ex, "fmt", "print('next')").await;
    assert_eq!(ok(&next), "next\n", "nothing leaked into the next cell");
}

/// The main-thread-sleeping cell used by the delivery tests below: it reports
/// whether a KeyboardInterrupt woke it, and how long it slept. `fire` is a
/// function body run on a background thread 0.2 s in.
fn sleep_until_interrupted(fire: &str) -> String {
    format!(
        "import ctypes, os, platform, signal, threading, time\n\
         def fire():\n    time.sleep(0.2)\n{fire}\n\
         t = threading.Thread(target=fire)\nt.start()\nt0 = time.monotonic()\n\
         try:\n    time.sleep(30)\n    print('slept through')\n\
         except KeyboardInterrupt:\n    print('caught after', round(time.monotonic() - t0, 1))\n\
         t.join()\n"
    )
}

/// A person's `kill -INT` interrupts whatever cell is running. If the kernel
/// hands it to a background thread, the handler must still wake the main
/// thread, which is the one blocked in a syscall that needs EINTR.
#[tokio::test]
async fn untagged_sigint_on_a_background_thread_wakes_the_main_thread() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    run(&ex, "bg-untagged", "pass").await;
    // pthread_kill from the thread to itself: the handler runs on that thread.
    let code =
        sleep_until_interrupted("    signal.pthread_kill(threading.get_ident(), signal.SIGINT)");
    // The deadline must not be what wakes it: 10 s vs. a 30 s sleep.
    let out = run_with(&ex, "bg-untagged", &code, Duration::from_secs(10)).await;
    assert!(ok(&out).starts_with("caught after"), "{out:#?}");
}

/// A tagged SIGINT for the running cell that lands on a background thread is
/// forwarded to the main thread instead of tripping Python from there (which
/// wouldn't interrupt a blocking call on the main thread, and races cell
/// teardown).
#[tokio::test]
async fn tagged_sigint_on_a_background_thread_wakes_the_main_thread() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    run(&ex, "bg-tagged", "pass").await; // cell 1; the next is cell 2
    // rt_tgsigqueueinfo to this thread with si_code SI_QUEUE and the value
    // of cell 2, laid out as the kernel's siginfo_t on 64-bit Linux.
    let code = sleep_until_interrupted(
        "    nr = {'x86_64': 297, 'aarch64': 240}[platform.machine()]\n    \
         libc = ctypes.CDLL(None, use_errno=True)\n    \
         info = (ctypes.c_int * 32)()\n    \
         info[0] = signal.SIGINT; info[2] = -1; info[4] = os.getpid(); info[5] = os.getuid()\n    \
         info[6] = 2\n    \
         r = libc.syscall(ctypes.c_long(nr), os.getpid(), threading.get_native_id(), signal.SIGINT, info)\n    \
         assert r == 0, ctypes.get_errno()",
    );
    let out = run_with(&ex, "bg-tagged", &code, Duration::from_secs(10)).await;
    assert!(ok(&out).starts_with("caught after"), "{out:#?}");
}

/// The server's interrupt reaches the main thread while background threads
/// are busy, so a cell blocked in `time.sleep` stops at once instead of
/// being killed after the grace period.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_reaches_the_main_thread_with_busy_background_threads() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor()); // 1 s grace
    run(&ex, "busy-bg", "pass").await;
    let running = Marker::new("busy-bg");
    let code = format!(
        "import threading, time\nstop = False\n\
         def spin():\n    n = 0\n    while not stop: n += 1\n\
         threads = [threading.Thread(target=spin) for _ in range(4)]\n\
         for t in threads: t.start()\n\
         try:\n    {}\n    time.sleep(300)\nfinally:\n    stop = True\n    \
         for t in threads: t.join()\n",
        running.touch_py()
    );
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("busy-bg", RunRequest::new(code, LONG)).await })
    };
    running.wait(T).await;
    assert!(ex.interrupt("busy-bg").unwrap());
    let out = runner.await.unwrap().unwrap();
    match &out.outcome {
        Outcome::Interrupted {
            cause: InterruptCause::Request,
            traceback: Some(tb),
        } => assert!(tb.contains("KeyboardInterrupt"), "{tb}"),
        other => panic!("expected an interrupted cell, got {other:?}"),
    }
}

// --- process machinery: delivery, exit observation, draining, kill ----------

/// Bound an executor call that a regression could hang in an await (the
/// watchdog is the backstop for synchronous hangs).
async fn bounded<F: std::future::Future>(what: &str, within: Duration, f: F) -> F::Output {
    tokio::time::timeout(within, f)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within {within:?}"))
}

/// A worker that is up but never reads its socket again (stopped, wedged,
/// or a fork child holding the socket after the worker died). A cell larger
/// than the socket buffer can't be delivered; the deadline must still
/// apply, and a partly written frame means the worker can't be reused.
#[tokio::test]
async fn a_cell_that_cannot_be_delivered_still_hits_its_deadline() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "deaf",
        "signal.signal(signal.SIGINT, signal.SIG_IGN)\nready()\ntime.sleep(1000)",
    );
    let ex = executor(fake.config()); // 1 s grace
    ex.create("deaf").await.unwrap();
    let pid = ex.worker_pid("deaf").await.unwrap();
    let big = format!("x = 1\n#{}", "y".repeat(8 << 20));
    let req = RunRequest::new(big.clone(), Duration::from_secs(1));
    let out = bounded("the undeliverable run", T, ex.run("deaf", req))
        .await
        .unwrap();
    match &out.outcome {
        Outcome::Killed {
            cause: InterruptCause::Deadline(_),
            delivered: false,
            ..
        } => {}
        other => panic!("expected killed undelivered after the deadline, got {other:?}"),
    }
    assert!(!pid_exists(pid), "the worker was killed and reaped");
    assert!(out.outcome.notebook_died());
}

/// The same for a cancelled call and for interrupt(): both act during
/// delivery, not only once the frame is out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_and_interrupt_act_while_a_cell_is_being_delivered() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "deaf2",
        "signal.signal(signal.SIGINT, signal.SIG_IGN)\nready()\ntime.sleep(1000)",
    );
    let ex = Arc::new(executor(fake.config()));
    ex.create("deaf2").await.unwrap();
    let big = format!("#{}", "y".repeat(8 << 20));

    let runner = {
        let ex = ex.clone();
        let big = big.clone();
        tokio::spawn(async move { ex.run("deaf2", RunRequest::new(big, LONG)).await })
    };
    assert!(
        eventually(T, || ex.interrupt("deaf2").unwrap()).await,
        "the delivering cell counts as running"
    );
    let out = bounded("the interrupted delivery", T, runner)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            out.outcome,
            Outcome::Killed {
                cause: InterruptCause::Request,
                ..
            }
        ),
        "{out:#?}"
    );

    assert_eq!(
        ex.worker_pid("deaf2").await,
        None,
        "dead until the next run"
    );

    // Cancel a delivery, on a notebook created up front so the run starts
    // writing at once (no restart first).
    ex.create("deaf3").await.unwrap();
    let gave_up = tokio::time::timeout(
        Duration::from_secs(2),
        ex.run("deaf3", RunRequest::new(big, LONG)),
    )
    .await;
    assert!(gave_up.is_err());
    // The cancellation escalated to a kill on its own; the next caller is
    // told why. (This fake never answers, so that cell hits its deadline.)
    let next = RunRequest::new("pass", Duration::from_secs(1));
    let out = bounded(
        "the run after a cancelled delivery",
        T,
        ex.run("deaf3", next),
    )
    .await
    .unwrap();
    let reason = out.restarted.expect("restart reported").reason;
    assert!(reason.contains("the call was cancelled"), "{reason}");
}

/// A worker that exits while a process it forked keeps the protocol socket
/// open sends no EOF. Its exit is still noticed at once (through a pidfd),
/// reported as the crash it is with its real status, and its group cleaned
/// up, instead of waiting out the deadline and calling it a kill.
#[tokio::test]
async fn worker_exit_is_seen_even_when_a_fork_child_holds_the_socket() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    run(&ex, "forked", "pass").await;
    let pid = ex.worker_pid("forked").await.unwrap();
    let code = "import os, time\npid = os.fork()\nif pid == 0:\n    time.sleep(1000)\n    \
                os._exit(0)\nprint('child', pid, flush=True)\nos._exit(3)\n";
    let req = RunRequest::new(code, LONG);
    let out = bounded("a run whose worker exited", T, ex.run("forked", req))
        .await
        .unwrap();
    match &out.outcome {
        Outcome::Crashed { status } => assert_eq!(status, "exit status 3"),
        other => panic!("expected crashed, got {other:?} in {out:#?}"),
    }
    let child: u32 = out
        .stdout
        .text
        .trim()
        .strip_prefix("child ")
        .unwrap()
        .parse()
        .unwrap();
    assert!(!pid_exists(pid), "the worker was reaped");
    assert!(
        eventually(T, || pid_not_running(child)).await,
        "the fork child died with the worker's process group"
    );
}

/// The same while idle: a worker killed between cells is noticed before
/// the next cell is sent, even though its fork child keeps the socket open.
#[tokio::test]
async fn idle_worker_exit_is_seen_even_when_a_fork_child_holds_the_socket() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let out = run(
        &ex,
        "idle-fork",
        "import os, time\nx = 1\nif os.fork() == 0:\n    time.sleep(1000)\n    os._exit(0)\n",
    )
    .await;
    ok(&out);
    let pid = ex.worker_pid("idle-fork").await.unwrap();
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    assert!(eventually(T, || is_zombie(pid)).await, "worker exited");
    let req = RunRequest::new("print('x' in globals())", LONG);
    let out = bounded("the run after an idle death", T, ex.run("idle-fork", req))
        .await
        .unwrap();
    assert_eq!(ok(&out).trim(), "False", "ran in a fresh worker");
    let reason = out.restarted.expect("restart reported").reason;
    assert!(reason.contains("exited while idle"), "{reason}");
    assert!(reason.contains("SIGKILL"), "{reason}");
    assert!(!pid_exists(pid), "the dead worker was reaped");
}

/// Subprocesses that keep writing after the cell returns must not keep the
/// server draining forever: draining after `Done` takes what was buffered
/// and stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_writers_after_the_cell_do_not_wedge_the_call() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let start = "import subprocess\n\
                 procs = [subprocess.Popen(['yes', 'y' * 4000]) for _ in range(4)]\n\
                 procs += [subprocess.Popen('yes e >&2', shell=True) for _ in range(2)]\n";
    let out = bounded("a cell leaving writers behind", T, async {
        run(&ex, "flood", start).await
    })
    .await;
    ok(&out);
    for _ in 0..3 {
        let out = bounded("a cell during a flood", T, async {
            run(&ex, "flood", "pass").await
        })
        .await;
        ok(&out);
    }
    let out = bounded("stopping the writers", T, async {
        run(&ex, "flood", "for p in procs: p.kill(); p.wait()").await
    })
    .await;
    ok(&out);
    // Once the writers are gone, the flood is drained and output is clean.
    let out = run(&ex, "flood", "print('quiet')").await;
    assert_eq!(ok(&out), "quiet\n");
}

/// A worker that leaves its process group and ignores SIGINT is still
/// killed: the leader is SIGKILLed directly, not only through its original
/// group (which it is no longer in).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_leaves_its_process_group_is_still_killed() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = Arc::new(open_executor()); // 1 s grace
    run(&ex, "escape", "pass").await;
    let pid = ex.worker_pid("escape").await.unwrap();
    let running = Marker::new("escape");
    // A helper in a new group of its own, which the worker then joins.
    let code = format!(
        "import os, signal, subprocess\n\
         helper = subprocess.Popen(['sleep', '1000'], process_group=0)\n\
         print('helper', helper.pid, flush=True)\n\
         os.setpgid(0, helper.pid)\n\
         signal.signal(signal.SIGINT, signal.SIG_IGN)\n\
         {}\nwhile True: pass\n",
        running.touch_py()
    );
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("escape", RunRequest::new(code, LONG)).await })
    };
    running.wait(T).await;
    assert_ne!(stat_field(pid, 5), Some(pid as i64), "left its own group");
    assert!(ex.interrupt("escape").unwrap());
    let out = bounded("killing an escaped worker", T, runner)
        .await
        .unwrap()
        .unwrap();
    let helper: u32 = out
        .stdout
        .text
        .trim()
        .strip_prefix("helper ")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no helper pid in {out:#?}"));
    // Process groups are not containment: the helper's group is not ours
    // to kill. Clean it up by hand (it was reparented; check it's ours).
    if std::fs::read(format!("/proc/{helper}/cmdline")).is_ok_and(|c| c == b"sleep\x001000\x00") {
        unsafe { libc::kill(helper as libc::pid_t, libc::SIGKILL) };
    }
    assert!(matches!(out.outcome, Outcome::Killed { .. }), "{out:#?}");
    assert!(!pid_exists(pid), "the worker was killed and reaped");
}

/// Startup output must not wedge startup: the server drains both pipes
/// while waiting for `Ready`.
#[tokio::test]
async fn a_noisy_startup_does_not_block_the_worker() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "noisy",
        "os.write(1, b'o' * (2 << 20))\nos.write(2, b'e' * (2 << 20))\nready()\nserve_runs()",
    );
    let ex = executor(fake.config()); // 10 s startup timeout
    bounded("a noisy startup", T, ex.create("noisy"))
        .await
        .unwrap();
    let out = ex.run("noisy", RunRequest::new("pass", T)).await.unwrap();
    assert!(out.outcome.is_ok(), "{out:#?}");
    assert!(out.stdout.is_empty(), "startup noise isn't cell output");
}

/// Python that keeps the worker's stdout pipe full from four background
/// `yes` writers (it is grown to 1 MiB first, so every server read of it is
/// a full buffer and stdout never looks drained), then writes `ERR_FLOOD`
/// bytes to stderr, more than that pipe holds, so the write only completes
/// if the server reads stderr while stdout stays busy.
fn stdout_flood_then_big_stderr() -> String {
    format!(
        "import fcntl, subprocess\n\
         fcntl.fcntl(1, 1031, 1 << 20)  # F_SETPIPE_SZ\n\
         procs = [subprocess.Popen(['yes', 'o' * 4000]) for _ in range(4)]\n\
         os.write(2, b'e' * {ERR_FLOOD})\n\
         for p in procs: p.kill(); p.wait()\n"
    )
}

const ERR_FLOOD: usize = 4 << 20;

/// Sustained stdout must not starve stderr while waiting for `Ready`: the
/// worker blocks writing stderr and would never become ready.
#[tokio::test]
async fn stdout_flood_does_not_starve_stderr_during_startup() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "flood-start",
        &format!("{}ready()\nserve_runs()", stdout_flood_then_big_stderr()),
    );
    let ex = executor(fake.config()); // 10 s startup timeout
    if let Err(e) = bounded("a startup flooding stdout", T, ex.create("flood")).await {
        let e = e.to_string();
        panic!("startup failed: {}", &e[..e.len().min(300)]);
    }
    let out = ex.run("flood", RunRequest::new("pass", T)).await.unwrap();
    assert!(out.outcome.is_ok(), "{out:#?}");
}

/// The same while a cell runs: it must reach `Done`, not its deadline.
#[tokio::test]
async fn stdout_flood_does_not_starve_stderr_during_a_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = open_executor();
    let code = format!("import os\n{}", stdout_flood_then_big_stderr());
    let out = bounded("a cell flooding stdout", T, async {
        run_with(&ex, "flood", &code, Duration::from_secs(10)).await
    })
    .await;
    assert!(out.outcome.is_ok(), "{:#?}", out.outcome);
    let err_bytes = out.stderr.text.len() as u64 + out.stderr.truncated_bytes;
    assert_eq!(err_bytes, ERR_FLOOD as u64, "all of stderr was read");
}

/// A worker that fails during startup after a lot of output: the error
/// carries bounded diagnostics, not megabytes.
#[tokio::test]
async fn startup_failure_diagnostics_are_bounded() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "noisy-fatal",
        "os.write(2, b'e' * (2 << 20))\nos.write(2, b'FATAL-TAIL')\nsys.exit(5)",
    );
    let ex = executor(fake.config());
    let err = bounded("a failing startup", T, ex.create("nf"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("exited during startup"),
        "{}",
        &err[..200.min(err.len())]
    );
    assert!(
        err.contains("exit status 5"),
        "{}",
        &err[..200.min(err.len())]
    );
    assert!(err.contains("--- worker stderr ---"));
    assert!(err.contains("more bytes truncated"), "says it was cut");
    assert!(err.len() < 256 << 10, "bounded: {} bytes", err.len());
}

// --- adversarial workers ------------------------------------------------------

#[tokio::test]
async fn oversized_frame_from_a_worker_kills_it() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "big-frame",
        "ready()\nrecv()\nsend_raw(struct.pack('>I', 64 * 1024 * 1024 + 2))\ntime.sleep(1000)",
    );
    let ex = executor(fake.config());
    ex.create("bf").await.unwrap();
    let pid = ex.worker_pid("bf").await.unwrap();
    let err = bounded(
        "a run answered by a huge frame",
        T,
        ex.run("bf", RunRequest::new("x", T)),
    )
    .await
    .unwrap_err();
    let ExecError::WorkerFailed { message, .. } = &err else {
        panic!("expected a worker failure, got {err:?}");
    };
    assert!(message.contains("invalid frame length"), "{message}");
    assert!(!pid_exists(pid), "killed and reaped");
}

#[tokio::test]
async fn eof_in_the_middle_of_a_result_kills_the_worker() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "half-frame",
        "ready()\nrecv()\nsend_raw(struct.pack('>I', 100) + b'\\x00{\"ty')\ns.close()\ntime.sleep(1000)",
    );
    let ex = executor(fake.config());
    ex.create("hf").await.unwrap();
    let pid = ex.worker_pid("hf").await.unwrap();
    let err = bounded(
        "a run with a truncated result",
        T,
        ex.run("hf", RunRequest::new("x", T)),
    )
    .await
    .unwrap_err();
    let ExecError::WorkerFailed { message, .. } = &err else {
        panic!("expected a worker failure, got {err:?}");
    };
    assert!(message.contains("middle of a frame"), "{message}");
    assert!(!pid_exists(pid), "killed and reaped");
}

#[tokio::test]
async fn done_for_the_wrong_cell_kills_the_worker_and_restart_is_reported() {
    let _wd = Watchdog::new(WATCHDOG);
    let fake = FakeWorker::new(
        "wrong-id",
        "ready()\nm = recv()\n\
         send({'type': 'done', 'id': m['id'] + 41, 'result': {'svg': None, 'error': None}})\n\
         time.sleep(1000)",
    );
    let ex = executor(fake.config());
    ex.create("wi").await.unwrap();
    let pid = ex.worker_pid("wi").await.unwrap();
    let err = bounded(
        "a run answered for another cell",
        T,
        ex.run("wi", RunRequest::new("x", T)),
    )
    .await
    .unwrap_err();
    let ExecError::WorkerFailed { message, .. } = &err else {
        panic!("expected a worker failure, got {err:?}");
    };
    assert!(
        message.contains("unexpected message during cell 1"),
        "{message}"
    );
    assert!(!pid_exists(pid), "killed and reaped");
}

// --- lifecycle: rejected requests, drop, shutdown ----------------------------

/// A request rejected after its notebook's worker died must not use up the
/// restart notice: nothing ran, so the next call is still the first to
/// learn the state was lost.
#[tokio::test]
async fn a_rejected_request_keeps_the_restart_notice() {
    let _wd = Watchdog::new(WATCHDOG);
    let ex = executor(worker_config());
    run(&ex, "rej", "x = 1").await;
    let pid = ex.worker_pid("rej").await.unwrap();
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    assert!(eventually(T, || is_zombie(pid)).await, "worker exited");
    // Too big once framed, though its code is tiny.
    let big = "y".repeat(scry_mcp::exec::protocol::MAX_FRAME);
    let req = RunRequest::new("pass", T).with_global("BIG", big);
    let err = ex.run("rej", req).await.unwrap_err();
    assert!(matches!(err, ExecError::Request(_)), "{err:?}");
    let out = run(&ex, "rej", "print('x' in globals())").await;
    assert_eq!(ok(&out).trim(), "False");
    let reason = out.restarted.expect("the restart is still reported").reason;
    assert!(reason.contains("exited while idle"), "{reason}");
}

/// drop_notebook marks the notebook closing at once: calls queued behind
/// its running cell never run, the name and its worker slot stay taken
/// until the worker is reaped, and teardown finishes even if the caller
/// gives up waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_busy_notebook_is_orderly_even_if_the_caller_gives_up() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.sandbox = false;
    config.max_workers = 1;
    let ex = Arc::new(executor(config));
    ex.create("dn").await.unwrap();
    let pid = ex.worker_pid("dn").await.unwrap();
    let (running, release, ran_b) = (
        Marker::new("dn-running"),
        Marker::new("dn-release"),
        Marker::new("dn-ran-b"),
    );
    let code_a = format!(
        "import os, time\n{}\nwhile not os.path.exists({}): time.sleep(0.01)",
        running.touch_py(),
        release.py()
    );
    let a = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("dn", RunRequest::new(code_a, T)).await })
    };
    running.wait(T).await;
    // Polled once: past the entry checks, its cell is queued behind A.
    let code_b = ran_b.touch_py();
    let mut b = Box::pin(ex.run("dn", RunRequest::new(code_b, T)));
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(b.as_mut().poll(cx))).await;
    assert!(first.is_pending(), "B is queued: {first:?}");
    // The drop waits for the running cell; give up on it.
    let gave_up = tokio::time::timeout(Duration::from_millis(300), ex.drop_notebook("dn")).await;
    assert!(gave_up.is_err(), "the drop waits for the running cell");
    // The name and the only slot are still taken while it closes.
    let err = ex.create("dn").await.unwrap_err();
    assert!(matches!(err, ExecError::Closing(_)), "{err:?}");
    let err = ex.create("other").await.unwrap_err();
    assert!(matches!(err, ExecError::LimitReached { .. }), "{err:?}");

    release.touch();
    let a = a.await.unwrap().unwrap();
    assert!(a.outcome.is_ok(), "the running cell finishes: {a:#?}");
    let b = b.await.unwrap_err();
    assert!(matches!(b, ExecError::Closing(_)), "{b:?}");
    assert!(!ran_b.exists(), "a call queued behind the drop never runs");
    // Teardown completes on its own.
    assert!(
        eventually(T, || ex.notebooks().is_empty()).await,
        "the notebook is released after teardown: {:?}",
        ex.notebooks()
    );
    assert!(
        !pid_exists(pid),
        "its worker was reaped before the slot was released"
    );
    ex.create("dn").await.unwrap();
}

/// shutdown() stops everything within its bound: running cells are
/// interrupted (and killed if they ignore it), queued and new work is
/// refused, a worker still starting is abandoned, and every worker is
/// reaped. The grace period (10 s) is longer than the shutdown's budget
/// (4 s), so only shutdown cutting it short keeps the bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_stops_everything_within_its_bound() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.sandbox = false;
    config.interrupt_grace = Duration::from_secs(10);
    let ex = Arc::new(executor(config));
    run(&ex, "idle", "pass").await;
    run(&ex, "busy", "pass").await;
    let pids = [
        ex.worker_pid("idle").await.unwrap(),
        ex.worker_pid("busy").await.unwrap(),
    ];
    let running = Marker::new("sd-busy");
    let stubborn = format!(
        "import signal\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\n{}\nwhile True: pass",
        running.touch_py()
    );
    let busy = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("busy", RunRequest::new(stubborn, LONG)).await })
    };
    running.wait(T).await;
    let queued = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("busy", RunRequest::new("pass", LONG)).await })
    };

    let within = Duration::from_secs(4);
    let started = Instant::now();
    let report = bounded("shutdown", T, ex.shutdown(within)).await;
    let took = started.elapsed();
    assert!(
        took < within + SLACK,
        "shutdown took {took:?} of {within:?}"
    );
    assert!(report.unfinished.is_empty(), "{report:?}");
    assert!(report.abandoned.is_empty(), "{report:?}");
    assert_eq!(report.closed, ["busy", "idle"], "{report:?}");

    let busy = busy.await.unwrap().unwrap();
    assert!(
        matches!(
            busy.outcome,
            Outcome::Killed {
                cause: InterruptCause::Shutdown,
                ..
            }
        ),
        "{busy:#?}"
    );
    let queued = queued.await.unwrap().unwrap_err();
    assert!(matches!(queued, ExecError::ShuttingDown), "{queued:?}");
    for pid in pids {
        assert!(!pid_exists(pid), "worker {pid} was reaped");
    }
    assert!(matches!(
        ex.create("late").await,
        Err(ExecError::ShuttingDown)
    ));
    assert!(matches!(
        ex.run("idle", RunRequest::new("pass", T)).await,
        Err(ExecError::ShuttingDown)
    ));
    assert!(ex.notebooks().is_empty());
}

/// A second, shorter shutdown tightens a first one still under way: a cell
/// that survives SIGINT is killed within the second's bound, not the
/// first's, and the second reports its worker closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shorter_second_shutdown_tightens_the_first() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut config = worker_config();
    config.sandbox = false;
    config.interrupt_grace = Duration::from_secs(600);
    let ex = Arc::new(executor(config));
    run(&ex, "busy", "pass").await;
    let pid = ex.worker_pid("busy").await.unwrap();
    let running = Marker::new("sd2-busy");
    let interrupted = Marker::new("sd2-sigint");
    // Notes the first shutdown's SIGINT, and keeps running.
    let stubborn = format!(
        "import signal\n\
         signal.signal(signal.SIGINT, lambda *_: {})\n\
         {}\n\
         while True: pass",
        interrupted.touch_py(),
        running.touch_py()
    );
    let busy = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("busy", RunRequest::new(stubborn, LONG)).await })
    };
    running.wait(T).await;

    // Kills by 60 s from now: longer than the watchdog allows.
    let first = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.shutdown(Duration::from_secs(120)).await })
    };
    interrupted.wait(T).await;
    let within = Duration::from_secs(4);
    let started = Instant::now();
    let report = bounded("second shutdown", T, ex.shutdown(within)).await;
    let took = started.elapsed();
    assert!(
        took < within + SLACK,
        "shutdown took {took:?} of {within:?}"
    );
    assert!(report.unfinished.is_empty(), "{report:?}");
    assert_eq!(report.closed, ["busy"], "{report:?}");
    assert!(!pid_exists(pid), "the worker was reaped");
    let busy = busy.await.unwrap().unwrap();
    assert!(
        matches!(
            busy.outcome,
            Outcome::Killed {
                cause: InterruptCause::Shutdown,
                ..
            }
        ),
        "{busy:#?}"
    );
    bounded("first shutdown", T, first).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_abandons_a_worker_that_is_still_starting() {
    let _wd = Watchdog::new(WATCHDOG);
    let starting = Marker::new("sd-starting");
    let fake = FakeWorker::new(
        "slow-start",
        &format!("{}\ntime.sleep(1000)", starting.touch_py()),
    );
    let ex = Arc::new(executor(fake.config()));
    let create = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.create("slow").await })
    };
    starting.wait(T).await;
    let within = Duration::from_secs(5);
    let started = Instant::now();
    let report = bounded("shutdown", T, ex.shutdown(within)).await;
    let took = started.elapsed();
    assert!(
        took < within + SLACK,
        "shutdown took {took:?} of {within:?}"
    );
    assert!(report.unfinished.is_empty(), "{report:?}");
    assert!(report.abandoned.is_empty(), "{report:?}");
    assert_eq!(report.closed, ["slow"], "{report:?}");
    let err = create.await.unwrap().unwrap_err();
    assert!(matches!(err, ExecError::ShuttingDown), "{err:?}");
    assert!(ex.notebooks().is_empty());
}
