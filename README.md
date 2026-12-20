<p align="center">
  <img src="images/banner.png" alt="scry — computational scrying glass" width="800">
</p>

Computational scrying glass — an MCP server that gives models persistent Python notebooks, each on a *loadout* of preloaded modules (stdlib for drawing, matplotlib, the scientific stack, or your own), with rich display output, SVG boards rendered to PNG, an on-disk archive, and a live web gallery.

It serves MCP over stdio (`scry-mcp stdio`) or over Streamable HTTP on a Unix
domain socket (`scry-mcp serve`). The gallery is optional, read-only, and has
its own listener.

## Architecture

<img src="images/example-architecture.png" alt="scry-mcp architecture diagram" width="800">

## Tools

**`python`** `{notebook, code, loadout?, timeout_s?, restart?}` — Run Python in a named, persistent notebook, Jupyter-style: the last expression's value is displayed, `display(obj)` shows rich output, and `svg(markup)` publishes the notebook's board. A new notebook is bound to `loadout` (default: `--default-loadout`). Returns text and images, plus `structuredContent` matching the tool's declared `outputSchema` (see [The python tool](#the-python-tool)).

**`whiteboard`** `{name, code, width?, height?, alt?}` — Run Python that calls `svg('<svg>...</svg>')` to draw on a named board, rendered to PNG, with optional alt text. A board is a notebook (a new one is on the default loadout), so variables persist between calls, and `python` and `whiteboard` calls on the same name share one namespace.

**`notebook_close`** `{notebook}` — Stop a notebook's worker and free its slot. Its Python state is gone; its archive and board are kept.

**`whiteboard_list`** — List all boards, including those loaded from the archive, with thumbnails, versions, URLs, and metadata.

Every result for a numbered cell starts with its cell id, `Cell: <notebook>#<n>` (also in the result's `_meta` as `scry/cell`, with the loadout), so clients sharing a server can tell whose cell is whose. (Errors before a cell gets a number, such as bad arguments, a worker that won't start, or a cancel before the cell ran, have none.)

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

Once configured, ask the model to use scry:

> "Draw a red circle on a white background using the whiteboard tool"

> "Using scry's plot loadout, chart the first 20 Fibonacci numbers on a log scale"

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
      --gallery-host <NAME>          Also answer to this Host name (repeatable; a DNS hostname, no port)
      --gallery-url <URL>            The gallery's public base URL for links (http/https, path /); its
                                     host is answered to as well. See "Sharing the gallery over Tailscale"
      --state-dir <PATH>             Archive every cell and board version here, and load it at startup
                                     [default for serve: $XDG_STATE_HOME/scry/<socket-stem>-<hash8>;
                                     for stdio: no archive]
      --no-sandbox                   Turn off the advisory sandbox: unrestricted imports and the normal builtins
      --exec-timeout <EXEC_TIMEOUT>  Seconds a cell may run before it is interrupted [default: 30]
      --max-workers <MAX_WORKERS>    Most notebooks at once; each has its own Python worker process [default: 16]
      --loadouts <DIR>               A directory of loadouts (repeatable; later ones win). See "Loadouts"
      --default-loadout <NAME>       The loadout of a new notebook when a call names none, and of every new
                                     whiteboard board [default: svg]
