//! Private Unix domain sockets: where they go, how they're bound, who may
//! connect, and how they're cleaned up.
//!
//! Both the MCP socket (`serve --socket`) and a `unix:` gallery use these
//! rules:
//!
//! - The path must be free of symlinks and `..`. It is walked from `/` one
//!   component at a time with `O_PATH | O_NOFOLLOW`, so what is checked is
//!   what is used. Every directory on the way must be owned by root or by
//!   our effective uid and must not be group- or world-writable, unless it
//!   is sticky (like /tmp); a directory inside a shared sticky one must be
//!   ours. Otherwise someone else could rename or replace part of the path.
//! - The socket's own directory is created 0700 if missing (its parent must
//!   exist). It must be owned by our euid and not group- or world-writable.
//! - Everything after that goes through that directory's file descriptor:
//!   the lock is opened with `openat`, an existing socket is inspected with
//!   `fstatat` and removed with `unlinkat`, and the socket is bound and
//!   probed through `/proc/self/fd/<dirfd>/NAME` (there is no `bindat`; the
//!   magic link resolves to the pinned directory, so this needs /proc).
//! - `PATH.lock` beside the socket is `flock`ed for the server's lifetime, so
//!   two scry processes can't both decide a socket is stale and unlink each
//!   other's (the lock file itself is never removed).
//! - An existing path that is a socket with a live listener is another
//!   server: refuse to start. One that refuses connections is stale: unlink
//!   it and bind. A socket owned by another uid, and anything that isn't a
//!   socket, is never touched.
//! - The socket file is 0600. It is chmodded through an `O_PATH` descriptor
//!   of the socket itself, opened without following symlinks and checked to
//!   be our socket, never through a pathname.
//! - Every connection's peer credentials (`SO_PEERCRED`) are checked; a peer
//!   whose uid isn't our euid gets 403 ([`peer_cred_layer`]).
//! - The path as given (made absolute) must fit in a `sockaddr_un`, since
//!   that is what clients connect to; this is checked before anything is
//!   created, because binding through the shorter `/proc` alias would
//!   otherwise succeed.
//! - On shutdown the socket is unlinked only if the name is still our inode
//!   ([`SocketGuard`]). Right after `bind`, the new socket's identity is
//!   read with `fstatat` on the directory (no new descriptor needed) and the
//!   guard is armed before anything else, so a later failure (even running
//!   out of descriptors) removes the socket again.
//!
//! Residuals: if that one `fstatat` fails, or finds something that isn't a
//! socket of ours, the socket is left in place and startup fails saying so:
//! without its identity scry can't tell it from one someone else put there.
//! And between the identity check and `unlinkat`, a process running as *our*
//! uid could swap the name. It could run code as us anyway.

use anyhow::{Context, bail};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rustix::fs::{AtFlags, FileType, FlockOperation, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use tokio::net::UnixListener;

/// The default MCP socket, `$XDG_RUNTIME_DIR/scry/mcp.sock`. There is no
/// fallback when `XDG_RUNTIME_DIR` is unset: a shared directory like /tmp is
/// exactly where a private socket must not go.
pub fn default_mcp_socket(xdg_runtime_dir: Option<&std::ffi::OsStr>) -> anyhow::Result<PathBuf> {
    let Some(dir) = xdg_runtime_dir.filter(|d| !d.is_empty()) else {
        bail!(
            "XDG_RUNTIME_DIR is not set, so there is no default socket path \
             ($XDG_RUNTIME_DIR/scry/mcp.sock). Pass --socket PATH, in a directory \
             only you can write to."
        );
    };
    let dir = Path::new(dir);
    if !dir.is_absolute() {
        bail!(
            "XDG_RUNTIME_DIR is a relative path ({}); it must be absolute. \
             Pass --socket PATH instead.",
            dir.display()
        );
    }
    Ok(dir.join("scry").join("mcp.sock"))
}

/// Our effective uid.
pub fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A bound, private socket. Dropping it unlinks the socket file if it is
/// still ours.
pub struct PrivateSocket {
    pub listener: UnixListener,
    pub guard: SocketGuard,
}

/// Unlinks the socket name on drop, but only if it is still the inode we
/// bound (a later server may have replaced it). Holds the socket
/// directory's descriptor, so the unlink happens in the directory that was
/// checked, and the lock, until then.
#[derive(Debug)]
pub struct SocketGuard {
    /// For messages: the path as given (made absolute).
    path: PathBuf,
    dir: OwnedFd,
    name: OsString,
    dev: u64,
    ino: u64,
    // Declared last: released after the unlink in Drop::drop.
    _lock: fs::File,
}

impl SocketGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        match rustix::fs::statat(&self.dir, self.name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st)
                if FileType::from_raw_mode(st.st_mode) == FileType::Socket
                    && st.st_dev == self.dev
                    && st.st_ino == self.ino =>
            {
                match rustix::fs::unlinkat(&self.dir, self.name.as_os_str(), AtFlags::empty()) {
                    Ok(()) => tracing::info!("removed socket {}", self.path.display()),
                    Err(e) => {
                        tracing::warn!("could not remove socket {}: {e}", self.path.display())
                    }
                }
            }
            Ok(_) => tracing::warn!(
                "socket path {} is no longer the socket this server bound; leaving it alone",
                self.path.display()
            ),
            Err(rustix::io::Errno::NOENT) => {
                tracing::warn!("socket {} was already removed", self.path.display())
            }
            Err(e) => tracing::warn!("cannot check socket {}: {e}", self.path.display()),
        }
    }
}

