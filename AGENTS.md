# Working on scry-mcp

scry is a whiteboard and scratch space for models, served over MCP. Python is how
a model draws on it: a cell builds SVG, scry renders it to PNG, and the model sees
the result. Judge a change by whether it makes drawing, looking and revising
easier. The notebook runtime, loadouts and archive serve that.

User documentation is in `README.md` and `docs/` (`notebooks.md`, `serving.md`,
`containers.md`, `gallery.md`, `archive.md`, `porting.md`). This file holds what you need to change
the code without breaking a decision. When behavior changes, update the matching
`docs/` page.

## Build and test

```sh
cargo build
cargo test                      # everything
cargo test --test runtime       # one integration file
cargo clippy --all-targets
```

- Write the failing test first.
- `tests/` drives `ScryServer` in-process over `tokio::io::duplex`, and the real
  binary over stdio and the Unix socket (`serve_uds.rs` uses rmcp's unix-socket
  client, the code path kaijutsu uses). `tests/common` has `ServeProcess` and a
  hand-rolled HTTP/1.1 client (`http_unix`/`http_tcp`) for header-level tests.
- Tests that run Python must use the real binary as the worker:
  `WorkerConfig::new(env!("CARGO_BIN_EXE_scry-mcp"))`. In a test, `current_exe()`
  is the test harness, so executor tests belong in `tests/`, not in lib unit tests.
  The exception is failures a real process can't produce on demand (a worker stuck
  in the kernel after SIGKILL). Those use the `cfg(test)` hooks in
  `src/exec/hooks.rs`, from `src/exec/worker_executor/tests.rs`, with fake workers
  built from `tests/common/fake_worker_prelude.py`.
- Tests that spawn the binary use `common::scry_command()`, which points
  `XDG_CONFIG_HOME` at an empty path so your own loadouts don't leak in.
- `rmcp_311` is rmcp 3.11.0, kaijutsu's deployed version, from its git tag. Cargo
  allows one semver-compatible version of a crate per source, so it can't come from
  crates.io beside 3.17. Keep that test until kaijutsu's deployed builds move on.
- Loadout tests skip when a package (matplotlib, scipy, ...) isn't installed. Check
  the output before you call the `plot` or `science` paths tested.

## Where things are

| Path | What it holds |
|---|---|
| `src/main.rs`, `src/cli.rs` | Thin CLI over the library; verbs, startup, shutdown |
| `src/server.rs`, `src/server/` | MCP tools, descriptions, results |
| `src/loadout.rs`, `loadouts/` | Loadout parsing and probing; the built-ins |
| `src/skills.rs` | Loadouts as MCP skills and resources |
| `src/exec/` | `Executor` trait, worker processes, protocol frames, spawner thread |
| `src/worker/` | The hidden `worker` verb: Python, signals, `support.py` |
| `src/render.rs`, `src/display.rs` | SVG checks and rendering; output handling and image budget |
| `src/inspect.rs` | Boxes behind `scry.measure` and `scry.inspect`; the fit check |
| `src/board.rs`, `src/archive.rs` | Board store; on-disk archive |
| `src/gallery.rs`, `src/mcp_http.rs`, `src/http_serve.rs` | Gallery; MCP over HTTP; the accept loop both use |
| `src/socket.rs`, `src/authority.rs` | Socket path rules; `Host` rules |
| `src/sd_notify.rs`, `contrib/systemd/` | systemd readiness; the user unit |
| `Containerfile`, `contrib/podman/` | The image; the Quadlet (`docs/containers.md`) |

## Decisions to keep

Amy made these. Ask before changing one.

- **No TCP listener for MCP.** "never. let someone talk us into it later"
- **"a scry process has one namespace."** `serve` hands out clones of one
  `ScryServer`. Never build state per request or per client. To partition, run
  another process.
- **Archive, don't restore.** "the gallery can view, and the mcp can recall, but we
  don't try to bring an interpreter back exactly". Never replay cells or restore
  Python state.
- **Keep everything.** scry never deletes from the archive. Pruning is manual.
  `whiteboard_delete` only writes a marker.
- **A bare `scry-mcp` prints help and exits non-zero.** Serving takes a verb.
- **Linux-only for now, by implementation rather than design.** "leave space for
  macos". Keep OS-specific calls in the files `docs/porting.md` lists, behind the
  functions those files already expose.

## Tools and results

