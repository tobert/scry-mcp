<p align="center">
  <img src="images/banner.png" alt="scry — computational scrying glass" width="800">
</p>

Computational scrying glass — an MCP server that lets Claude generate SVG visuals via Python code, render them to PNG, and serve them in a live web gallery.

It serves MCP over stdio (`scry-mcp stdio`) or over Streamable HTTP on a Unix
domain socket (`scry-mcp serve`). The gallery is optional, read-only, and has
its own listener.

## Architecture

<img src="images/example-architecture.png" alt="scry-mcp architecture diagram" width="800">

## Tools

**`whiteboard`** — Execute Python code to generate SVG visuals on a named board. Call `svg('<svg>...</svg>')` to set content. Variables persist between calls.

**`whiteboard_list`** — List all active boards with thumbnails, URLs, and metadata.

## Requirements

- **Rust** 1.89+ (edition 2024)
- **Python 3.x** with development headers (PyO3 embeds CPython at build time)
- **System fonts** — resvg uses fontdb to load system fonts for text rendering
- **Linux.** Worker process management uses Linux-specific APIs (`prctl(PR_SET_PDEATHSIG)`, `pipe2`, `sigqueue`); other platforms fail to build with an explicit error.

Built and tested on **Arch Linux** (kernel 7.2, Python 3.14). Should work on other Linux distros; reports welcome.

## Install

```
cargo install scry-mcp
```

Or build from source:

```
git clone https://github.com/tobert/scry-mcp
cd scry-mcp
cargo build --release
```

On Debian/Ubuntu you may need `python3-dev` for PyO3:

```
sudo apt install python3-dev
```

### Add to Claude Code

```
claude mcp add -s user scry -- /path/to/scry-mcp stdio --gallery tcp:127.0.0.1:3333
```

Or if installed via `cargo install`:

```
claude mcp add -s user scry -- scry-mcp stdio --gallery tcp:127.0.0.1:3333
```

Or manually add to your MCP config:

```json
{
  "mcpServers": {
    "scry": {
      "command": "scry-mcp",
      "args": ["stdio", "--gallery", "tcp:127.0.0.1:3333"]
    }
  }
}
```

## Usage

Once configured, ask Claude to use the whiteboard tool:

> "Draw a red circle on a white background using the whiteboard tool"

With `--gallery tcp:127.0.0.1:3333`, the gallery is live at http://localhost:3333/gallery/. It auto-refreshes via SSE when boards update.

### CLI

scry-mcp runs as a verb. A bare `scry-mcp` prints help and exits non-zero; it
never starts an MCP server on its own.

```
scry-mcp stdio [OPTIONS]   Serve MCP over stdin/stdout (one client, which spawns scry)
scry-mcp serve [OPTIONS]   Serve MCP (Streamable HTTP, path /mcp) on a Unix socket

serve only:
      --socket <PATH>                Unix socket to serve MCP on [default: $XDG_RUNTIME_DIR/scry/mcp.sock]

both verbs:
      --gallery <SPEC>               Serve the read-only web gallery: tcp:HOST:PORT (e.g. tcp:127.0.0.1:3333,
                                     tcp:[::1]:3333) or unix:PATH. Omit to run without a gallery
      --output-dir <OUTPUT_DIR>      Directory to write PNG/SVG output files. Created if it doesn't exist
      --no-sandbox                   Turn off the advisory sandbox: unrestricted imports and the normal builtins
      --exec-timeout <EXEC_TIMEOUT>  Seconds a cell may run before it is interrupted [default: 30]
      --max-workers <MAX_WORKERS>    Most notebooks at once; each has its own Python worker process [default: 16]
```

> **Upgrading:** earlier versions served MCP on stdio with no verb. Existing
> configs must add `stdio` as the first argument (`scry-mcp stdio ...`). The
> gallery flags `--address`/`--port` are replaced by `--gallery tcp:HOST:PORT`.

### Serving on a Unix socket

