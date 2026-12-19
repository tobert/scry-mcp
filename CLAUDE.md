# Scry MCP

scry-mcp is an MCP built in rust with two tools: `whiteboard()` and `whiteboard_list()`.
A whiteboard call includes python code for generating SVG, run in a per-board worker process. An optional `alt` parameter
is embedded as `<desc>` in the SVG and as an iTXt Description chunk in the PNG.

Run it with a verb: `scry-mcp stdio` serves MCP on stdin/stdout. A bare `scry-mcp`
prints help and exits non-zero. The server negotiates both the 2025-11-25 `initialize`
handshake and the 2026-07-28 stateless `server/discover` lifecycle; don't pin a protocol
version in `get_info()`.

The crate is a library (`src/lib.rs`) plus a thin CLI (`src/main.rs`, verbs in `src/cli.rs`).
Integration tests in `tests/` drive `ScryServer` in-process over `tokio::io::duplex` and the
real binary over stdio.

Python never runs in the server process; pyo3's `auto-initialize` is off, so an accidental
`Python::attach` there panics. Each notebook (today, each whiteboard board) has its own worker
process: the hidden `scry-mcp worker` verb (`src/worker/`). The server talks to it through the
`Executor` trait (`src/exec/mod.rs`), implemented by `WorkerExecutor`
(`src/exec/worker_executor.rs`). Protocol frames (`src/exec/protocol.rs`) travel on a
socketpair passed as the worker's fd 0, which the worker moves to a private close-on-exec fd
before Python starts, then points fd 0 at /dev/null. The worker's fds 1 and 2 are pipes the
server reads, so cell output can't corrupt the protocol and survives a crash. Interrupts are
`sigqueue(SIGINT, cell_id)`; the worker's own SA_SIGINFO handler (`src/worker/signals.rs`) trips
Python's KeyboardInterrupt only for the running cell. After a grace period the server SIGKILLs
the worker's process group. Only the task driving a cell ever signals or reaps its worker;
`interrupt()`, client cancellation and dropped `run()` futures just notify that task. This
keeps signals from reaching a reaped (and possibly reused) pid. Workers are forked from one long-lived thread
(`src/exec/spawner.rs`) because PDEATHSIG follows the forking *thread*. A requester that gives up
(shutdown, spawn timeout) drops its `Pending`: a queued job is skipped, and a child forked for
nobody is SIGKILLed with its group, then reaped. Until a forked child is a `Worker`, `Forked`
owns it with the spawn claim: a setup failure kills the group and reaps it (or records it
lingering) before the claim ends, so the name is never freed while a process may remain.

Integration tests that run Python must use the real binary as the worker:
`WorkerConfig::new(env!("CARGO_BIN_EXE_scry-mcp"))` (see tests/common). In a test,
`current_exe()` is the test harness, so executor tests belong in `tests/`, not lib unit tests.
The exception: failure paths a real process can't produce on demand (a worker stuck in the
kernel after SIGKILL) use `cfg(test)` hooks (`src/exec/hooks.rs`), so those tests are unit tests
in `src/exec/worker_executor/tests.rs`, with fake workers built from
`tests/common/fake_worker_prelude.py`.

A worker not reaped within `REAP_TIMEOUT` of SIGKILL *lingers*: a background task keeps waiting,
and its notebook's name and slot stay reserved until it is reaped. `shutdown()` reports such
notebooks as `abandoned`, never `closed`.

SVGs are validated as well-formed XML before rendering, so model mistakes like
unescaped `&` or `--` inside comments fail with a clear XML parse error rather
than a cryptic renderer error.

The sandbox is on by default and off with `--no-sandbox`. It is advisory: it prevents mistakes
but is not a security measure. Use virtual machines or containers for real isolation. It
replaces the notebook namespace's `__import__` with an allowlist check that delegates to the
real importer, and stubs out open/exec/eval/compile/input/breakpoint. Nothing process-wide is
touched, so libraries import normally. The tool description and server instructions state the
posture, computed from config. Cells get `--exec-timeout` seconds (default 30) before SIGINT.
`--max-workers` (default 16) caps notebooks.

