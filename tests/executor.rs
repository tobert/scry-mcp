//! The worker executor, through the real `scry-mcp worker` binary.
//!
//! Every notebook here is its own process, so these tests run in parallel
//! with no shared interpreter and no lock.

mod common;

use common::*;
use scry_mcp::exec::{
    ExecError, Executor, InterruptCause, Outcome, RunOutput, RunRequest, WorkerExecutor,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);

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
    let ex = open_executor();
    let out = run(&ex, "sp", "import subprocess\nsubprocess.run(['echo', 'from-child'])\nsubprocess.run('echo child-err >&2', shell=True)").await;
    assert!(ok(&out).contains("from-child"), "{out:#?}");
    assert!(out.stderr.text.contains("child-err"), "{out:#?}");
}

#[tokio::test]
async fn stdin_is_dev_null() {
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
    let ex = Arc::new(open_executor());
    const N: usize = 8;
    let started = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..N {
        let ex = ex.clone();
        tasks.spawn(async move {
            let code = format!(
                "import time\nfor j in range(50):\n    print('nb-{i}-line', j)\n    time.sleep(0.01)\n"
            );
            (i, run(&ex, &format!("par-{i}"), &code).await)
        });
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
    // Each cell sleeps ~0.5 s; run serially that's 4 s plus startup.
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(3500),
        "notebooks did not run in parallel: {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_to_one_notebook_queue() {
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
    let ex = executor(worker_config()); // sandbox on: works without imports
    run(&ex, "loop", "x = 41").await;
    let pid = ex.worker_pid("loop").await.unwrap();
    let started = Instant::now();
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
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "SIGINT, not the kill path"
    );

    let after = run(&ex, "loop", "print(x + 1)").await;
    assert_eq!(ok(&after).trim(), "42", "state survives an interrupt");
    assert!(after.restarted.is_none());
    assert_eq!(ex.worker_pid("loop").await, Some(pid), "same worker");
}

#[tokio::test]
async fn sleeping_cell_is_interrupted() {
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
    let ex = open_executor(); // 1 s grace
    run(&ex, "stubborn", "x = 'old state'").await;
    let pid = ex.worker_pid("stubborn").await.unwrap();
    assert_eq!(
        stat_field(pid, 5),
        Some(pid as i64),
        "worker leads its own process group"
    );

    let code = "import subprocess\n\
                child = subprocess.Popen(['sleep', '1000'])\n\
                print('child', child.pid, flush=True)\n\
                while True:\n    try:\n        while True: pass\n    except BaseException:\n        pass\n";
    let started = Instant::now();
    let out = run_with(&ex, "stubborn", code, Duration::from_secs(1)).await;
    let Outcome::Killed { cause, grace } = out.outcome.clone() else {
        panic!("expected killed, got {out:#?}");
    };
    assert_eq!(cause, InterruptCause::Deadline(Duration::from_secs(1)));
    assert_eq!(grace, Duration::from_secs(1));
    assert!(started.elapsed() < Duration::from_secs(5));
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
        eventually(Duration::from_secs(5), || pid_gone(child)).await,
        "the cell's subprocess died with the process group"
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
    let ex = open_executor();
    let out = run(&ex, "segv", "import ctypes\nctypes.string_at(0)").await;
    match &out.outcome {
        Outcome::Crashed { status } => assert!(status.contains("SIGSEGV"), "{status}"),
        other => panic!("expected crashed, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_request_stops_the_running_cell() {
    let ex = Arc::new(executor(worker_config()));
    ex.create("int").await.unwrap();
    assert!(!ex.interrupt("int").unwrap(), "nothing running yet");
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("int", RunRequest::new("while True: pass", T)).await })
    };
    assert!(
        eventually(Duration::from_secs(5), || {
            std::thread::sleep(Duration::from_millis(100));
            ex.interrupt("int").unwrap()
        })
        .await
    );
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
    let ex = executor(worker_config());
    run(&ex, "stale", "x = 1").await; // cell 1
    let pid = ex.worker_pid("stale").await.unwrap();
    // Tagged for the finished cell 1, as a late deadline signal would be.
    let value = libc::sigval {
        sival_ptr: std::ptr::without_provenance_mut(1),
    };
    assert_eq!(
        unsafe { libc::sigqueue(pid as libc::pid_t, libc::SIGINT, value) },
        0
    );
    // Untagged, as from a person.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) }, 0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let out = run(
        &ex,
        "stale",
        "total = 0
for i in range(200000): total += i
print(total)",
    )
    .await;
    assert_eq!(ok(&out).trim(), "19999900000");
    assert_eq!(ex.worker_pid("stale").await, Some(pid));
}

/// White-box: an interrupt tagged for a cell the worker hasn't started yet
/// (it raced the `Run` message) fires as soon as that cell starts, instead
/// of being lost. Cells are numbered from 1 per worker.
#[tokio::test]
async fn interrupt_sent_before_the_cell_starts_is_not_lost() {
    let ex = executor(worker_config());
    run(&ex, "early", "pass").await; // cell 1
    let pid = ex.worker_pid("early").await.unwrap();
    let value = libc::sigval {
        sival_ptr: std::ptr::without_provenance_mut(2),
    };
    assert_eq!(
        unsafe { libc::sigqueue(pid as libc::pid_t, libc::SIGINT, value) },
        0
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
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
    let ex = executor(worker_config());
    run(&ex, "cxl", "x = 7").await;
    let pid = ex.worker_pid("cxl").await.unwrap();
    let gave_up = tokio::time::timeout(
        Duration::from_millis(300),
        ex.run("cxl", RunRequest::new("while True: pass", T)),
    )
    .await;
    assert!(gave_up.is_err(), "the spin cell can't finish on its own");
    let started = Instant::now();
    let out = run(&ex, "cxl", "print(x)").await;
    assert_eq!(ok(&out).trim(), "7");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited for the 20s deadline instead"
    );
    assert!(out.restarted.is_none());
    assert_eq!(ex.worker_pid("cxl").await, Some(pid));
}