```

> **Upgrading:** earlier versions served MCP on stdio with no verb. Existing
> configs must add `stdio` as the first argument (`scry-mcp stdio ...`). The
> gallery flags `--address`/`--port` are replaced by `--gallery tcp:HOST:PORT`.
> **`--output-dir` is removed.** It wrote only each board's latest image, and
> boards with similar names overwrote each other's files. The archive keeps
> every version under `STATE/boards/`, and every result that publishes a
> board names its files (`PNG:` / `SVG:` lines). Pass `--state-dir PATH` instead (`serve` archives by
> default). `--output-dir` now fails at startup with a message saying so.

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

### Running as a systemd user service

[`contrib/systemd/scry-mcp.service`](contrib/systemd/scry-mcp.service) runs
`scry-mcp serve --socket %t/scry/mcp.sock` (that is,
`$XDG_RUNTIME_DIR/scry/mcp.sock`) from `~/.cargo/bin` as a user service:

```
cargo install --path .
cp contrib/systemd/scry-mcp.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now scry-mcp.service
journalctl --user -u scry-mcp -f      # scry logs to stderr
```

The unit's comments explain each setting. In short:

- `Type=notify`: scry sends `READY=1` (with a `STATUS=` naming the socket)
  once the socket is serving and every loadout has been probed, so a unit
  ordered `After=scry-mcp.service` starts when scry can actually answer.
  `STOPPING=1` is sent when shutdown begins. scry removes `NOTIFY_SOCKET`
  from its environment at startup, so Python workers never inherit it. A
  `NOTIFY_SOCKET` scry can't use (not an absolute path or `@abstract` name)
  stops startup; a notification that can't be sent is logged as an error
  and scry keeps serving (systemd then times the start out).
- `KillMode=mixed` with `TimeoutStopSec=30`: SIGTERM reaches only scry,
  which drains, interrupts and reaps its own workers (about 21 s at worst,
  see [Timeouts](#timeouts-interrupts-and-restarts)); the cgroup-wide
  SIGKILL that follows catches anything a cell started that escaped its
  process group.
- `Restart=on-failure`: after a crash or SIGKILL, the next start replaces
  the stale socket and reopens the same archive.
- No socket activation: scry checks the socket path and holds its lock
  itself.
- The sandbox stays on in the example. A commented `ExecStart` shows the
  `--no-sandbox` variant.

Things to know before you enable it:

- **One shared namespace, code execution as you.** Every client allowed to
  connect (your uid only) shares the same boards and Python state, and runs
  code as you, with the sandbox or without it. Don't put secrets in it.
- **Browsers are refused.** Any `Origin` header gets 403, and `Host` must be
  `localhost`, `127.0.0.1` or `[::1]`.
- **Restarts keep the archive, not Python.** Boards and cell logs survive
  (`$XDG_STATE_HOME/scry/mcp-<hash8>`, by default under `~/.local/state`;
  the same archive a plain `scry-mcp serve` on that socket uses). Every notebook starts again with an
  empty namespace, and its first result says so and names its cell log.

kaijutsu's `mcp.toml` (give the socket path literally; don't assume `~` or
`$XDG_RUNTIME_DIR` are expanded):

```toml
[servers.scry]
transport = "unix_socket"
socket = "/run/user/1000/scry/mcp.sock"   # /run/user/<your uid>/scry/mcp.sock
url = "http://localhost/mcp"              # the default; shown for clarity
```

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
  `[::1]`, the configured bind host, a `--gallery-host` name or the
  `--gallery-url` host, with an optional port (0 to 65535); an absolute-form
  request target must name the same host and port. Anything else gets 403.
  This blocks DNS rebinding. (The same rules as the MCP endpoint, with a
  different list of names.)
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

With an archive, every version has a permalink:
`/gallery/board/NAME/v/N` (a page), `/gallery/board/NAME/v/N/png` and
`/gallery/board/NAME/v/N/svg`. They are read from the archive on disk and
never change, so they are what to share; the board page
(`/gallery/board/NAME`) always shows the latest version and links to its
permalink. Tool results that publish an archived version carry it (a
`Permalink:` line, and `board.permalink` in the `python` tool's
`structuredContent`). A name is looked up only through the archive's own name
encoding, never as a path, and only versions whose metadata is written are
served; anything else is 404, as are all permalinks when there is no archive.

The gallery shows every board to anyone who can reach it. Bind TCP galleries to
loopback (scry logs a warning otherwise).

### Sharing the gallery over Tailscale

[`tailscale serve`](https://tailscale.com/kb/1247/funnel-serve-use-cases) can put the gallery on
your tailnet over HTTPS, with a certificate for the machine's MagicDNS name. MCP
stays on its local socket; only the gallery is exposed. Give the gallery a
loopback TCP listener and tell scry its public URL:

```sh
scry-mcp serve --gallery tcp:127.0.0.1:3333 \
  --gallery-url https://box.tailnet-1234.ts.net:8443/
tailscale serve --bg --https=8443 http://127.0.0.1:3333
```

`box.tailnet-1234.ts.net` is the machine's MagicDNS name (`tailscale status
--json` shows it as `Self.DNSName`; leave off its trailing dot). Tool results
then link to `https://box.tailnet-1234.ts.net:8443/gallery/board/NAME` (the
latest version) and to the permalink of the version just saved, which is the
link to paste into Slack. `tailscale serve status` shows what is shared, and
`tailscale serve --https=8443 off` stops it.

