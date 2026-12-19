//! Private Unix domain sockets: where they go, how they're bound, who may
//! connect, and how they're cleaned up.
//!
//! Both the MCP socket (`serve --socket`) and a `unix:` gallery use these
//! rules:
//!
//! - The parent directory is created 0700 if missing. An existing parent must
//!   be owned by our effective uid and not group- or world-writable;
//!   otherwise we refuse to start (someone else could swap the socket).
//! - `PATH.lock` beside the socket is `flock`ed for the server's lifetime, so
//!   two scry processes can't both decide a socket is stale and unlink each
//!   other's (the lock file itself is never removed).
//! - An existing path that is a socket with a live listener is another
//!   server: refuse to start. One that refuses connections is stale: unlink
//!   it and bind. A socket owned by another uid, and anything that isn't a
//!   socket, is never touched.
//! - The socket file is 0600.
//! - Every connection's peer credentials (`SO_PEERCRED`) are checked; a peer
//!   whose uid isn't our euid gets 403 ([`peer_cred_layer`]).
//! - On shutdown the socket is unlinked only if the path is still our inode
//!   ([`SocketGuard`]).

use anyhow::{Context, bail};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::serve::IncomingStream;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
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

/// Unlinks the socket path on drop, but only if the path is still the inode
/// we bound (a later server may have replaced it). Holds the path's lock
/// until then.
///
/// POSIX has no unlink-by-inode, so a process running as *our* uid could
/// still swap the path between the check and the unlink. The parent
/// directory admits no one else, and the check covers the realistic case: a
/// later server replaced the socket.
#[derive(Debug)]
pub struct SocketGuard {
    path: PathBuf,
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
        match fs::symlink_metadata(&self.path) {
            Ok(meta)
                if meta.file_type().is_socket()
                    && meta.dev() == self.dev
                    && meta.ino() == self.ino =>
            {
                match fs::remove_file(&self.path) {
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
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tracing::warn!("socket {} was already removed", self.path.display())
            }
            Err(e) => tracing::warn!("cannot check socket {}: {e}", self.path.display()),
        }
    }
}

/// Bind a private socket at `path` following the module's rules. `what`
/// names the socket in errors ("MCP socket", "gallery socket").
pub async fn bind_private(path: &Path, what: &str) -> anyhow::Result<PrivateSocket> {
    let path = std::path::absolute(path)
        .with_context(|| format!("cannot resolve {what} path {}", path.display()))?;
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        bail!("{what} path {} has no parent directory", path.display());
    };
    if path.file_name().is_none() {
        bail!("{what} path {} has no file name", path.display());
    }

    prepare_parent(parent, what)?;
    let lock = lock_path(&path, what)?;
    clear_stale(&path, what).await?;

    let listener = UnixListener::bind(&path)
        .with_context(|| format!("cannot bind {what} at {}", path.display()))?;
    // The parent is ours and not writable by anyone else, so nobody can swap
    // the file between bind and chmod.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot chmod 0600 {what} {}", path.display()))?;
    let meta = fs::symlink_metadata(&path)
        .with_context(|| format!("cannot stat the {what} just bound at {}", path.display()))?;
    Ok(PrivateSocket {
        listener,
        guard: SocketGuard {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
            _lock: lock,
        },
    })
}

/// Take an exclusive, non-blocking `flock` on `PATH.lock`, held as long as
/// the returned file is open. Failing means another scry process holds it.
fn lock_path(path: &Path, what: &str) -> anyhow::Result<fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .with_context(|| format!("cannot open the {what} lock {}", lock_path.display()))?;
    // SAFETY: flock on a valid, owned fd.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::WouldBlock {
            bail!(
                "another scry-mcp process is already serving (or starting on) {}: its lock \
                 {} is held. Stop it, or use a different path for the {what}.",
                path.display(),
                lock_path.display()
            );
        }
        return Err(e).with_context(|| format!("cannot lock {}", lock_path.display()));
    }
    Ok(file)
}

/// Create `dir` 0700 if it doesn't exist (its parent must), then insist it is
/// ours and not writable by group or others.
fn prepare_parent(dir: &Path, what: &str) -> anyhow::Result<()> {
    match fs::metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .with_context(|| {
                    format!(
                        "cannot create the {what} directory {} (its parent must exist)",
                        dir.display()
                    )
                })?;
            tracing::info!("created {} (mode 0700) for the {what}", dir.display());
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("cannot stat {what} directory {}", dir.display()));
        }
    }
    let meta = fs::metadata(dir)
        .with_context(|| format!("cannot stat {what} directory {}", dir.display()))?;
    check_parent_dir(dir, meta.is_dir(), meta.uid(), meta.mode(), euid())
}

/// The ownership and mode rules for a socket's parent directory, as a pure
/// function so they can be tested without chown.
pub fn check_parent_dir(
    dir: &Path,
    is_dir: bool,
    owner: u32,
    mode: u32,
    euid: u32,
) -> anyhow::Result<()> {
    if !is_dir {
        bail!("{} is not a directory", dir.display());
    }
    if owner != euid {
        bail!(
            "refusing to put a socket in {}: it is owned by uid {owner}, not by this \
             process (euid {euid}). Use a directory you own, mode 0700.",
            dir.display()
        );
    }
    if mode & 0o022 != 0 {
        bail!(
            "refusing to put a socket in {}: it is writable by group or others (mode {:04o}), \
             so another user could replace the socket. Use a directory only you can write \
             to (chmod 0700).",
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

async fn clear_stale(path: &Path, what: &str) -> anyhow::Result<()> {
    match inspect_existing(path, what).await? {
        Existing::Nothing => Ok(()),
        Existing::Stale => {
            fs::remove_file(path)
                .with_context(|| format!("cannot remove stale {what} {}", path.display()))?;
            tracing::info!(
                "removed stale {what} {} (nothing was listening)",
                path.display()
            );
            Ok(())
        }
    }
}

async fn inspect_existing(path: &Path, what: &str) -> anyhow::Result<Existing> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Existing::Nothing),
        Err(e) => return Err(e).with_context(|| format!("cannot stat {}", path.display())),
    };
    if !meta.file_type().is_socket() {
        bail!(
            "{} exists and is not a socket; refusing to replace it. Remove it yourself or \
             choose another path for the {what}.",
            path.display()
        );
    }
    if meta.uid() != euid() {
        bail!(
            "{} is a socket owned by uid {}, not by this process (euid {}); refusing to \
             replace it.",
            path.display(),
            meta.uid(),
            euid()
        );
    }
    // Non-blocking connect, bounded: a wedged listener with a full backlog
    // must not hang startup.
    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::UnixStream::connect(path),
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

impl axum::extract::connect_info::Connected<IncomingStream<'_, UnixListener>> for PeerCred {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        PeerCred(
            stream
                .io()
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
    fn parent_dir_rules() {
        let d = Path::new("/x");
        assert!(check_parent_dir(d, true, 1000, 0o40700, 1000).is_ok());
        assert!(check_parent_dir(d, true, 1000, 0o40755, 1000).is_ok());
        let err = check_parent_dir(d, true, 0, 0o40700, 1000).unwrap_err();
        assert!(err.to_string().contains("owned by uid 0"), "{err}");
        let err = check_parent_dir(d, true, 1000, 0o40775, 1000).unwrap_err();
        assert!(err.to_string().contains("writable by group"), "{err}");
        let err = check_parent_dir(d, true, 1000, 0o41777, 1000).unwrap_err();
        assert!(err.to_string().contains("mode 1777"), "{err}");
        assert!(check_parent_dir(d, false, 1000, 0o700, 1000).is_err());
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