/// Longest pathname a `sockaddr_un` holds (108 bytes with the NUL).
const SUN_PATH_MAX: usize = 107;

/// `/proc/self/fd/<dir>/<name>`: a pathname that reaches `name` in the
/// directory `dir` holds open, whatever happens to the original path.
fn anchored(dir: &OwnedFd, name: &OsStr) -> PathBuf {
    let mut p = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    p.push(name);
    p
}

/// Bind a private socket at `path` following the module's rules. `what`
/// names the socket in errors ("MCP socket", "gallery socket").
pub async fn bind_private(path: &Path, what: &str) -> anyhow::Result<PrivateSocket> {
    let path = std::path::absolute(path)
        .with_context(|| format!("cannot resolve {what} path {}", path.display()))?;
    let Some(name) = path.file_name().map(OsStr::to_owned) else {
        bail!("{what} path {} has no file name", path.display());
    };
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        bail!("{what} path {} has no parent directory", path.display());
    };

    // Clients connect to `path` itself, not to the /proc alias we bind
    // through, so it must fit in a sockaddr_un. Checked before anything is
    // created.
    if let Err(e) = std::os::unix::net::SocketAddr::from_pathname(&path) {
        let len = path.as_os_str().len();
        if len > SUN_PATH_MAX {
            bail!(
                "{what} path {} is too long for a Unix socket address ({len} bytes; at most \
                 {SUN_PATH_MAX} fit), so clients could not connect to it. Use a shorter path.",
                path.display()
            );
        }
        bail!(
            "{what} path {} is not a valid Unix socket address: {e}",
            path.display()
        );
    }

    let dir = open_private_dir(parent, what, CreateMissing::Last)?;
    let lock = lock_in(&dir, &name, &path, what)?;
    clear_stale(&dir, &name, &path, what).await?;

    let bind_at = anchored(&dir, &name);
    let listener = std::os::unix::net::UnixListener::bind(&bind_at).with_context(|| {
        format!(
            "cannot bind {what} at {} (via {}; this needs /proc)",
            path.display(),
            bind_at.display()
        )
    })?;
    // Identify what we just created with `fstatat` on the directory, which
    // needs no new descriptor (so it can't fail for lack of one), and guard
    // it at once: any failure after this point removes the socket again.
    // If even that fails, the socket is left in place: without its identity
    // we can't tell it from one someone else put there.
    let st = rustix::fs::statat(&dir, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW).with_context(
        || {
            format!(
                "cannot stat the {what} just bound at {}; it is left in place",
                path.display()
            )
        },
    )?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Socket || st.st_uid != euid() {
        bail!(
            "{} is not the socket this process just bound (someone with our uid replaced \
             it); leaving it alone",
            path.display()
        );
    }
    let guard = SocketGuard {
        path,
        dir,
        name,
        dev: st.st_dev,
        ino: st.st_ino,
        _lock: lock,
    };
    // The socket's own O_PATH descriptor (never following a symlink), for
    // chmod; it must be the inode guarded above.
    let sock = rustix::fs::openat(
        &guard.dir,
        guard.name.as_os_str(),
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| {
        format!(
            "cannot open the {what} just bound at {} to chmod it",
            guard.path.display()
        )
    })?;
    let st = rustix::fs::fstat(&sock).with_context(|| {
        format!(
            "cannot stat the {what} just bound at {}",
            guard.path.display()
        )
    })?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Socket
        || (st.st_dev, st.st_ino) != (guard.dev, guard.ino)
    {
        bail!(
            "{} changed while it was being set up (someone with our uid replaced it)",
            guard.path.display()
        );
    }
    // chmod through the magic link of the socket's own descriptor: it can
    // only reach the inode we just checked.
    rustix::fs::chmod(
        format!("/proc/self/fd/{}", sock.as_raw_fd()),
        Mode::from_raw_mode(0o600),
    )
    .with_context(|| format!("cannot chmod 0600 {what} {}", guard.path.display()))?;
    listener
        .set_nonblocking(true)
        .with_context(|| format!("cannot make the {what} listener non-blocking"))?;
    let listener = UnixListener::from_std(listener)
        .with_context(|| format!("cannot register the {what} listener with tokio"))?;
    Ok(PrivateSocket { listener, guard })
}