How the pieces fit (checked against tailscale 1.104's source,
`ipn/ipnlocal/serve.go`):

- For a TCP target, `tailscale serve` passes the browser's `Host`
  (`box.tailnet-1234.ts.net:8443`) through to scry, which refuses names that
  aren't on its list. The `--gallery-url` host is put on the list (scry logs
  it). Add any other name browsers will use with `--gallery-host NAME`.
- The gallery needs a port of its own. Its pages link to `/gallery/...` from
  the root, so mounting it under a path (`--set-path`) would break them, and
  scry refuses a `--gallery-url` with a path other than `/`.
- `tailscale serve` also accepts `unix:/path` targets, but a `unix:` gallery
  doesn't work behind it: tailscaled runs as root, and scry's sockets admit
  only connections from scry's own uid, so tailscaled gets 403. (It would send
  `Host: localhost`, so no `--gallery-host` would be needed.) A loopback TCP
  listener can be reached by every local user of the machine; on a shared
  machine, keep that in mind.

Before you share a link:

- **`serve` only, never Funnel.** `tailscale funnel` would put the gallery,
  and with it the whole archive, on the public internet.
- **Anyone the tailnet's access rules let reach this machine on that port sees
  everything**: every board, and every archived version of every board. There
  is no per-board sharing. Machines shared into other tailnets count too.
- **Slack link previews can't fetch it.** Slack's servers aren't on your
  tailnet, so links won't unfurl; the person you send one to needs tailnet
  access to open it.

A possible later step (not built): `tailscale serve` sets
`Tailscale-User-Login` on proxied requests (and strips any value a client
sends), so the gallery could admit only listed tailnet users. The header is
absent for requests from tagged machines and from the machine itself, so such
a check would have to decide what those get.

### The archive

scry archives; agents recall; scry never restores. With an archive, every
board version and every cell is written to disk as it happens, and loaded
again when scry starts. The gallery and `whiteboard_list` show archived
boards right away, even before their notebooks are used. **Python state is
never brought back.** After a restart, a board's next call runs in a new,
empty namespace, and its result says so: it names the board's cell log and
how many earlier cells it holds, so the agent can re-run what it needs. The
same notice appears when a worker dies and is restarted.

Where:

- `serve` archives by default in
  `$XDG_STATE_HOME/scry/<socket-stem>-<hash8>/`, where `hash8` is the first 8
  hex digits of the SHA-256 of the socket's canonical path, so two sockets
  named `mcp.sock` in different directories get different archives. If
  `XDG_STATE_HOME` is unset, the XDG default `$HOME/.local/state` is used; if
  `HOME` is unset too, scry exits and asks for `--state-dir`.
- `stdio` doesn't archive unless you pass `--state-dir PATH`.
- `--state-dir` gets the same path checks as the socket directory (no
  symlinks or `..`; every directory above it owned by root or you and not
  writable by others unless sticky; the directory itself yours, not
  group/world-writable). Missing directories are created 0700 and fsynced
  into their parents. An existing directory must be empty or already a scry
  archive.
- One process per archive: scry holds an exclusive lock on `STATE/lock`
  while it runs. A second scry on the same state dir exits with an error
  naming it.

Layout:

```
STATE/
  format                      "scry-archive 1"
  lock
  boards/<name>/v000001.svg   the SVG as published (with <desc> for alt text)
  boards/<name>/v000001.png   its rendering
  boards/<name>/v000001.json  board name, version, size, alt, timestamps,
                              and the notebook and cell that produced it
  notebooks/<name>/cells.jsonl  one JSON object per cell
  notebooks/<name>/outputs/<cell>-<k>.<ext>
                              what cell <cell> displayed, output <k>: .png
                              .jpg .svg .md .tex .json .html .txt; an SVG's
                              rendering is <cell>-<k>.svg.png
```

`<name>` is the board or notebook name, percent-encoded (bytes other than
`A-Z a-z 0-9 _ . -`, and a leading `.`, become `%XX`). Names that would encode
to more than 200 bytes are cut and get a hash suffix (`~` and 32 hex digits).
The real name is kept in the JSON. Every version is kept on disk; memory holds
the latest 50 per board.