`scry-mcp serve` serves MCP over Streamable HTTP at `http://localhost/mcp` on
a Unix domain socket, by default `$XDG_RUNTIME_DIR/scry/mcp.sock`. If
`XDG_RUNTIME_DIR` is unset, pass `--socket`; scry won't fall back to a shared
directory like /tmp. It runs stateless (no `Mcp-Session-Id`) with plain JSON
responses, and answers both the 2026-07-28 `server/discover` lifecycle and the
2025-11-25 `initialize` handshake. It stops on SIGINT or SIGTERM: it stops
accepting, lets in-flight requests finish for 5 seconds, cancels what is
still running, closes every remaining connection, stops its Python workers and
gallery, and removes its sockets. `stdio` does the same on SIGINT/SIGTERM or
when the session ends, with or without an error.

**One process, one namespace.** Every client connected to the socket shares
the same boards and the same Python state. One agent can read and change what
another ran. The server instructions and the `whiteboard` tool description say
so and name the socket, so a model knows before its first call. To keep work
apart, run another `scry-mcp serve` on another socket. **Don't put private
material (secrets, credentials, personal data) on a shared instance.**

Socket safety:

- The path must not contain symlinks or `..`. scry walks it from `/` one
  directory at a time without following symlinks, so what it checks is what
  it uses. If your runtime directory is reached through a symlink, give the
  real path; the error names it.
- Every directory above the socket's must be owned by root or by you and must
  not be group- or world-writable, unless it is sticky like `/tmp`. Inside a
  shared sticky directory, the directory scry uses must be yours. Otherwise
  another user could rename part of the path and put their own directory in
  its place.
- The socket's own directory must belong to you and must not be group- or
  world-writable. scry creates it with mode 0700 if it doesn't exist (its
  parent must exist). Otherwise scry refuses to start.
- After those checks scry holds the directory open and does everything
  through that descriptor: it opens the lock, inspects and removes a stale
  socket, and binds and probes through `/proc/self/fd/N/NAME` (Linux has no
  `bindat`, so `/proc` must be mounted). The socket is chmodded through its own
  descriptor and is never reached through a symlink.
- scry holds an exclusive lock on `PATH.lock` beside the socket while it
  runs, so two scry processes can't claim the same socket. The lock file is
  left in place.
- If something is already listening on the path, scry exits with an error. A
  stale socket that nothing is listening on is removed and replaced, and the
  log says so. A path that isn't a socket, or a socket owned by another user,
  is never touched; scry exits with an error.
- The socket path must fit in a Unix socket address (at most 107 bytes),
  since that is the path clients connect to. A longer one is refused before
  anything is created.
- At shutdown, or if startup fails after the bind, scry removes the socket
  only if the name is still the socket it bound. Right after binding, scry
  reads the new socket's identity with a directory-relative `fstatat`, which
  needs no new file descriptor, so even running out of descriptors after
  the bind still cleans up. The one exception: if that `fstatat` itself
  fails, or finds something other than a socket of yours, scry can't tell
  the socket from one someone else put there, so it leaves it in place and
  says so as it exits. (Another process running as you could swap the name
  between the identity check and the unlink; it could also just run code as
  you.)
- scry checks every request itself before it reaches the MCP handler (rmcp's
  own checks stay on behind it). Any `Origin` header gets 403, whatever its
  value (`null` and empty included), so no browser page can talk to it. There
  must be exactly one `Host` header, naming `localhost`, `127.0.0.1` or
  `[::1]` with an optional port (0 to 65535), and an absolute-form request
  target must name the same host and port. Tests send real tool calls with
  refused headers and check that nothing ran.

#### kaijutsu

```toml
[servers.scry]
transport = "unix_socket"
socket = "/run/user/1000/scry/mcp.sock"   # absolute path; url defaults to http://localhost/mcp
```

#### Why there is no TCP listener for MCP

scry runs arbitrary Python as your user. With `--no-sandbox` that is a full
interpreter: files, network, subprocesses. A Unix socket in a private directory
is reachable only by your uid, and scry checks that for every connection. scry
has no TCP option, so exposing it on a network port has to be something you set
up yourself, knowingly, outside scry. For example, to reach a remote scry
through SSH:

```
ssh -L /run/user/1000/scry-remote.sock:/run/user/1000/scry/mcp.sock remotehost
```

Or, on a machine where you accept the risk, `socat
TCP-LISTEN:7777,bind=127.0.0.1,fork UNIX-CONNECT:$XDG_RUNTIME_DIR/scry/mcp.sock`.
Anything that can connect to that port can run code as you. The forwarded
requests are still checked: `Host` must be a loopback name, and any `Origin` is
refused.

### Gallery

`--gallery tcp:HOST:PORT` or `--gallery unix:PATH` serves a live, read-only web
view of the boards on its own listener, apart from MCP. It is available on both
verbs. Port 0 picks a free port, and tool results report the actual address.
Tool results say where to view each board: an `http://` URL for TCP, or the
socket path and URL path for `unix:` (e.g. `curl --unix-socket PATH
http://localhost/gallery/`).

The gallery has no access to the Python executor. Its handlers get a read-only
view of the board store. Hardening:

- GET and HEAD only; every other method gets 405.
- There must be exactly one `Host` header, naming `localhost`, `127.0.0.1`,
  `[::1]` or the configured bind host, with an optional port (0 to 65535); an
  absolute-form request target must name the same host and port. Anything
  else gets 403. This blocks DNS rebinding. (The same rules as the MCP
  endpoint, with a different list of names.)
- Pages carry a Content-Security-Policy with no inline script (`script-src
  'self'`; the live-reload script is `/gallery/app.js`), plus
  `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`.
- Raw SVG (`/gallery/board/NAME/svg`) is model-generated and can contain
  `<script>`. It is served with `Content-Security-Policy: default-src 'none';
  style-src 'unsafe-inline'; img-src data:; sandbox`, so it can't run script on
  the gallery's origin.
- A `unix:` gallery follows the same socket rules as the MCP socket, on its own
  path.
- It shares a process with MCP, so it is bounded: at most 64 connections (past
  that it stops accepting until one closes), at most 32 live-reload (SSE)
  streams (past that `/gallery/events` answers 503), and 10 seconds to send a
  request head or, on an idle keep-alive connection, the next one. Pages are
  built after copying what they need out of the board store, so a slow reader
  never holds up a whiteboard call.

The gallery shows every board to anyone who can reach it. Bind TCP galleries to
loopback (scry logs a warning otherwise).

### Protocol