/// Take an exclusive, non-blocking `flock` on `NAME.lock` in `dir`, held as
/// long as the returned file is open. Failing means another scry process
/// holds it.
fn lock_in(dir: &OwnedFd, name: &OsStr, path: &Path, what: &str) -> anyhow::Result<fs::File> {
    let mut lock_name = name.to_owned();
    lock_name.push(".lock");
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    lock_file_at(dir, &lock_name, &lock_path, what, || {
        format!(
            "another scry-mcp process is already serving (or starting on) {}: its lock \
             {} is held. Stop it, or use a different path for the {what}.",
            path.display(),
            lock_path.display()
        )
    })
}

/// Open (creating 0600) the regular file `lock_name` in `dir` and take an
/// exclusive, non-blocking `flock` on it, held as long as the returned file
/// is open. `lock_path` names it in errors; `held` is the error when another
/// process holds it.
pub fn lock_file_at(
    dir: &OwnedFd,
    lock_name: &OsStr,
    lock_path: &Path,
    what: &str,
    held: impl FnOnce() -> String,
) -> anyhow::Result<fs::File> {
    let fd = rustix::fs::openat(
        dir,
        lock_name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .with_context(|| format!("cannot open the {what} lock {}", lock_path.display()))?;
    let st = rustix::fs::fstat(&fd)
        .with_context(|| format!("cannot stat the {what} lock {}", lock_path.display()))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || st.st_uid != euid() {
        bail!(
            "the {what} lock {} is not a regular file owned by this user; refusing to use it",
            lock_path.display()
        );
    }
    match rustix::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(fs::File::from(fd)),
        Err(rustix::io::Errno::WOULDBLOCK) => bail!("{}", held()),
        Err(e) => Err(e).with_context(|| format!("cannot lock {}", lock_path.display())),
    }
}

/// Which missing directories [`open_private_dir`] may create (0700).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateMissing {
    /// Only the last one; its parent must exist (socket directories).
    Last,
    /// Any missing ones, like `mkdir -p` (the XDG state directory, whose
    /// parents may not exist yet on a fresh account).
    All,
}