Each cell log entry has the cell number and id (`board#n`, numbered from 1
and continuing across restarts), the code, stdout and stderr as captured
(with truncated byte counts), a status (`ok`, `error`, `interrupted`,
`killed`, `not_delivered`, `crashed`, `worker_failed`, `not_run`,
`cancelled`), the error or traceback, any SVG or archive error, the board
version it published, whether it was the first cell to run in its namespace
(and why the previous worker died, if that namespace replaced one), the sandbox setting, start and
finish times, and duration, plus the tool (`python` or `whiteboard`), the
notebook's loadout, and a reference for every display output (index, kind
`display` or `result`, MIME type, file under `outputs/`, size, image
dimensions, and up to 4 KiB of the plain-text form). A cancelled cell's
output isn't captured. Entries written before loadouts (without those
fields) still load.

Two known gaps with cell ids: an id is `board#n`, and board names may
contain `#`, so read the notebook and number from `_meta` (`scry/cell`) or
the log rather than splitting the id. And if a cell's log entry fails to
save (the result says so) and scry restarts before another entry is saved
for that notebook, its number is given out again. Archived display outputs
are never replaced: if a reused number would overwrite one, that cell's
outputs are not saved and its result says so.

Durability: every file is written to a temporary name, fsynced, renamed into
place, and its directory fsynced. A board version's SVG and PNG are durable
before its JSON, which commits it, is written. Each cell entry is a single
append followed by `fdatasync`. If a write fails, the tool call fails and
says what was not saved. If a version can't be saved, the board isn't
updated, so the board never shows something the archive doesn't have. At
startup, a log whose last line was torn by a crash is repaired: a whole
entry missing only its newline gets the newline and is kept; anything else is
cut back to the last complete entry, with the torn bytes kept in
`cells.jsonl.torn-<offset>-<time>`. Either way the log reports an error. Leftover temporary files are removed, and a
version without its JSON is ignored. Anything else that can't be read stops
startup with an error naming the file, rather than appending to a log scry
doesn't understand.

**Retention: everything, forever.** scry never deletes anything from the
archive. To prune, stop scry and delete files yourself: whole
`boards/<name>/` or `notebooks/<name>/` directories, or a version's three
`vNNNNNN.*` files together. The directory is in the log line `Archive: ...`
at startup and in the server instructions. Good luck. Deleting a board's
newest version lets the next one reuse its number, and gallery permalinks are
cached as immutable, so a link shared before the prune can show the old image
from a browser cache; prune whole boards, or older versions only, if links are
out there.

**The archive keeps whatever cells print**, and on a shared instance every
client's cells. Don't put private material (secrets, credentials, personal
data) on a shared instance.

### Protocol

