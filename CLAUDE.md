# Scry MCP

scry-mcp is an MCP built in rust: a Python notebook runtime with SVG boards. Tools (tools/list
order): `notebook_close`, `python`, `whiteboard`, `whiteboard_list`. `python {notebook, code,
loadout?, timeout_s?, restart?}` runs a cell Jupyter-style (last expression displayed, rich
`display()`, `svg()` publishes the notebook's board) and returns `structuredContent` matching
its declared `outputSchema` (`server::PythonResult`). `whiteboard` keeps its exact parameters
and behavior (models know it) but is a cell on notebook `name` through the same path
(`ScryServer::execute`); an optional `alt` parameter is embedded as `<desc>` in the SVG and
as an iTXt Description chunk in the PNG.

Loadouts (`src/loadout.rs`, built-ins in `loadouts/`, compiled in with `include_str!`) are
directories that are also valid Agent Skills: `SKILL.md` (front matter `name`,
`description`; docs for a model) + `loadout.toml` (preload, imports allowlist|open, allow,
prelude, env, rlimits) + optional `prelude.py` and `examples/*.py`. Every built-in example is
run by `tests/runtime.rs`; a new built-in needs examples and an entry in `BUILTINS`
(a unit test compares it to the tree). User loadouts come from
`$XDG_CONFIG_HOME/scry/loadouts` and `--loadouts DIR`, override by name (logged), and are
validated strictly: a malformed one stops startup naming the file. `cli::probe_loadouts`
starts one worker per loadout at startup (parallel) and records `Available` or
`Unavailable(reason)`; unavailable loadouts stay listed with the reason, never hidden.
Under the sandbox the allowlist is `allow` plus preload top-level names, and
`imports = "open"` is refused (both in `LoadoutSet::status` and in
`WorkerExecutor::check_spec`, so no caller can skip it). A notebook is bound to its loadout
at creation (`Executor::notebook_loadout`); naming another is an error unless
`restart: true`. Tests that spawn the binary use `common::scry_command()`, which points
`XDG_CONFIG_HOME` at an empty path so the user's loadouts never leak in.

Display (`src/worker/support.py` in the worker, `src/display.rs` in the server): the worker
turns objects into MIME bundles (registered formatters, `_repr_mimebundle_`, IPython
`_repr_*_`, `repr`) and sends them in the Done frame (bytes as base64); loadout preludes hook
`__scry_post_cell__` (the `plot` loadout displays and closes figures there; Rust knows
nothing about matplotlib). The server validates and renders SVG outputs, archives every
output under `notebooks/<enc>/outputs/<cell>-<k>.<ext>`, and fits images to kaijutsu's
inline budget (5 MiB per image, 12 MiB and 8 images per result; downscale or omit, always
with a note naming the archived original).

Run it with a verb: `scry-mcp stdio` serves MCP on stdin/stdout; `scry-mcp serve` serves
MCP over Streamable HTTP at `/mcp` on a Unix socket (`--socket`, default
`$XDG_RUNTIME_DIR/scry/mcp.sock`; no fallback if unset). A bare `scry-mcp` prints help and
exits non-zero. There is no TCP listener for MCP, on purpose (Amy: "never. let someone talk
us into it later"); don't add one.

`serve` (`src/cli.rs`, `src/mcp_http.rs`) runs rmcp's `StreamableHttpService` stateless with
JSON responses. Its factory hands out clones of one `ScryServer`, so every client of the socket
shares one namespace (Amy: "a scry process has one namespace"); never build fresh state per
request or per client. `mcp_http::request_guard` enforces our Host/Origin policy before rmcp
(any Origin → 403; exactly one loopback Host; absolute-form authority must match Host); rmcp's
checks alone let repeated Hosts, `localhost:abc` and foreign absolute-form targets reach tools
(shown by the canary test in `tests/serve_uds.rs`). `src/socket.rs` holds the socket rules
shared with `unix:` galleries: the path is walked from `/` with `O_PATH|O_NOFOLLOW` (no
symlinks, no `..`; every ancestor root- or euid-owned and not group/world-writable unless
sticky), the parent dir is ours and not group/world-writable (created 0700), everything after
goes through the dir fd (`*at` calls; bind/connect via `/proc/self/fd/N/NAME`), `PATH.lock` is
flocked for the process lifetime (makes check-unlink-bind race-free), the socket is 0600, a
peer whose `SO_PEERCRED` uid isn't our euid gets 403, a live socket means refuse to start, a
stale one is replaced, a non-socket is never touched, the given path must fit `sockaddr_un`
(checked before anything is created, since the `/proc` alias would bind anyway), the
`SocketGuard` is armed right after bind from an `fstatat` that needs no new fd, and the socket
is unlinked only if it is still our inode. The instructions and whiteboard description state the instance
posture (`server::Instance`: shared + socket path, or private stdio), the sandbox state, and
the archive (on and where, or off).

Under systemd (`contrib/systemd/scry-mcp.service`, a `Type=notify` user unit with
`KillMode=mixed`) `serve` notifies through `src/sd_notify.rs`: `main` takes `NOTIFY_SOCKET` out
of the environment before any thread or worker exists (workers must never inherit it), an
unusable value is a startup error, `READY=1` goes out after `Runtime::start` and once the accept
loop is spawned, `STOPPING=1` when shutdown begins, and a failed send is logged, not fatal. Tests in
`tests/systemd.rs` use a fake notify socket; `common::scry_command()` removes an inherited
`NOTIFY_SOCKET` so test servers never notify a real manager.

The archive (`src/archive.rs`, `--state-dir`; `serve` defaults to
`$XDG_STATE_HOME/scry/<socket-stem>-<hash8>`, `stdio` to none) writes every published board
version and every cell through to disk and loads it at startup. Amy: "the gallery can view,
and the mcp can recall, but we don't try to bring an interpreter back exactly". Never replay
or restore Python state; a notebook's first answered result in a namespace the model hasn't
seen says so and names its cell log. Namespaces are executor state (`Executor::namespace`: a
process-unique id, restart reason, first delivered cell), not part of one `RunOutput`, so a
change seen only by a cancelled call (the server `settle`s it before logging) is reported by
the next answered call; the server tracks what it has told the model (`NotebookState::told`),
and a notice counts as told only when `execute` hands its result to a live, uncancelled
request (`Ack`, committed under the lease), not when the cell finishes. Retention is "keep everything" with manual pruning. The state dir gets the socket
path rules (`socket::open_private_dir`) and an flock on `STATE/lock` (a second process exits
with an error). Board/notebook names go on disk through `archive::encode_name` (injective;
the real name lives in the metadata). Writes are temp+fsync+rename+dir fsync, and a
version's JSON is written last. Cell entries are a single `O_APPEND` write plus `fdatasync`.
An archive write failure fails the tool call and says what wasn't saved. Write-through
order: version saved, then published in memory, then the cell entry. Every cell gets an id
`<notebook>#<n>` (text `Cell:` line plus `_meta["scry/cell"]`), numbered per notebook and
continuing from the log. `--output-dir` is removed (a hidden flag that errors with
directions). The flock belongs to the open file description, and a forked child holds a
copy until exec, so in-process tests that reopen an archive retry briefly
(`tests/archive.rs::reopen`); separate processes don't share descriptors.

Both listeners run on `src/http_serve.rs`, our own accept loop (not `axum::serve`): every
connection task lives in a `JoinSet`, so `stop()` really closes keep-alive and SSE connections
and `Drop` aborts them. Both verbs stop through one `cli::Runtime::shutdown` (the gallery and
`Executor::shutdown` concurrently, then in-flight tool calls; keep them concurrent so Python
doesn't wait out the gallery's grace) on success, error and signals; keep `?` out
of the span between `Runtime::start` and it. Cell calls (both tools) hold a per-notebook lease
(`server::BoardOps`, holders counted under its mutex) from binding and create to publish (and
the cell log append); the lease moves into every blocking archive write
(`server::archive_write`) and comes back when it's done, so a dropped call can't release its
notebook mid-write. Once a cell is numbered, the rest of the call (`ScryServer::run_numbered`)
runs in a task of its own (tracked by `in_flight`) that owns the lease: a dropped call fires
its `stop` token, which cancels the cell like a client cancellation, and the task still
publishes what it saved and logs the cell. Stopping a worker for `notebook_close` or
`restart: true` runs the same way (`drop_notebook_for`), so the reason for the next namespace
is recorded even if the call is dropped mid-teardown. Every post-execution response goes through
`CellReport`, and every response for a numbered cell goes through `ScryServer::conclude`,
which logs it.

The gallery (`--gallery tcp:HOST:PORT|unix:PATH`, `src/gallery.rs`) has its own listener and
router, with `GalleryLimits` (connections, SSE streams, header timeout). Its state is
`board::BoardsView`, a read-only view of the board store with no path to the executor, plus
(with an archive) an `archive::ArchiveReader`, which can only read committed board versions
by name (through `encode_name`, never a path from user input). It
allows GET/HEAD only, checks `Host` against loopback names, the bind host, `--gallery-host`
names and the `--gallery-url` host with the same
`src/authority.rs` rules as MCP (one Host, u16 port, absolute-form must match), and sends a CSP
on every response. Pages load `/gallery/app.js` and `/gallery/style.css`, so keep inline script
and inline event handlers out of them. Raw SVG gets `SVG_CSP` (sandbox). Handlers copy what
they need out of the board store (`svg`/`png` are `Arc`s) and build pages after releasing its
lock. Permalinks (`/gallery/board/{name}/v/{n}`, `/png`, `/svg`) are served from the archive in
`spawn_blocking`; their pages load no script (a version never changes). `--gallery-url` makes
`GalleryLocation::Public`, so tool results link through it (`Gallery:` for the live board,
`Permalink:` for the archived version just saved). It must be at path `/`: pages use
root-relative links. Behind `tailscale serve` use a TCP loopback gallery: a TCP target passes
the browser's Host through; a `unix:` target would be dialed by root-run tailscaled, which the
socket's peer-uid check refuses (README "Sharing the gallery over Tailscale").

The server negotiates both the 2025-11-25 `initialize` handshake and the 2026-07-28 stateless
`server/discover` lifecycle; don't pin a protocol version in `get_info()`.

The crate is a library (`src/lib.rs`) plus a thin CLI (`src/main.rs`, verbs in `src/cli.rs`).
Integration tests in `tests/` drive `ScryServer` in-process over `tokio::io::duplex` and the
real binary over stdio and over the Unix socket (`tests/serve_uds.rs`, using rmcp's
unix-socket client, the code path kaijutsu uses). `rmcp_311` is rmcp 3.11.0 (kaijutsu's
deployed version) pulled from its git release tag. Cargo allows only one semver-compatible
version of a crate per source, so it can't come from crates.io beside 3.16. Keep that test
until kaijutsu's deployed builds move on. `tests/common` has `ServeProcess` and a hand-rolled
HTTP/1.1 client (`http_unix`/`http_tcp`) for header-level tests.

Python never runs in the server process; pyo3's `auto-initialize` is off, so an accidental
`Python::attach` there panics. Each notebook has its own worker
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
posture, computed from config, and `python`/`whiteboard` are annotated destructive and
open-world whatever the sandbox says (it is advisory: allowed libraries can write files and
reach the network). Cells get `--exec-timeout` seconds (default 30;
`python` may pass `timeout_s` up to 3600) before SIGINT. `--max-workers` (default 16) caps
notebooks; `notebook_close` frees a slot (`Executor::drop_notebook` returns `Dropped`; a
lingering worker keeps the slot, and the result says so).


Linux-only for now, by implementation rather than by design (Amy: "leave space for macos").
OS-specific calls live in the files `docs/porting.md` lists; keep new ones there, behind the
functions those files already expose.