/// Walk `dir` from `/` without following symlinks, checking every directory
/// on the way ([`check_ancestor`]); create missing ones 0700 as `create`
/// allows; check the last is ours and private ([`check_parent_dir`]).
/// Returns an `O_PATH` descriptor of it. `what` names the user of the
/// directory in errors ("MCP socket", "state dir").
pub fn open_private_dir(dir: &Path, what: &str, create: CreateMissing) -> anyhow::Result<OwnedFd> {
    let mut components = Vec::new();
    for c in dir.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(name) => components.push(name),
            Component::CurDir => {}
            Component::ParentDir => bail!(
                "the {what} path {} contains '..'; give a path without it",
                dir.display()
            ),
            Component::Prefix(_) => bail!("unsupported path {}", dir.display()),
        }
    }
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut here = PathBuf::from("/");
    let mut fd =
        rustix::fs::open("/", flags | OFlags::DIRECTORY, Mode::empty()).context("cannot open /")?;
    let st = rustix::fs::fstat(&fd).context("cannot stat /")?;
    if components.is_empty() {
        // The directory is `/` itself: it gets the private-directory rules,
        // not only the ancestor ones.
        check_parent_dir(&here, true, st.st_uid, st.st_mode, euid(), what)?;
        return Ok(fd);
    }
    let mut shared_sticky = check_ancestor(&here, st.st_uid, st.st_mode, euid(), false, what)?;
    let last = components.len() - 1;
    for (i, name) in components.into_iter().enumerate() {
        here.push(name);
        let is_last = i == last;
        let next = match rustix::fs::openat(&fd, name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(rustix::io::Errno::NOENT) if is_last || create == CreateMissing::All => {
                match rustix::fs::mkdirat(&fd, name, Mode::from_raw_mode(0o700)) {
                    Ok(()) => {
                        tracing::info!("created {} (mode 0700) for the {what}", here.display());
                        // Make the new entry durable: what is written inside
                        // must not vanish with its directory after a crash.
                        let parent = here.parent().unwrap_or(Path::new("/"));
                        rustix::fs::openat(
                            &fd,
                            ".",
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                        .and_then(rustix::fs::fsync)
                        .with_context(|| format!("cannot fsync {}", parent.display()))?;
                    }
                    // Someone (another scry starting) made it first: the
                    // checks below apply to it all the same.
                    Err(rustix::io::Errno::EXIST) => {}
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!(
                                "cannot create the {what} directory {}{}",
                                here.display(),
                                if create == CreateMissing::Last {
                                    " (its parent must exist)"
                                } else {
                                    ""
                                }
                            )
                        });
                    }
                }
                rustix::fs::openat(&fd, name, flags, Mode::empty())
                    .with_context(|| format!("cannot open {}", here.display()))?
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot open {} on the {what} path", here.display()));
            }
        };
        let st =
            rustix::fs::fstat(&next).with_context(|| format!("cannot stat {}", here.display()))?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {}
            FileType::Symlink => bail!(
                "refusing the {what} path: {} is a symlink, and a symlink on the path can be \
                 retargeted after it is checked. Give the real path{}.",
                here.display(),
                fs::canonicalize(&here)
                    .map(|p| format!(" ({})", p.display()))
                    .unwrap_or_default()
            ),
            _ => bail!("{} is not a directory", here.display()),
        }
        if is_last {
            check_parent_dir(&here, true, st.st_uid, st.st_mode, euid(), what)?;
        } else {
            shared_sticky =
                check_ancestor(&here, st.st_uid, st.st_mode, euid(), shared_sticky, what)?;
        }
        fd = next;
    }
    Ok(fd)
}

/// The rules for a directory on the way to a private directory (a socket's,
/// or the state dir), as a pure function so they can be tested without
/// chown. `in_shared_sticky`: its parent is sticky and writable by others.
/// Returns whether `dir` itself is a shared sticky directory.
pub fn check_ancestor(
    dir: &Path,
    owner: u32,
    mode: u32,
    euid: u32,
    in_shared_sticky: bool,
    what: &str,
) -> anyhow::Result<bool> {
    if owner != 0 && owner != euid {
        bail!(
            "refusing the {what} path: {} is owned by uid {owner}, who could rename or \
             replace what is beneath it. Every directory on the path must be owned by root \
             or by this user (euid {euid}).",
            dir.display()
        );
    }
    if in_shared_sticky && owner != euid {
        bail!(
            "refusing the {what} path: {} is inside a shared sticky directory but is owned \
             by uid {owner}, not by this user (euid {euid}). Use a directory of your own.",
            dir.display()
        );
    }
    let shared = mode & 0o022 != 0;
    let sticky = mode & 0o1000 != 0;
    if shared && !sticky {
        bail!(
            "refusing the {what} path: {} is writable by group or others (mode {:04o}) and \
             not sticky, so another user could replace what is beneath it.",
            dir.display(),
            mode & 0o7777
        );
    }
    Ok(shared && sticky)
}

/// The ownership and mode rules for a private directory (a socket's own
/// directory, or the state dir), as a pure function so they can be tested
/// without chown.
pub fn check_parent_dir(
    dir: &Path,
    is_dir: bool,
    owner: u32,
    mode: u32,
    euid: u32,
    what: &str,
) -> anyhow::Result<()> {
    if !is_dir {
        bail!("{} is not a directory", dir.display());
    }
    if owner != euid {
        bail!(
            "refusing to use {} for the {what}: it is owned by uid {owner}, not by this \
             process (euid {euid}). Use a directory you own, mode 0700.",
            dir.display()
        );
    }
    if mode & 0o022 != 0 {
        bail!(
            "refusing to use {} for the {what}: it is writable by group or others (mode \
             {:04o}), so another user could replace what is in it. Use a directory only you \
             can write to (chmod 0700).",
            dir.display(),
            mode & 0o7777
        );
    }
    Ok(())
}