scry-mcp speaks both MCP lifecycles that [rmcp](https://crates.io/crates/rmcp)
supports: the `initialize` handshake (protocol versions 2024-11-05 through
2025-11-25) and the stateless 2026-07-28 lifecycle (`server/discover` plus
per-request metadata). The version is negotiated per client.

## Python Environment

Each board is a notebook: a persistent Python namespace running in **its own
worker process** (`scry-mcp worker`, an internal verb the server spawns). The
server process itself never starts Python; it only renders SVG and serves the
gallery. Workers are isolated from each other, so one board's imports,
crashes, or runaway loops can't affect another, and boards run in parallel.
Calls to the same board run one at a time, in the order they arrive, from
every client of the server: each call creates (if needed), runs, renders and
publishes before the next starts, so the board always shows the latest cell's
image and its history is in execution order.

Rendering runs off the async threads. resvg has no complexity budget of its
own: the 8192 px cap bounds the canvas, not the work, so a pathological SVG
(huge path counts, deep filter chains) can still take a long time to render
and holds up later calls to that board meanwhile.

Every namespace has these pre-imported:

`math`, `random`, `json`, `re`, `textwrap`, `itertools`, `functools`, `collections`, `colorsys`, `hashlib`, `string`, `dataclasses`

`WIDTH` and `HEIGHT` are set to board dimensions (default 800x600). Output
written to stdout or stderr, by Python, C extensions, or subprocesses, is
returned with the result (up to 1 MiB per stream; the rest is counted and
reported as truncated). Standard input is `/dev/null`.

### Sandbox

The sandbox is **on by default** and **advisory**: it prevents mistakes, not
attacks. Python always runs with the server's user privileges; use a VM or
container for real isolation.

- **On** (default): `import` accepts only the modules listed above (`import math`
  and `from collections import Counter` work; `import os` fails with an
  `ImportError` naming the allowlist). `open`, `exec`, `eval`, `compile`, `input`
  and `breakpoint` raise `PermissionError`. The import check applies only to the
  notebook's own code, so libraries keep importing what they need internally.
- **Off** (`--no-sandbox`): normal Python. Any installed module (numpy,
  matplotlib, ...) can be imported, and files, network, and subprocesses are
  available.

The tool description and server instructions state which mode is active, so
models aren't told something untrue.

### Timeouts, interrupts, and restarts

A cell that runs longer than `--exec-timeout` seconds (default 30) gets SIGINT,
which raises `KeyboardInterrupt`. The board survives with its state. A cell that
ignores the interrupt for 3 more seconds has its worker's whole process group
(including subprocesses it started) killed. That board's Python state is lost.
The next call to it starts a fresh interpreter, and its result says plainly that
the board was restarted. The same applies if a worker crashes, even while idle
between calls. The board's last rendered image is kept either way. When a client
cancels a call, that call's cell gets the same treatment: it is skipped if it was
still queued, and otherwise interrupted, then killed if it ignores the interrupt.
A call cancelled while its board's worker is still starting doesn't run; the
worker finishes starting and the next call uses it.

An interrupted cell's result says an interrupt was requested and whether the
cell stopped (with its traceback) or caught the interrupt and returned. Either
way its `svg()` output is discarded and the board keeps its Python state.

The default of 30 s keeps the deadline plus the grace period under the common
60 s client request timeout. That way the model gets scry's explanation rather
than a bare client timeout while the cell keeps spinning.

When the client ends the session, or scry gets SIGTERM or SIGINT, scry
shuts down in steps, each with its own bound. These add up; there is no
single overall deadline:

1. MCP stops. `stdio`, session ended: rmcp gives calls in flight up to 5 s.
   `stdio`, signal: no wait. `serve`, signal: the socket stops accepting,
   requests in flight get up to 5 s to finish, then they are cancelled
   (their cells interrupted) and get up to 2 s more to answer, then any
   connection still open is closed.
2. The gallery, if any, stops: requests get up to 2 s, then its connections
   are closed and its socket removed.
3. The workers stop: running cells are interrupted, those that don't stop
   are killed, and workers are reaped. This step gets 10 s, except 2 s for
   `stdio` after a signal, since MCP stdio clients send SIGKILL soon after
   SIGTERM. A worker still not done when it runs out is left to die with
   scry (`PR_SET_PDEATHSIG`), and the log names it.
4. Tool calls still unwinding get up to 2 s to send their results.

So the worst cases are about 19 s for `stdio` after the session ends, 6 s
for `stdio` after a signal, and 21 s for `serve` after a signal; normally
each step finishes at once. `serve` removes its MCP socket last. With a
gallery, a `stdio` client's SIGKILL can land before step 3 is done; the
workers still die with scry, and a `unix:` gallery's socket is left behind
until the next start removes it as stale.

`--max-workers` (default 16) caps the number of boards. Creating one more fails
with an error that lists the existing boards; nothing is evicted. Workers die
with the server (`PR_SET_PDEATHSIG`), even if it is killed with SIGKILL.

Killing a worker means SIGKILL to the worker itself and to its process group.
**A process group is not containment**: a subprocess that starts its own
session or group (`setsid`, `start_new_session=True`, most daemons) escapes
that kill, and subprocesses also outlive a server that dies abruptly. Run
scry in a container or a systemd scope (a cgroup) if every descendant must
go when scry does.

## Examples

All of these were generated by Claude using scry's `whiteboard` tool.

### Data Visualization

<img src="images/example-dataviz.png" alt="bar chart example" width="800">

### Generative Art

<img src="images/example-generative.png" alt="golden ratio spirograph" width="800">

### Simulation

<img src="images/example-gameoflife.png" alt="Conway's Game of Life" width="800">
