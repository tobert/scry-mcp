# Porting scry-mcp beyond Linux

scry-mcp builds only on Linux today: `src/lib.rs` stops the build with `compile_error!` on any other OS. That restriction came in with worker processes (phase 1) as an implementation choice, not a design goal. Amy, 2026-12-19: "let's just leave space for macos, we'll have an agent fix it up from the work machine and contribute back."

This page maps the Linux-only code so a port can be mechanical. New code should keep OS-specific calls inside the files listed here.

## Where the Linux-only code lives

| What it does | Linux mechanism | Where | macOS counterpart (suggested) |
|---|---|---|---|
| Watch a worker for exit and signal it without pid-reuse races | `pidfd_open`, `pidfd_send_signal`, polling the pidfd | `src/exec/worker_executor.rs` (`pidfd_open`, `pidfd_send_signal`, the exit future) | kqueue `EVFILT_PROC` with `NOTE_EXIT` on the pid; `kill(pid, sig)`. The server is the parent and reaps the child itself, so the pid can't be reused before it reaps. |
| Kill a worker if the server dies | `prctl(PR_SET_PDEATHSIG, SIGKILL)` in `pre_exec`, forked from one long-lived thread because the signal follows the forking *thread* | `src/exec/spawner.rs` (the whole spawner-thread design), `src/exec/worker_executor.rs`, `src/exec/mod.rs`, `src/cli.rs` | An always-on parent watch in the worker: a helper thread blocked on kqueue `EVFILT_PROC`/`NOTE_EXIT` for `getppid()` (checking `getppid()` after registering, in case the parent is already gone) that `_exit`s the worker. Protocol-socket EOF is not enough: only an idle worker reads the socket, so a busy one (`while True: pass`, pinned by `tests/cli_e2e.rs`) would never notice. The dedicated spawner thread is harmless on macOS and can stay. |
| Interrupt a running cell (SIGINT that Python sees on its main thread, tagged so a late signal can't hit the next cell) | `rt_tgsigqueueinfo` to tid == pid with a payload; the `siginfo_t` layout is checked at compile time (MIPS is refused) | `src/worker/signals.rs` | macOS has no `sigqueue` payload delivery, and the signal handler can't read the protocol socket (the worker reads frames only between cells). One design: a worker thread that reads interrupt requests (with their cell ids) on a second socket and trips the main thread with `pthread_kill(SIGINT)` only if that cell is still current, under the same atomic check-and-trip `src/worker/signals.rs` does with the payload. The race to analyse is a stale request arriving while the next cell is starting. |
| Bind a Unix socket through a pinned directory fd (there is no `bindat`) | `O_PATH \| O_NOFOLLOW` walk from `/`, then bind and connect through `/proc/self/fd/<dirfd>/NAME` | `src/socket.rs` (the module comment lists every rule) | Walk with `open(O_DIRECTORY \| O_NOFOLLOW)` (macOS has no `O_PATH`). Bind with a relative name after `pthread_fchdir_np(dirfd)`, a per-thread working directory, on a dedicated thread, then `pthread_fchdir_np(-1)`. Note that `sockaddr_un` holds 104 bytes on macOS, not Linux's 108. |
| Set a socket's mode without following a path | `chmod` through `/proc/self/fd/<fd>` for an `O_PATH` descriptor of the socket (`fchmod` on an `O_PATH` fd fails with EBADF) | `src/socket.rs` | `fchmodat(dirfd, name, 0600, AT_SYMLINK_NOFOLLOW)`, after `fstatat` confirms it's our socket (macOS honours the flag for non-symlinks; confirm on the target). |
| Check who connected | `SO_PEERCRED` | `src/socket.rs` (`peer_cred_layer`) | `getpeereid(fd)` (or `LOCAL_PEERCRED`). |
| Tell the service manager we're ready (on the systemd branch, not main yet) | `sd_notify` `READY=1`/`STOPPING=1` | `src/sd_notify.rs` | Nothing to send for launchd. Ship a LaunchAgent plist that has `KeepAlive` and runs `scry-mcp serve`. Make sd_notify a no-op when `NOTIFY_SOCKET` is unset, as it already is. |

`flock`, `socketpair`, `pipe2` (macOS: `pipe` + `fcntl(FD_CLOEXEC)`), process groups and `killpg` all have direct equivalents.

## How to port

- Gate each row on `cfg(target_os = …)` inside the file that already holds it, behind the function it already exposes. Callers shouldn't change.
- Keep the guarantees, not the syscalls. Tests pin most of them: a hard kill reaps the whole process group (`tests/executor.rs`, `src/exec/worker_executor/tests.rs`), a crashed server leaves no workers behind, busy ones included (`tests/cli_e2e.rs`), and a stale socket is replaced but a live one isn't (`tests/serve_uds.rs`). The foreign-uid 403 is covered only by unit tests of `check_peer` in `src/socket.rs`; a port should test its `getpeereid` path the same way. If a guarantee can't hold on macOS, document the gap rather than skipping the test silently.
- Replace the `compile_error!` with a per-OS list once macOS passes `cargo test`.
- The Python the worker runs is portable, and so are the loadouts that come with #6 (the `plot` loadout pins matplotlib to the Agg backend, which works on macOS too).
