# Porting scry-mcp beyond Linux

scry-mcp builds only on Linux today: `src/lib.rs` stops the build with `compile_error!` on any other OS. That restriction came in with worker processes (phase 1) as an implementation choice, not a design goal. Amy, 2026-12-19: "let's just leave space for macos, we'll have an agent fix it up from the work machine and contribute back."

This page maps the Linux-only code so a port can be mechanical. New code should keep OS-specific calls inside the files listed here.

## Where the Linux-only code lives

| What it does | Linux mechanism | Where | macOS counterpart (suggested) |
|---|---|---|---|
| Watch a worker for exit and signal it without pid-reuse races | `pidfd_open`, `pidfd_send_signal`, polling the pidfd | `src/exec/worker_executor.rs` (`pidfd_open`, `pidfd_send_signal`, the exit future) | kqueue `EVFILT_PROC` with `NOTE_EXIT` on the pid; `kill(pid, sig)`. The server is the parent and reaps the child itself, so the pid can't be reused before it reaps. |
| Kill a worker if the server dies | `prctl(PR_SET_PDEATHSIG, SIGKILL)` in `pre_exec`, forked from one long-lived thread because the signal follows the forking *thread* | `src/exec/spawner.rs` (the whole spawner-thread design), `src/exec/worker_executor.rs`, `src/exec/mod.rs`, `src/cli.rs` | The worker exits when its protocol socket (fd 0) reaches EOF, because the kernel closes it when the server dies. Add a kqueue `EVFILT_PROC`/`NOTE_EXIT` watch on `getppid()` in the worker as a backstop for a worker stuck in C code. The dedicated spawner thread is harmless on macOS and can stay. |
| Interrupt a running cell (SIGINT that Python sees on its main thread, tagged so a late signal can't hit the next cell) | `rt_tgsigqueueinfo` to tid == pid with a payload; the `siginfo_t` layout is checked at compile time (MIPS is refused) | `src/worker/signals.rs` | macOS has no `sigqueue` payload delivery. Send a plain `SIGINT` to the worker and put the cell id in a protocol message sent just before it. The worker's handler compares it with the running cell. |
| Bind a Unix socket through a pinned directory fd (there is no `bindat`) | `O_PATH \| O_NOFOLLOW` walk from `/`, then bind and connect through `/proc/self/fd/<dirfd>/NAME` | `src/socket.rs` (the module comment lists every rule) | Walk with `open(O_DIRECTORY \| O_NOFOLLOW)` (macOS has no `O_PATH`). Bind with a relative name after `pthread_fchdir_np(dirfd)`, a per-thread working directory, on a dedicated thread, then `pthread_fchdir_np(-1)`. Note that `sockaddr_un` holds 104 bytes on macOS, not Linux's 108. |
| Set a socket's mode without following a path | `fchmod` on an `O_PATH` descriptor of the socket | `src/socket.rs` | `fchmodat(dirfd, name, 0600, AT_SYMLINK_NOFOLLOW)`, after `fstatat` confirms it's our socket. |
| Check who connected | `SO_PEERCRED` | `src/socket.rs` (`peer_cred_layer`) | `getpeereid(fd)` (or `LOCAL_PEERCRED`). |
| Tell the service manager we're ready (on the systemd branch, not main yet) | `sd_notify` `READY=1`/`STOPPING=1` | `src/sd_notify.rs` | Nothing to send for launchd. Ship a LaunchAgent plist that has `KeepAlive` and runs `scry-mcp serve`. Make sd_notify a no-op when `NOTIFY_SOCKET` is unset, as it already is. |

`flock`, `socketpair`, `pipe2` (macOS: `pipe` + `fcntl(FD_CLOEXEC)`), process groups and `killpg` all have direct equivalents.

## How to port

- Gate each row on `cfg(target_os = …)` inside the file that already holds it, behind the function it already exposes. Callers shouldn't change.
- Keep the guarantees, not the syscalls. The tests in `src/exec/worker_executor/tests.rs`, `tests/serve_uds.rs` and `tests/cli_e2e.rs` pin the behaviour: a hard kill reaps the whole process group, a crashed server leaves no workers behind, a stale socket is replaced but a live one isn't, and a foreign uid gets a 403. If a guarantee can't hold on macOS, document the gap rather than skipping the test silently.
- Replace the `compile_error!` with a per-OS list once macOS passes `cargo test`.
- The Python side (`src/worker/support.py`, loadouts) is portable already, apart from the matplotlib backend, which is pinned to Agg.