/// A call dropped while queued behind another never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_queued_call_skips_its_cell() {
    let ex = Arc::new(open_executor());
    run(&ex, "qx", "pass").await;
    let first = {
        let ex = ex.clone();
        tokio::spawn(async move { run(&ex, "qx", "import time\ntime.sleep(0.8)").await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let gave_up = tokio::time::timeout(
        Duration::from_millis(100),
        ex.run("qx", RunRequest::new("ran_b = True", T)),
    )
    .await;
    assert!(gave_up.is_err(), "the second call was still queued");
    ok(&first.await.unwrap());
    let out = run(&ex, "qx", "print('ran_b' in globals())").await;
    assert_eq!(ok(&out).trim(), "False", "the cancelled cell must not run");
}

const STUBBORN: &str =
    "while True:\n    try:\n        while True: pass\n    except BaseException:\n        pass\n";

/// interrupt() escalates exactly like a deadline: a cell that ignores the
/// SIGINT is killed after the grace period.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_request_escalates_to_kill() {
    let ex = Arc::new(open_executor()); // 1 s grace
    ex.create("esc").await.unwrap();
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("esc", RunRequest::new(STUBBORN, T)).await })
    };
    // Give the cell time to get inside its try/except loop; an interrupt
    // that lands before its first bytecode is (correctly) not catchable.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(ex.interrupt("esc").unwrap(), "the cell is running");
    let started = Instant::now();
    let out = runner.await.unwrap().unwrap();
    match &out.outcome {
        Outcome::Killed {
            cause: InterruptCause::Request,
            ..
        } => {}
        other => panic!("expected killed on request, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "escalated without waiting for the deadline"
    );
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
    let ex = Arc::new(executor(worker_config()));
    ex.create("sw").await.unwrap();
    let code = "try:\n    while True: pass\nexcept KeyboardInterrupt:\n    pass\nprint('swallowed')\nsvg('<svg/>')";
    let runner = {
        let ex = ex.clone();
        tokio::spawn(async move { ex.run("sw", RunRequest::new(code, T)).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await; // into the try block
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
    let ex = open_executor(); // 1 s grace
    run(&ex, "cs", "pass").await;
    let gave_up = tokio::time::timeout(
        Duration::from_millis(300),
        ex.run("cs", RunRequest::new(STUBBORN, T)),
    )
    .await;
    assert!(gave_up.is_err());
    let started = Instant::now();
    let out = run(&ex, "cs", "print('fresh')").await;
    assert_eq!(ok(&out).trim(), "fresh");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "waited for the deadline"
    );
    let reason = out.restarted.expect("restart reported").reason;
    assert!(reason.contains("the call was cancelled"), "{reason}");
}

/// A worker that dies while idle (OOM killer, kill -9) is noticed before the
/// next cell is sent: the cell runs in a fresh worker and the restart is
/// reported, instead of a "crash" of a cell that never ran.
#[tokio::test]
async fn idle_worker_death_restarts_and_runs_the_cell() {
    let ex = executor(worker_config());
    run(&ex, "idle", "x = 1").await;
    let pid = ex.worker_pid("idle").await.unwrap();
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    tokio::time::sleep(Duration::from_millis(200)).await;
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
    let ex = executor(worker_config());
    let out = run(&ex, "kbi", "raise KeyboardInterrupt").await;
    assert!(traceback(&out).contains("KeyboardInterrupt"));
}

// --- lifecycle and limits ------------------------------------------------------

#[tokio::test]
async fn oversized_code_is_refused_before_anything_runs() {
    let ex = executor(worker_config());
    run(&ex, "huge", "pass").await;
    let code = "#".repeat(scry_mcp::exec::protocol::MAX_FRAME);
    let err = ex.run("huge", RunRequest::new(code, T)).await.unwrap_err();
    assert!(matches!(err, ExecError::Request(_)), "{err:?}");
    assert_eq!(ok(&run(&ex, "huge", "print('fine')").await).trim(), "fine");
}

#[tokio::test]
async fn max_workers_cap_fails_creation_without_evicting() {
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
    assert!(ex.drop_notebook("a").await.unwrap());
    assert!(!ex.drop_notebook("a").await.unwrap());
    assert!(!pid_exists(pid), "dropped worker reaped");
    ex.create("c").await.unwrap();
    assert_eq!(ex.notebooks(), ["b", "c"]);
}

#[tokio::test]
async fn dropping_the_executor_kills_and_reaps_workers() {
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
    // `sh worker` fails at once and says why on stderr.
    let ex = executor(scry_mcp::exec::WorkerConfig::new("/bin/sh"));
    let err = ex.create("bad").await.unwrap_err().to_string();
    assert!(err.contains("exited during startup"), "{err}");
    assert!(err.contains("--- worker stderr ---"), "{err}");
    assert!(err.contains("worker"), "{err}");
    assert!(ex.notebooks().is_empty());
}
