# Serving scry: transports, sockets and shutdown

## Command line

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
                                     host is answered to as well. See docs/gallery.md
      --state-dir <PATH>             Archive every cell and board version here, and load it at startup
                                     [default for serve: $XDG_STATE_HOME/scry/<socket-stem>-<hash8>;
                                     for stdio: no archive]
      --no-sandbox                   Turn off the advisory sandbox: unrestricted imports and the normal builtins
      --exec-timeout <EXEC_TIMEOUT>  Seconds a cell may run before it is interrupted [default: 30]
      --max-workers <MAX_WORKERS>    Most notebooks at once; each has its own Python worker process [default: 16]
      --loadouts <DIR>               A directory of loadouts (repeatable; later ones win). See docs/notebooks.md
      --default-loadout <NAME>       The loadout of a new notebook when a call names none, and of every board
                                     `whiteboard_write` creates [default: svg]
```

> **Upgrading:** earlier versions served MCP on stdio with no verb. Existing
> configs must add `stdio` as the first argument (`scry-mcp stdio ...`). The
> gallery flags `--address`/`--port` are replaced by `--gallery tcp:HOST:PORT`.
> **`--output-dir` is removed.** It wrote only each board's latest image, and
> boards with similar names overwrote each other's files. The archive keeps
> every version under `STATE/boards/`, and every result that publishes a
> board names its files (`PNG:` / `SVG:` lines). Pass `--state-dir PATH` instead (`serve` archives by
> default). `--output-dir` now fails at startup with a message saying so.

## Serving on a Unix socket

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
another ran. The server instructions say so and name the socket, and every tool
description repeats the warning, so a model knows before its first call. To keep work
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

### kaijutsu

```toml
[servers.scry]
transport = "unix_socket"
socket = "/run/user/1000/scry/mcp.sock"   # absolute path; url defaults to http://localhost/mcp
```

### Why there is no TCP listener for MCP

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

## Protocol

scry-mcp speaks both MCP lifecycles that [rmcp](https://crates.io/crates/rmcp)
supports: the `initialize` handshake (protocol versions 2024-11-05 through
2025-11-25) and the stateless 2026-07-28 lifecycle (`server/discover` plus
per-request metadata). The version is negotiated per client.

## Shutdown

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

## Running as a systemd user service

[`contrib/systemd/scry-mcp.service`](../contrib/systemd/scry-mcp.service) runs
`scry-mcp serve --socket %t/scry/mcp.sock` (that is,
`$XDG_RUNTIME_DIR/scry/mcp.sock`) from `~/.cargo/bin` as a user service:

```sh
cargo install --path . --locked
cp contrib/systemd/scry-mcp.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now scry-mcp.service
journalctl --user -u scry-mcp -f      # scry logs to stderr
```

To change the command line (another binary path, `--no-sandbox`, a gallery), use
a drop-in from `systemctl --user edit scry-mcp`. It needs an empty `ExecStart=`
line before the new one:

```ini
[Service]
ExecStart=
ExecStart=%h/bin/scry-mcp serve --socket %t/scry/mcp.sock --gallery tcp:127.0.0.1:3333
```

The unit's comments explain each setting. In short:

- `Type=notify`: scry sends `READY=1` once the socket is serving and every
  loadout has been probed, so a unit ordered `After=scry-mcp.service` starts when
  scry can answer. It sends `STOPPING=1` when shutdown begins. A `NOTIFY_SOCKET`
  scry can't use stops startup. A notification that can't be sent is logged as an
  error and scry keeps serving. Python workers never see `NOTIFY_SOCKET`.
- `KillMode=mixed` with `TimeoutStopSec=30`: SIGTERM reaches only scry, which
  stops its own workers (see [Shutdown](#shutdown)). The SIGKILL to the whole
  cgroup that follows catches anything a cell started that escaped its process
  group.
- `Restart=on-failure`: after a crash or SIGKILL, the next start replaces the
  stale socket and reopens the same archive. Every notebook starts again with an
  empty namespace, and its first result says so.
- `TimeoutStartSec=120` covers the loadout probes plus reading the archive, which
  grows with use. If startup ever times out on a large archive, raise it in the
  drop-in.
- No socket activation: scry checks the socket path and holds its lock itself.

## Workers and process groups

`--max-workers` (default 16) caps the number of notebooks. Creating one more
fails with an error that lists the existing notebooks; nothing is evicted.
`notebook_close` frees a slot. Workers die
with the server (`PR_SET_PDEATHSIG`), even if it is killed with SIGKILL.

Killing a worker means SIGKILL to the worker itself and to its process group.
**A process group is not containment**: a subprocess that starts its own
session or group (`setsid`, `start_new_session=True`, most daemons) escapes
that kill, and subprocesses also outlive a server that dies abruptly. Run
scry in a container or a systemd unit or scope (a cgroup) if every descendant
must go when scry does; the [user service](#running-as-a-systemd-user-service)
does this.
