<p align="center">
  <img src="images/banner.png" alt="scry — computational scrying glass" width="800">
</p>

Computational scrying glass — an MCP server that lets Claude generate SVG visuals via Python code, render them to PNG, and serve them in a live web gallery.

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
claude mcp add -s user scry -- /path/to/scry-mcp stdio --address 127.0.0.1 --port 3333
```

Or if installed via `cargo install`:

```
claude mcp add -s user scry -- scry-mcp stdio --address 127.0.0.1 --port 3333
```

Or manually add to your MCP config:

```json
{
  "mcpServers": {
    "scry": {
      "command": "scry-mcp",
      "args": ["stdio", "--address", "127.0.0.1", "--port", "3333"]
    }
  }
}
```

## Usage

Once configured, ask Claude to use the whiteboard tool:

> "Draw a red circle on a white background using the whiteboard tool"

The gallery is live at http://localhost:3333/gallery/ — it auto-refreshes via SSE when boards update.

### CLI

scry-mcp runs as a verb. A bare `scry-mcp` prints help and exits non-zero; it
never starts an MCP server on its own.

```
scry-mcp stdio [OPTIONS]

Serve MCP over stdin/stdout (for clients that spawn scry as a child process).

Options:
      --address <ADDRESS>            Gallery web server bind address (only used with --port) [default: 127.0.0.1]
      --port <PORT>                  Gallery web server port. Omit to run headless (no HTTP listener)
      --output-dir <OUTPUT_DIR>      Directory to write PNG/SVG output files. Created if it doesn't exist
      --no-sandbox                   Turn off the advisory sandbox: unrestricted imports and the normal builtins (open, exec, eval, ...)
      --exec-timeout <EXEC_TIMEOUT>  Seconds a cell may run before it is interrupted [default: 30]
      --max-workers <MAX_WORKERS>    Most notebooks at once; each has its own Python worker process [default: 16]
```

> **Upgrading:** earlier versions served MCP on stdio with no verb. Existing
> configs must add `stdio` as the first argument (`scry-mcp stdio ...`).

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
Calls to the same board run one at a time.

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

The default of 30 s keeps the deadline plus the grace period under the common
60 s client request timeout. That way the model gets scry's explanation rather
than a bare client timeout while the cell keeps spinning.

When the client ends the session, or scry gets SIGTERM or SIGINT, running
cells are interrupted, those that don't stop are killed, and every worker is
reaped before scry exits (within 10 s after a session ends, 2 s after a
signal, since MCP stdio clients send SIGKILL soon after SIGTERM).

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
