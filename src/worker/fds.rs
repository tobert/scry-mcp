//! File-descriptor plumbing for the worker process.
//!
//! The server starts a worker with:
//!
//! - fd 0: one end of a Unix socketpair, the protocol channel;
//! - fd 1, fd 2: the write ends of two pipes whose read ends the *server*
//!   holds. Everything written there (`print`, `os.write(1, ...)`, C
//!   `printf`, subprocesses, Python's own fatal-error dump) is cell output,
//!   and it survives the worker dying because the server owns the pipe.
//!
//! [`isolate_protocol`] runs first thing, before Python exists: it moves the
//! socket to a private close-on-exec descriptor and points fd 0 at
//! `/dev/null`, so `input()` and reads from fd 0 get EOF instead of protocol
//! bytes, and subprocesses never inherit the channel. Only code that goes
//! looking for the descriptor by number can touch it.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn dup_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    // Start at 10 to keep the private descriptor out of the low numbers
    // people reach for by hand.
    let new = cvt(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// Take the protocol socket off fd 0 and put `/dev/null` there.
pub fn isolate_protocol() -> io::Result<UnixStream> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstat(0, &mut st) })?;
    if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(io::Error::other(
            "stdin is not a socket; `scry-mcp worker` is internal and only the scry server starts it",
        ));
    }
    let proto = dup_cloexec(0)?;
    let devnull: OwnedFd = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?
        .into();
    // dup2 clears close-on-exec on fd 0, so subprocesses inherit /dev/null.
    cvt(unsafe { libc::dup2(devnull.as_raw_fd(), 0) })?;
    Ok(UnixStream::from(proto))
}