/// What's already at a socket path, and what to do about it.
#[derive(Debug, PartialEq, Eq)]
enum Existing {
    Nothing,
    /// A socket nobody is listening on: safe to unlink.
    Stale,
}

async fn clear_stale(dir: &OwnedFd, name: &OsStr, path: &Path, what: &str) -> anyhow::Result<()> {
    match inspect_existing(dir, name, path, what).await? {
        Existing::Nothing => Ok(()),
        Existing::Stale => {
            rustix::fs::unlinkat(dir, name, AtFlags::empty())
                .with_context(|| format!("cannot remove stale {what} {}", path.display()))?;
            tracing::info!(
                "removed stale {what} {} (nothing was listening)",
                path.display()
            );
            Ok(())
        }
    }
}

async fn inspect_existing(
    dir: &OwnedFd,
    name: &OsStr,
    path: &Path,
    what: &str,
) -> anyhow::Result<Existing> {
    let st = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(rustix::io::Errno::NOENT) => return Ok(Existing::Nothing),
        Err(e) => return Err(e).with_context(|| format!("cannot stat {}", path.display())),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Socket {
        bail!(
            "{} exists and is not a socket; refusing to replace it. Remove it yourself or \
             choose another path for the {what}.",
            path.display()
        );
    }
    if st.st_uid != euid() {
        bail!(
            "{} is a socket owned by uid {}, not by this process (euid {}); refusing to \
             replace it.",
            path.display(),
            st.st_uid,
            euid()
        );
    }
    // Non-blocking connect, bounded: a wedged listener with a full backlog
    // must not hang startup. Through the directory we checked.
    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::UnixStream::connect(anchored(dir, name)),
    )
    .await
    .with_context(|| {
        format!(
            "{} is a socket but checking whether it is live timed out; not removing it",
            path.display()
        )
    })?;
    match probe {
        Ok(_) => bail!(
            "another server is already listening on {}; refusing to start a second one on \
             the same {what}. Stop it, or use a different path.",
            path.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(Existing::Stale),
        Err(e) => Err(e).with_context(|| {
            format!(
                "{} is a socket but connecting to it to check whether it is live failed; \
                 not removing it",
                path.display()
            )
        }),
    }
}