scry-mcp speaks both MCP lifecycles that [rmcp](https://crates.io/crates/rmcp)
supports: the `initialize` handshake (protocol versions 2024-11-05 through
2025-11-25) and the stateless 2026-07-28 lifecycle (`server/discover` plus
per-request metadata). The version is negotiated per client.

## Python Environment

Each notebook (every `whiteboard` board is one) is a persistent Python
namespace running in **its own worker process** (`scry-mcp worker`, an
internal verb the server spawns). The server process itself never starts
Python; it renders SVG, archives, and serves the gallery. Workers are
isolated from each other, so one notebook's imports, crashes, or runaway
loops can't affect another, and notebooks run in parallel. Calls to the same
notebook run one at a time, in the order they arrive, from every client of
the server: each call creates (if needed), runs, renders and publishes
before the next starts, so a board always shows the latest cell's image and
its history is in execution order.

Rendering runs off the async threads. resvg has no complexity budget of its
own: the 8192 px cap bounds the canvas, not the work, so a pathological SVG
(huge path counts, deep filter chains) can still take a long time to render
and holds up later calls to that board meanwhile.

Output written to stdout or stderr, by Python, C extensions, or
subprocesses, is returned with the result (up to 1 MiB per stream; the rest
is counted and reported as truncated). Standard input is `/dev/null`.
Every namespace has `display`, `svg` and `scry` (see below); `whiteboard`
cells also get `WIDTH` and `HEIGHT` (the board size, default 800x600).

### Loadouts

A loadout is a named module set a notebook starts with: what is imported
before the first cell, what else may be imported under the sandbox, and an
optional prelude. A notebook is bound to its loadout when it is created;
naming a different loadout later is an error (never a silent switch), unless
the call also passes `restart: true`, which starts the notebook over on the
new loadout. The cell log records each cell's loadout.

Built in:

| Loadout | Preloaded | Notes |
|---|---|---|
| `svg` (default) | `math`, `random`, `json`, `re`, `textwrap`, `itertools`, `functools`, `collections`, `colorsys`, `hashlib`, `string`, `dataclasses` | the classic whiteboard environment |
| `plot` | `np` (numpy), `matplotlib`, `plt` (pyplot, Agg backend) | open figures are displayed (SVG + PNG) and closed after every cell, like Jupyter's inline backend |
| `science` | `np`, `scipy`, `sp` (sympy), `nx` (networkx), `pd` (pandas) | sympy shows LaTeX, DataFrames show tables |
| `open` | `os`, `sys`, `math`, `json`, `re`, `pathlib`, `subprocess` | `imports = "open"`: refused unless scry runs with `--no-sandbox` |

Each has a `SKILL.md` written for models and runnable `examples/`
([loadouts/](loadouts/)); the tests run every example.

**Availability.** At startup scry starts one worker per loadout, in
parallel, runs its preload and prelude, and stops it. A loadout whose
modules don't import (or whose prelude fails) stays listed, marked
UNAVAILABLE with the error, in the server instructions and the `python`
description; using it is an error that repeats the reason. The `loadout`
parameter's schema lists only the loadouts usable here. An unknown or
unavailable `--default-loadout` stops startup. Probing costs one worker
start per loadout at startup (on our machine, in parallel: about 25 ms for
`svg`, 215 ms for `plot`, 300 ms for `science`), and in exchange a model is
never offered a loadout that can't start. A loadout that breaks after
startup (a package uninstalled) fails at notebook creation with Python's
error.

**Sandbox.** With the sandbox on, a loadout's import allowlist is its
`allow` list plus the top-level packages of its `preload`, and the
restricted builtins stay restricted (in the prelude too). A loadout with
`imports = "open"` is refused under the sandbox ("start scry with
--no-sandbox"). With `--no-sandbox`, every loadout is unrestricted Python;
the loadout only decides what is preloaded.

#### Writing your own loadout

Loadouts are directories in `$XDG_CONFIG_HOME/scry/loadouts/` (default
`~/.config/scry/loadouts/`) and in each `--loadouts DIR`. Later sources
replace earlier loadouts of the same name, built-ins included; scry logs
each replacement. The format is also a valid
[Agent Skill](https://agentskills.io/specification), so a loadout can be
served as a skill:

```
mystack/
  SKILL.md        YAML front matter (name, description) + docs for the model
  loadout.toml
  prelude.py      optional: runs in the namespace before the first cell
  examples/*.py   optional: runnable examples
```

`SKILL.md` front matter follows the Agent Skills rules: `name` is 1-64
characters of `a-z`, `0-9` and `-` (no leading, trailing or double `-`) and
must equal the directory name; `description` (1-1024 characters) says what
the loadout is for; its first sentence appears in the loadout list. Optional
fields: `license`, `compatibility`, `metadata`, `allowed-tools`. The body is
documentation for the model: what's preloaded, idioms, pitfalls.

```toml
# loadout.toml
preload = ["numpy as np", "shapely", "shapely.geometry as geo"]  # import X / import X as Y
imports = "allowlist"          # or "open" (refused under the sandbox)
allow = ["math", "itertools"]  # more top-level modules cells may import
prelude = "prelude.py"         # optional
[env]                          # optional: set in the worker's environment
SOME_VAR = "value"
[rlimits]                      # optional
address_space_mib = 4096       # RLIMIT_AS
cpu_seconds = 600              # RLIMIT_CPU: total CPU for the worker's life
```

Validation is strict: an unknown key, a malformed preload, a duplicate
binding, a preload that binds a dunder name (`builtins as __builtins__` would
replace the sandboxed builtins), a missing prelude, a bad name, or a
`SKILL.md` without front matter stops startup with an error naming the file.
The executor refuses dunder bindings in any notebook spec too, and under the
sandbox a worker whose preload or prelude replaced `__builtins__` refuses to
start (the loadout is listed unavailable). A loadout directory with
neither file is an error too; stray non-directories are skipped with a
warning.

### The python tool

A `python` call runs `code` in notebook `notebook` (created on first use,
on `loadout` or the default). Like a Jupyter cell, if the last statement is
an expression its value is displayed (and stored in `_`); end it with `;` to
hide it. `None` is not displayed. `timeout_s` (1-3600) replaces
`--exec-timeout` for this cell. `restart: true` stops the notebook's worker
first and runs the cell in a fresh namespace (the archive is kept, and the
result says the namespace is new and why).

**Display protocol.** `display(*objs)` shows objects in order. Each object
is rendered through, in order:

1. a formatter registered for its type (`scry.register_formatter(type, fn)`,
   where `fn(obj)` returns `{mime: data}`),
2. `_repr_mimebundle_()`,
3. the IPython repr methods: `_repr_svg_` (image/svg+xml), `_repr_png_`
   (image/png, bytes or base64), `_repr_jpeg_` (image/jpeg),
   `_repr_markdown_`, `_repr_latex_`, `_repr_json_`, `_repr_html_`,
4. `repr()` as text/plain, always.

So sympy, pandas, PIL images and most rich objects work as-is. A repr
method that raises is skipped with a notice in the result. SVG outputs are
checked as well-formed XML and rendered to PNG by the server; PNG and JPEG
pass through untouched. Text is shown by preference Markdown, LaTeX (as
source), JSON, then plain text. HTML is archived and listed but never
shown or rendered. MIME types outside that list are dropped with a
notice. `svg(markup)` publishes the notebook's board
(named after the notebook, sized to the SVG's own width and height for
`python`).

**Loadout hooks.** A loadout's prelude can define `__scry_post_cell__()` in
the namespace; it runs after every cell that wasn't interrupted (errors in
it become notices). The `plot` loadout uses it to display and close open
figures. `scry.displayed(obj)` tells whether an object was already shown in
this cell, and `scry.notice(text)` adds a notice to the result.

**Inline images.** Every image is archived at full size, but a result
carries at most 8 images, at most 5 MiB each (kaijutsu's per-image limit)
and 12 MiB in all (the board image first). An image over 5 MiB is
downscaled to fit; images beyond the count or total are left out. Either
way the output gets a note saying what happened and where the full image is
archived (or that there is no archive). `whiteboard_list` fits its
thumbnails to the same budget. At most 100 displayed objects per cell are
kept (each may carry several MIME types), and text over 64 KiB is cut in the
result (whole in the archive). Notices are bounded too: at most 100 per cell,
each cut to 64 KiB and 1 MiB in all, with one more saying what was dropped.

**Result.** Text content (cell id, loadout, notices, stdout, stderr, each
output, the board, the error last) and image content, plus
`structuredContent` matching the `outputSchema` declared on the tool:

```
{ cell: {id, notebook, n, status, loadout}, new_namespace,
  stdout, stderr, truncated: {stdout_bytes, stderr_bytes},
  result?,            # text of the last expression's value
  outputs: [{index, kind, mime, text?, bytes, archive_path?, width?, height?,
             rendered, inline, note?}],
  board?: {name, version, width, height, svg_path?, png_path?, gallery?, permalink?,
           inline, note?},
  error?, notices: [...], duration_ms }
```

An output's `index` numbers what the cell displayed (1, 2, ...); one
object can appear as several MIME types under the same index. An SVG's
rendering is `rendered: true`.

### Sandbox

The sandbox is **on by default** and **advisory**: it prevents mistakes, not
attacks. Python always runs with the server's user privileges; use a VM or
container for real isolation.

- **On** (default): `import` accepts only the notebook's loadout allowlist
  (for `svg`: `import math` and `from collections import Counter` work;
  `import os` fails with an `ImportError` naming the allowlist). `open`, `exec`, `eval`, `compile`, `input`
  and `breakpoint` raise `PermissionError`. The import check applies only to the
  notebook's own code, so libraries keep importing what they need internally,
  and allowed libraries can still write files and reach the network (numpy
  and pandas file and URL I/O, for example).
- **Off** (`--no-sandbox`): normal Python in every loadout. Any installed
  module can be imported, and files, network, and subprocesses are
  available.

Either way the `python` and `whiteboard` tools are annotated
`destructiveHint` and `openWorldHint`: the sandbox doesn't stop a cell from
changing files or contacting other systems.

The tool description and server instructions state which mode is active, so
models aren't told something untrue.

### Timeouts, interrupts, and restarts

A cell that runs longer than `--exec-timeout` seconds (default 30) gets SIGINT,
which raises `KeyboardInterrupt`. The board survives with its state. A cell that
ignores the interrupt for 3 more seconds has its worker's whole process group
(including subprocesses it started) killed. That board's Python state is lost.
The next call to it starts a fresh interpreter, and its result says plainly that
the board was restarted (and, with an archive, where its earlier cells are). The same applies if a worker crashes, even while idle
between calls. The board's last rendered image is kept either way. When a client
cancels a call, that call's cell gets the same treatment: it is skipped if it was
still queued, and otherwise interrupted, then killed if it ignores the interrupt.
A call cancelled while its board's worker is still starting doesn't run; the
worker finishes starting and the next call uses it. (A replacement for a dead
worker, started for the cancelled call, is given up instead; the next call
starts another and says why the first one died.) A cancelled cell is
logged once it has been skipped, interrupted or killed, and a call that is
dropped (its client went away) is treated as cancelled. If the namespace
changed during a call whose result was never returned (a cancelled cell
started a new one, or ran in a replacement for a dead worker, or the call was
cancelled or dropped after its cell ran), the next result still says so, and since which cell; an interrupted cell keeps what it
did, so that namespace isn't called empty.

An interrupted cell's result says an interrupt was requested and whether the
cell stopped (with its traceback) or caught the interrupt and returned. Either
way its `svg()` output is discarded and the board keeps its Python state.

The default of 30 s keeps the deadline plus the grace period under the common
60 s client request timeout. That way the model gets scry's explanation rather
than a bare client timeout while the cell keeps spinning.

When the client ends the session, or scry gets SIGTERM or SIGINT, scry
shuts down in steps, each with its own bound. Steps 2 and 3 run at the
same time; the others add up, and there is no single overall deadline:

1. MCP stops. `stdio`, session ended: rmcp gives calls in flight up to 5 s.
   `stdio`, signal: no wait. `serve`, signal: the socket stops accepting,
   requests in flight get up to 5 s to finish, then they are cancelled
   (their cells interrupted) and get up to 2 s more to answer, then any
   connection still open is closed.
2. The gallery, if any, stops: requests get up to 2 s, then its connections
   are closed and its socket removed.
3. At the same time, the workers stop: running cells are interrupted, those that don't stop
   are killed, and workers are reaped. This step gets 10 s, except 2 s for
   `stdio` after a signal, since MCP stdio clients send SIGKILL soon after
   SIGTERM. A worker still not done when it runs out is left to die with
   scry (`PR_SET_PDEATHSIG`), and the log names it.
4. Once the workers are done, tool calls still unwinding get up to 2 s to
   send their results.

So the worst cases are about 17 s for `stdio` after the session ends, 4 s
for `stdio` after a signal, and 19 s for `serve` after a signal; normally
each step finishes at once. `serve` removes its MCP socket last. A `stdio`
client's SIGKILL can still land before steps 2–4 finish; the workers die
with scry anyway, and a `unix:` gallery's socket is left behind until the
next start removes it as stale.

`--max-workers` (default 16) caps the number of notebooks. Creating one more
fails with an error that lists the existing notebooks; nothing is evicted.
`notebook_close` frees a slot. Workers die
with the server (`PR_SET_PDEATHSIG`), even if it is killed with SIGKILL.

Killing a worker means SIGKILL to the worker itself and to its process group.
**A process group is not containment**: a subprocess that starts its own
session or group (`setsid`, `start_new_session=True`, most daemons) escapes
that kill, and subprocesses also outlive a server that dies abruptly. Run
scry in a container or a systemd unit or scope (a cgroup) if every
descendant must go when scry does; the [user
service](#running-as-a-systemd-user-service) does this.

## Examples

All of these were generated by Claude using scry's `whiteboard` tool.

### Data Visualization

<img src="images/example-dataviz.png" alt="bar chart example" width="800">

### Generative Art

<img src="images/example-generative.png" alt="golden ratio spirograph" width="800">

### Simulation

<img src="images/example-gameoflife.png" alt="Conway's Game of Life" width="800">