- `tools/list` order: `notebook_close`, `scry_cell`, `whiteboard_delete`,
  `whiteboard_list`, `whiteboard_view`, `whiteboard_write`.
- `scry_cell` was called `python`, which collides with the host's interpreter in
  shells that run MCP tools as commands. `call_tool` still accepts the old name;
  don't list it (a second copy of the schema would break the budget below).
- `whiteboard_write` is a cell on notebook `name` through the same path as
  `scry_cell` (`ScryServer::execute`). `alt` is embedded as `<desc>` in the SVG and as
  an iTXt Description chunk in the PNG. Its result doesn't repeat the SVG.
- `whiteboard_view` and `whiteboard_list` (`src/server/boards.rs`) only read. They
  take no lease and never start a worker, so they can't wait behind a cell; disk
  reads go in `spawn_blocking`.
- Schema prose costs every client context. `tools/list` for a default private
  stdio server stays under 6 KB (`tools_list_fits_the_prose_budget`). A
  description is one to three plain sentences. In the types behind the
  `outputSchema`, use `//` unless a model needs the line.
- `scry_cell` returns `structuredContent` matching its declared `outputSchema`
  (`server::PythonResult`).
- Text for models comes in layers: tool descriptions (some clients show only
  these, and tool search may match only them, so each says "scry"), the
  instructions, then the guides, which `scry.guide()` shows in any client. Put
  detail in the guides. The sandbox, sharing and archive posture stays in the
  instructions.
- Descriptions and instructions are computed from config in `ScryServer::new`.
  Sandbox, archive and sharing posture is stated once, in the instructions; on a
  shared instance (`server::Instance`) each tool description also carries one
  short warning. Never tell a model something the config makes untrue.
- `scry_cell` and `whiteboard_write` are annotated destructive and open-world whatever the
  sandbox says, because allowed libraries can write files and use the network.
- SVG is checked as well-formed XML before rendering, so an unescaped `&` or a `--`
  in a comment gets a clear parse error. Entity declarations are refused in the
  document and in embedded SVG images; usvg would expand them without a size limit.
  `render::guarded_images` must cover every type usvg's own resolver parses as SVG.