/// Peer credentials of an accepted Unix socket connection, captured by axum
/// as connect info.
#[derive(Debug, Clone)]
pub struct PeerCred(pub Result<Cred, String>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cred {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<i32>,
}

impl PeerCred {
    /// `SO_PEERCRED` of an accepted connection.
    pub fn of(stream: &tokio::net::UnixStream) -> Self {
        PeerCred(
            stream
                .peer_cred()
                .map(|c| Cred {
                    uid: c.uid(),
                    gid: c.gid(),
                    pid: c.pid(),
                })
                .map_err(|e| e.to_string()),
        )
    }
}

/// Whether a peer may use this server: only our own euid.
pub fn check_peer(peer: &PeerCred, euid: u32) -> Result<(), String> {
    match &peer.0 {
        Ok(cred) if cred.uid == euid => Ok(()),
        Ok(cred) => Err(format!(
            "peer uid {} (pid {}) is not this server's uid {euid}",
            cred.uid,
            cred.pid.map_or("unknown".into(), |p| p.to_string())
        )),
        Err(e) => Err(format!("cannot read peer credentials: {e}")),
    }
}

/// Middleware: 403 for any connection whose peer uid isn't ours. Use with a
/// router served via `into_make_service_with_connect_info::<PeerCred>()`.
pub async fn peer_cred_layer(
    ConnectInfo(peer): ConnectInfo<PeerCred>,
    request: Request,
    next: Next,
) -> Response {
    match check_peer(&peer, euid()) {
        Ok(()) => next.run(request).await,
        Err(reason) => {
            tracing::warn!("rejected connection: {reason}");
            (
                StatusCode::FORBIDDEN,
                "Forbidden: only the user running scry may connect\n",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn default_socket_is_under_xdg_runtime_dir() {
        assert_eq!(
            default_mcp_socket(Some(OsStr::new("/run/user/1000"))).unwrap(),
            PathBuf::from("/run/user/1000/scry/mcp.sock")
        );
    }

    #[test]
    fn default_socket_without_xdg_runtime_dir_is_an_error() {
        for unset in [None, Some(OsStr::new(""))] {
            let err = default_mcp_socket(unset).unwrap_err().to_string();
            assert!(err.contains("XDG_RUNTIME_DIR is not set"), "{err}");
            assert!(err.contains("--socket"), "{err}");
        }
        let err = default_mcp_socket(Some(OsStr::new("run/user")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("relative"), "{err}");
    }

    #[test]
    fn ancestor_rules() {
        let d = Path::new("/x");
        // root- or self-owned, not writable by others: fine, not shared.
        assert!(!check_ancestor(d, 0, 0o40755, 1000, false, "test").unwrap());
        assert!(!check_ancestor(d, 1000, 0o40700, 1000, false, "test").unwrap());
        // Another user's directory could have its children renamed.
        let err = check_ancestor(d, 1001, 0o40755, 1000, false, "test").unwrap_err();
        assert!(err.to_string().contains("owned by uid 1001"), "{err}");
        // Writable by others and not sticky: anyone could replace children.
        let err = check_ancestor(d, 0, 0o40777, 1000, false, "test").unwrap_err();
        assert!(err.to_string().contains("not sticky"), "{err}");
        let err = check_ancestor(d, 1000, 0o40770, 1000, false, "test").unwrap_err();
        assert!(err.to_string().contains("mode 0770"), "{err}");
        // Sticky and shared (/tmp): allowed, and reported as shared...
        assert!(check_ancestor(d, 0, 0o41777, 1000, false, "test").unwrap());
        // ...so what we use inside it must be ours, not even root's.
        assert!(check_ancestor(d, 1000, 0o40700, 1000, true, "test").is_ok());
        let err = check_ancestor(d, 0, 0o40755, 1000, true, "test").unwrap_err();
        assert!(err.to_string().contains("shared sticky"), "{err}");
    }

    #[test]
    fn parent_dir_rules() {
        let d = Path::new("/x");
        assert!(check_parent_dir(d, true, 1000, 0o40700, 1000, "test").is_ok());
        assert!(check_parent_dir(d, true, 1000, 0o40755, 1000, "test").is_ok());
        let err = check_parent_dir(d, true, 0, 0o40700, 1000, "test").unwrap_err();
        assert!(err.to_string().contains("owned by uid 0"), "{err}");
        let err = check_parent_dir(d, true, 1000, 0o40775, 1000, "test").unwrap_err();
        assert!(err.to_string().contains("writable by group"), "{err}");
        let err = check_parent_dir(d, true, 1000, 0o41777, 1000, "test").unwrap_err();
        assert!(err.to_string().contains("mode 1777"), "{err}");
        assert!(check_parent_dir(d, false, 1000, 0o700, 1000, "test").is_err());
    }

    /// A socket directly under `/` makes `/` the socket's directory, so it
    /// must pass the socket-directory rules, not only the ancestor ones.
    #[test]
    fn root_as_the_socket_directory_gets_the_socket_directory_rules() {
        let got = open_private_dir(Path::new("/"), "test socket", CreateMissing::Last);
        if euid() == 0 {
            // root owns / and it isn't group/world-writable on a sane system.
            assert!(got.is_ok(), "{:?}", got.err());
        } else {
            let err = got.expect_err("/ is root's, not ours: refused");
            assert!(
                err.to_string()
                    .contains("refusing to use / for the test socket"),
                "{err}"
            );
        }
    }

    fn cred(uid: u32) -> PeerCred {
        PeerCred(Ok(Cred {
            uid,
            gid: uid,
            pid: Some(42),
        }))
    }

    #[test]
    fn peer_with_our_uid_is_allowed() {
        assert_eq!(check_peer(&cred(1000), 1000), Ok(()));
    }

    #[test]
    fn peer_with_another_uid_is_rejected() {
        let err = check_peer(&cred(1001), 1000).unwrap_err();
        assert!(err.contains("peer uid 1001 (pid 42)"), "{err}");
        // root is not special: root's clients don't get in either.
        assert!(check_peer(&cred(0), 1000).is_err());
    }

    #[test]
    fn unreadable_peer_creds_are_rejected() {
        let err = check_peer(&PeerCred(Err("ENOTSOCK".into())), 1000).unwrap_err();
        assert!(err.contains("cannot read peer credentials"), "{err}");
    }
}
