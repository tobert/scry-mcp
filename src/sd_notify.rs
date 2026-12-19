//! systemd readiness notification (`sd_notify(3)`), for `serve` under a
//! `Type=notify` unit (`contrib/systemd/scry-mcp.service`).
//!
//! The service manager passes a datagram socket address in `NOTIFY_SOCKET`:
//! a filesystem path, or `@name` for Linux's abstract namespace. We send
//! `READY=1` once the MCP socket is serving and the runtime (executor,
//! loadout probes, archive) has started, and `STOPPING=1` when shutdown
//! begins. That's a few bytes on an unbound `AF_UNIX` datagram socket; no
//! crate needed.
//!
//! The variable is read and removed from our environment at startup, before
//! any thread or worker exists, so Python workers never inherit it (with
//! `NotifyAccess=all`, a cell could otherwise tell systemd we're stopping).
//!
//! A value we can't use (relative path, `vsock:`, empty) stops startup: a
//! READY=1 that can never be sent would only surface as a start timeout. A
//! send that fails is logged as an error and serving goes on: if the
//! manager is still waiting, it times the start out (`TimeoutStartSec`) and
//! stops us.

use anyhow::bail;
use std::ffi::{OsStr, OsString};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;
use std::time::Duration;

/// The environment variable systemd sets for `Type=notify` services.
pub const NOTIFY_SOCKET: &str = "NOTIFY_SOCKET";

/// How long one notification may block on a full receive queue.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// Where to send notifications: the service manager's socket.
#[derive(Debug)]
pub struct Notifier {
    addr: SocketAddr,
    /// `NOTIFY_SOCKET` as given, for messages.
    shown: String,
}

/// Remove `NOTIFY_SOCKET` from the environment and return its value.
///
/// # Safety
///
/// No other thread may exist (or at least none may read or write the
/// environment): call it from `main` before starting a runtime. See
/// [`std::env::remove_var`].
pub unsafe fn take_from_env() -> Option<OsString> {
    let value = std::env::var_os(NOTIFY_SOCKET)?;
    // SAFETY: the caller guarantees we are single-threaded.
    unsafe { std::env::remove_var(NOTIFY_SOCKET) };
    Some(value)
}

impl Notifier {
    /// A notifier for a `NOTIFY_SOCKET` value: an absolute path, or `@name`
    /// for an abstract socket.
    pub fn new(value: &OsStr) -> anyhow::Result<Self> {
        let bytes = value.as_bytes();
        let addr = match bytes.first() {
            Some(b'/') => SocketAddr::from_pathname(Path::new(value)),
            Some(b'@') if bytes.len() > 1 => SocketAddr::from_abstract_name(&bytes[1..]),
            _ => bail!(
                "{NOTIFY_SOCKET}={value:?} is not an address scry can notify: it supports an \
                 absolute path or an @abstract name (not vsock: or a relative path)"
            ),
        };
        let addr = match addr {
            Ok(addr) => addr,
            Err(e) => bail!("{NOTIFY_SOCKET}={value:?}: {e}"),
        };
        Ok(Self {
            addr,
            shown: value.to_string_lossy().into_owned(),
        })
    }

    /// Send `state` (newline-separated `KEY=VALUE` assignments). A failure
    /// is logged as an error, never returned: see the module docs.
    pub fn notify(&self, state: &str) {
        let first = state.lines().next().unwrap_or_default();
        match self.send(state) {
            Ok(()) => tracing::debug!("sd_notify: sent {first} to {}", self.shown),
            Err(e) => tracing::error!(
                "sd_notify: sending {first} to {NOTIFY_SOCKET}={} failed: {e}. Under a systemd \
                 Type=notify unit the service manager won't see it (a missing READY=1 ends in \
                 a start timeout); scry keeps serving",
                self.shown
            ),
        }
    }

    fn send(&self, state: &str) -> std::io::Result<()> {
        let sock = UnixDatagram::unbound()?;
        sock.set_write_timeout(Some(SEND_TIMEOUT))?;
        let sent = sock.send_to_addr(state.as_bytes(), &self.addr)?;
        if sent != state.len() {
            return Err(std::io::Error::other(format!(
                "sent {sent} of {} bytes",
                state.len()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recv(sock: &UnixDatagram) -> String {
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 512];
        let n = sock.recv(&mut buf).expect("a notification");
        String::from_utf8(buf[..n].to_vec()).unwrap()
    }

    #[test]
    fn sends_to_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let sock = UnixDatagram::bind(&path).unwrap();
        let n = Notifier::new(path.as_os_str()).unwrap();
        n.notify("READY=1\nSTATUS=hi");
        assert_eq!(recv(&sock), "READY=1\nSTATUS=hi");
    }

    #[test]
    fn sends_to_an_abstract_name() {
        let name = format!("scry-sd-notify-unit-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let sock = UnixDatagram::bind_addr(&addr).unwrap();
        let n = Notifier::new(OsStr::new(&format!("@{name}"))).unwrap();
        n.notify("STOPPING=1");
        assert_eq!(recv(&sock), "STOPPING=1");
    }

    #[test]
    fn unusable_values_are_refused() {
        for bad in ["", "@", "relative", "vsock:2:1234", "./x"] {
            let err = Notifier::new(OsStr::new(bad)).unwrap_err().to_string();
            assert!(err.contains("NOTIFY_SOCKET"), "{bad:?}: {err}");
            assert!(err.contains(&format!("{bad:?}")), "{bad:?}: {err}");
        }
        let long = format!("/{}", "x".repeat(200));
        let err = Notifier::new(OsStr::new(&long)).unwrap_err().to_string();
        assert!(err.contains("NOTIFY_SOCKET"), "{err}");
    }

    #[test]
    fn a_failed_send_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let n = Notifier::new(dir.path().join("nobody").as_os_str()).unwrap();
        assert!(n.send("READY=1").is_err());
        n.notify("READY=1"); // logs; must not panic
    }
}