- `fonts/` is compiled in and loaded before system fonts, so `sans-serif` and
  `monospace` look the same everywhere (`serif` uses the system's, if any). The
  result says when a font is swapped or a character is in no font
  (`render::Raster::notes`), but not when the author's list had a generic family.
- `scry.measure`, `scry.inspect` and the fit check share `render::parse`, so they
  agree with what is drawn. The first two run in the worker, where fonts load on
  first use; the check runs in the server, so bound its cost.
  Expose capabilities to Python, not usvg's types.
- A wrong fit note costs more than a missed one. When changing `inspect::check`,
  add to `ordinary_drawings_get_no_notes` and try it on real SVG files.
- A board record exists only once something is published to it, and its size is the
  image's. `width` and `height` only set `WIDTH` and `HEIGHT` in the cell.
- `whiteboard_delete` takes the notebook's lease, and the marker write and the
  removal from memory run in one task, so a dropped call can't split them. It
  doesn't touch the worker. `AppState::deleted` (changed only under the board
  store's write lock) keeps the highest version each deletion covers.
- `src/display.rs` fits images to kaijutsu's inline budget: 5 MiB per image, 12 MiB
  and 8 images per result. It downscales or omits, always with a note naming the
  archived original.
- Don't pin a protocol version in `get_info()`. The server negotiates both the
  2025-11-25 `initialize` handshake and the 2026-07-28 `server/discover` lifecycle.

## Loadouts

- A loadout is a directory that is also a valid Agent Skill: `SKILL.md`,
  `loadout.toml`, optional `prelude.py` and `examples/*.py`. Built-ins are compiled
  in with `include_str!`.
- `src/skills.rs` serves the usable ones as `skill://scry/<name>/SKILL.md` plus
  their examples, through the Skills extension and as plain resources. Reads look a
  URI up in a fixed map, never on disk. An unusable loadout has no skill, but the
  instructions still list it with its reason.
- A new built-in needs examples and an entry in `BUILTINS`; a unit test compares
  that list to the tree, and `tests/runtime.rs` runs every example.
- User loadouts come from `$XDG_CONFIG_HOME/scry/loadouts` and `--loadouts DIR`.
  They override by name (logged). A malformed one stops startup, naming the file.
- `cli::probe_loadouts` starts one worker per loadout at startup. An unavailable
  loadout stays listed with its reason, never hidden.
- Under the sandbox the allowlist is `allow` plus preloaded top-level names.
  `imports = "open"` is refused in both `LoadoutSet::status` and
  `WorkerExecutor::check_spec`, so no caller can skip it.
- A notebook is bound to its loadout at creation (`Executor::notebook_loadout`).
  Naming another is an error unless `restart: true`.
- Library-specific display belongs in a prelude (`__scry_post_cell__`,
  `scry.register_formatter`). Rust knows nothing about matplotlib.

## Workers

- Python never runs in the server process. pyo3's `auto-initialize` is off, so a
  stray `Python::attach` there panics. Each notebook has its own `scry-mcp worker`.
- Protocol frames travel on a socketpair passed as fd 0. The worker moves it to a
  private close-on-exec fd before Python starts, then points fd 0 at /dev/null. Fds
  1 and 2 are pipes the server reads, so cell output can't corrupt the protocol and
  survives a crash.
- Interrupts are `sigqueue(SIGINT, cell_id)`. The worker's own SA_SIGINFO handler
  (`src/worker/signals.rs`) raises KeyboardInterrupt only for the running cell.
  After a grace period the server SIGKILLs the process group.
- Only the task driving a cell signals or reaps its worker. `interrupt()`, client
  cancellation and dropped `run()` futures notify that task. This keeps signals from
  reaching a reaped, possibly reused pid.
- Workers are forked from one long-lived thread (`src/exec/spawner.rs`) because
  PDEATHSIG follows the forking *thread*. A requester that gives up drops its
  `Pending`: a queued job is skipped, and a child forked for nobody is killed with
  its group and reaped. Until a child is a `Worker`, `Forked` owns it with the spawn
  claim, so a setup failure never frees the name while a process may remain.
- A worker not reaped within `REAP_TIMEOUT` of SIGKILL *lingers*: a background task
  keeps waiting, and its name and slot stay reserved. `shutdown()` reports it as
  `abandoned`, never `closed`. `Executor::drop_notebook` returns `Dropped`, and the
  `notebook_close` result says when a slot is still taken.
- The sandbox replaces the namespace's `__import__` with an allowlist check that
  calls the real importer, and stubs out open/exec/eval/compile/input/breakpoint.
  Touch nothing process-wide, so libraries keep importing normally. It is advisory.

## Cell calls, leases and dropped requests

- Cell calls hold a per-notebook lease (`server::BoardOps`, holders counted under
  its mutex) from binding and creation through publishing and the cell log append.
  The lease moves into each blocking archive write (`server::archive_write`) and
  comes back when it's done, so a dropped call can't release its notebook mid-write.
- Once a cell is numbered, `ScryServer::run_numbered` runs in its own task (tracked
  by `in_flight`) that owns the lease. Dropping the call fires its `stop` token,
  which cancels the cell like a client cancellation. The task still publishes what
  it saved and logs the cell. Stopping a worker for `notebook_close` or
  `restart: true` works the same way (`drop_notebook_for`), so the reason for the
  next namespace is always recorded.
- Every post-execution response goes through `CellReport`, and every response for a
  numbered cell goes through `ScryServer::conclude`, which logs it.
- Namespaces are executor state (`Executor::namespace`: a process-unique id, restart
  reason, first delivered cell), not part of one `RunOutput`. A change seen only by a
  cancelled call (the server `settle`s it before logging) is reported by the next
  answered call. `NotebookState::told` tracks what the model knows. A notice counts
  as told only when `execute` hands its result to a live, uncancelled request
  (`Ack`, committed under the lease), not when the cell finishes.

## Archive

- `--state-dir`; `serve` defaults to `$XDG_STATE_HOME/scry/<socket-stem>-<hash8>`,
  `stdio` to none. The directory gets the socket path rules
  (`socket::open_private_dir`) and an flock on `STATE/lock`.
- Order: save the version, publish it in memory, then append the cell entry. A
  failed write fails the tool call and says what wasn't saved.
- `boards/<enc>/deleted` records the highest version number reserved when the
  board was deleted. A board is hidden while its latest committed version is no
  higher, so committing a new version is what brings it back. Don't add a step
  that removes the marker.
- Older versions recorded the canvas as the board's size. Anything that shows a size
  from `VersionMeta` must call `take_image_size` first.
- Files are temp + fsync + rename + directory fsync, with a version's JSON last
  because it commits the version. Cell entries are one `O_APPEND` write plus
  `fdatasync`.
- Names go on disk through `archive::encode_name` (injective). The real name is in
  the metadata. Outputs are `notebooks/<enc>/outputs/<cell>-<k>.<ext>`.
- Every cell gets an id `<notebook>#<n>` (the `Cell:` line and
  `_meta["scry/cell"]`), continuing from the log after a restart.
- The flock belongs to the open file description, and a forked child holds a copy
  until exec. In-process tests that reopen an archive retry briefly
  (`tests/archive.rs::reopen`).
- `--output-dir` is a hidden flag that errors with directions.

## MCP over the Unix socket

- `serve` runs rmcp's `StreamableHttpService` stateless with JSON responses.
- `mcp_http::request_guard` applies our Host and Origin rules before rmcp: any
  Origin gets 403, exactly one loopback Host is required, and an absolute-form
  authority must match it. rmcp's own checks let repeated Hosts, `localhost:abc` and
  foreign absolute-form targets through (see the canary in `tests/serve_uds.rs`).
- `src/socket.rs` holds the rules shared with `unix:` galleries. The module comment
  lists them all, and `docs/serving.md` explains them. In short:
  - The path is walked from `/` with `O_PATH|O_NOFOLLOW`: no symlinks, no `..`.
    Every ancestor is root- or euid-owned and not group/world-writable unless
    sticky. The parent is ours, and created 0700 if missing.
  - After that, everything goes through the directory fd (`*at` calls; bind and
    connect via `/proc/self/fd/N/NAME`). The given path must fit `sockaddr_un`,
    checked before anything is created.
  - `PATH.lock` stays flocked for the process lifetime, which makes
    check-unlink-bind race-free. A live socket means refuse to start, a stale one is
    replaced, and a non-socket is never touched.
  - The socket is 0600, and a peer whose `SO_PEERCRED` uid isn't our euid gets 403.
  - `SocketGuard` is armed right after bind, from an `fstatat` that needs no new fd.
    The socket is unlinked only if it is still our inode.

## Listeners and shutdown

- Both listeners run on `src/http_serve.rs`, not `axum::serve`. Every connection
  task lives in a `JoinSet`, so `stop()` really closes keep-alive and SSE
  connections, and `Drop` aborts them.
- Both verbs stop through `cli::Runtime::shutdown` on success, error and signals: the
  gallery and `Executor::shutdown` concurrently, then in-flight tool calls. Keep them
  concurrent so Python doesn't wait out the gallery's grace. Keep `?` out of the span
  between `Runtime::start` and it.
- `main` takes `NOTIFY_SOCKET` out of the environment before any thread or worker
  exists, so workers never inherit it. `READY=1` goes out after `Runtime::start`,
  once the accept loop is spawned. An unusable value stops startup; a failed send is only
  logged. `common::scry_command()` also removes it, so test servers never notify a
  real service manager.

## Gallery

- `--gallery tcp:HOST:PORT|unix:PATH` has its own listener, router and
  `GalleryLimits` (connections, SSE streams, header timeout). Its state is
  `board::BoardsView`, read-only with no path to the executor, plus an
  `archive::ArchiveReader` that reads committed versions by name through
  `encode_name`, never a path from user input.
- GET and HEAD only. `Host` is checked with the same `src/authority.rs` rules as MCP,
  against loopback names, the bind host, `--gallery-host` and the `--gallery-url`
  host.
- Every response has a CSP. Pages load `/gallery/app.js` and `/gallery/style.css`, so
  keep inline script and inline event handlers out. Raw SVG gets `SVG_CSP`
  (sandboxed).
- Copy what a handler needs out of the board store (`svg` and `png` are `Arc`s) and
  build the page after releasing its lock.
- Permalinks (`/gallery/board/{name}/v/{n}`, plus `/png` and `/svg`) come from the
  archive in `spawn_blocking`. Their pages load no script, since a version never
  changes.
- `--gallery-url` makes `GalleryLocation::Public`, so tool results link through it.
  It must be at path `/`, because pages use root-relative links. Behind `tailscale
  serve` use a TCP loopback gallery: root-run tailscaled would fail the `unix:`
  socket's peer-uid check (`docs/gallery.md`).
