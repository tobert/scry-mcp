//! SIGINT → `KeyboardInterrupt`, for the right cell only.
//!
//! The server interrupts a cell with `sigqueue(pid, SIGINT, cell_id)`. A
//! plain Python handler can't see that id, which leaves two races:
//!
//! - a deadline SIGINT that lands just after its cell finished would raise
//!   `KeyboardInterrupt` at the first bytecode of the *next* cell;
//! - an interrupt sent just after `Run` but before the worker starts the
//!   cell would be lost (or wrongly discarded as stale).
//!
//! So the C-level SIGINT handler is ours: it records the highest cell id
//! asked to stop and trips Python's interrupt (`PyErr_SetInterruptEx`, which
//! is async-signal-safe) only if that cell is the one running. When a cell
//! starts it checks whether it was already asked to stop. When it ends, any
//! trip still pending is discarded.
//!
//! An untagged SIGINT (`kill -INT` by a person) interrupts whatever cell is
//! running. If user code replaces the handler (`signal.signal(SIGINT, ...)`)
//! these guarantees are gone, but the server still escalates to SIGKILL.
//!
//! **Invariant: the check-and-trip only ever runs on the main thread** (the
//! one running cells; its tid is the pid). The main thread can't be inside
//! `begin_cell`/`end_cell`/the post-cell signal check while its own handler
//! runs, so "is this cell current? then trip" is atomic with respect to cell
//! teardown, and a late signal can't trip Python after the cell ended. It
//! also makes the main thread's blocking syscall (`time.sleep`, `read`)
//! return EINTR, which tripping from another thread would not.
//!
//! The server keeps the invariant by sending thread-directed signals
//! ([`interrupt`] uses `rt_tgsigqueueinfo` to tid == pid). Anything else (a
//! process-directed `kill`/`sigqueue` the kernel hands to a background
//! thread, or a thread signalled directly) is forwarded by the handler to
//! the main thread, payload intact, and handled there.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

/// The running cell's id, or 0 between cells.
static CURRENT: AtomicU64 = AtomicU64::new(0);
/// The highest cell id the server has asked to interrupt.
static REQUESTED: AtomicU64 = AtomicU64::new(0);

fn trip() {
    // SAFETY: documented as async-signal-safe and callable without the GIL.
    // With Python's SIGINT handler set to default_int_handler (see
    // `python::init_interpreter`), the main thread raises KeyboardInterrupt
    // at its next eval-breaker check, or when a blocking call gets EINTR.
    unsafe { pyo3::ffi::PyErr_SetInterruptEx(libc::SIGINT) };
}

extern "C" fn on_sigint(_sig: libc::c_int, info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    let saved_errno = unsafe { *libc::__errno_location() };
    // getpid/gettid/tgkill/rt_tgsigqueueinfo are plain syscalls:
    // async-signal-safe.
    let pid = unsafe { libc::getpid() };
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t;
    let queued = unsafe { (*info).si_code == libc::SI_QUEUE };
    if tid != pid {
        // Not the main thread: hand the signal to it (see the module docs).
        // A thread-directed signal to the main thread can't come back here.
        unsafe {
            if queued {
                // si_code SI_QUEUE (negative) may be sent to any thread of
                // our own process; the payload travels unchanged.
                libc::syscall(libc::SYS_rt_tgsigqueueinfo, pid, pid, libc::SIGINT, info);
            } else {
                // A non-negative si_code can't be forged from a non-leader
                // thread; untagged needs no payload anyway.
                libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGINT);
            }
            *libc::__errno_location() = saved_errno;
        }
        return;
    }
    let id = unsafe { (*info).si_value().sival_ptr.addr() as u64 };
    if queued {
        REQUESTED.fetch_max(id, Ordering::SeqCst);
        if id != 0 && CURRENT.load(Ordering::SeqCst) == id {
            trip();
        }
    } else if CURRENT.load(Ordering::SeqCst) != 0 {
        trip();
    }
    unsafe { *libc::__errno_location() = saved_errno };
}

/// Install the handler. Call after Python is initialized and its SIGINT
/// handler is `default_int_handler`. No `SA_RESTART`: blocking calls like
/// `time.sleep` must return EINTR so Python notices the interrupt.
pub fn install() -> io::Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Mark cell `id` as running; if it was asked to stop before it started,
/// trip now so it raises at its first bytecode.
pub fn begin_cell(id: u64) {
    CURRENT.store(id, Ordering::SeqCst);
    if REQUESTED.load(Ordering::SeqCst) >= id {
        trip();
    }
}

/// Mark no cell as running. Signals for this cell arriving from now on are
/// ignored; the caller must then discard any trip already pending.
pub fn end_cell() {
    CURRENT.store(0, Ordering::SeqCst);
}

/// `siginfo_t` as the kernel reads it for `SI_QUEUE` (the `_rt` member of
/// the union), padded to the full 128 bytes. The libc crate doesn't expose
/// the union fields for writing. Generic Linux layout (x86, ARM, RISC-V;
/// not MIPS, which orders `si_code` before `si_errno`). The const block
/// below checks every field's offset against libc's `siginfo_t`, so a
/// target with another layout fails to build rather than sending garbage.
#[repr(C)]
struct QueuedSigInfo {
    si_signo: libc::c_int,
    si_errno: libc::c_int,
    si_code: libc::c_int,
    // The union is pointer-aligned: on 64-bit it starts at offset 16.
    #[cfg(target_pointer_width = "64")]
    _align: libc::c_int,
    si_pid: libc::pid_t,
    si_uid: libc::uid_t,
    si_value: libc::sigval,
    _pad: [u8; SIGINFO_PAD],
}

#[cfg(target_pointer_width = "64")]
const SIGINFO_PAD: usize = 128 - 32;
#[cfg(target_pointer_width = "32")]
const SIGINFO_PAD: usize = 128 - 24;
#[cfg(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "mips32r6",
    target_arch = "mips64r6"
))]
compile_error!("QueuedSigInfo assumes the generic Linux siginfo_t layout; MIPS differs");

const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<QueuedSigInfo>() == size_of::<libc::siginfo_t>());
    // The header, where libc says it is.
    assert!(offset_of!(QueuedSigInfo, si_signo) == offset_of!(libc::siginfo_t, si_signo));
    assert!(offset_of!(QueuedSigInfo, si_errno) == offset_of!(libc::siginfo_t, si_errno));
    assert!(offset_of!(QueuedSigInfo, si_code) == offset_of!(libc::siginfo_t, si_code));
    // The union starts after the three ints, aligned for its widest member
    // (the pointer in `sigval`); `_rt` is pid, uid, then the sigval.
    let union_at = (3 * size_of::<libc::c_int>()).next_multiple_of(align_of::<libc::sigval>());
    assert!(offset_of!(QueuedSigInfo, si_pid) == union_at);
    assert!(offset_of!(QueuedSigInfo, si_uid) == union_at + size_of::<libc::pid_t>());
    assert!(
        offset_of!(QueuedSigInfo, si_value)
            == (union_at + size_of::<libc::pid_t>() + size_of::<libc::uid_t>())
                .next_multiple_of(align_of::<libc::sigval>())
    );
    // And libc's own accessors read pid and uid back from where we wrote
    // them (the sigval is checked at run time: see the tests).
    let probe = QueuedSigInfo {
        si_signo: libc::SIGINT,
        si_errno: 0,
        si_code: libc::SI_QUEUE,
        #[cfg(target_pointer_width = "64")]
        _align: 0,
        si_pid: 0x1234,
        si_uid: 0x5678,
        si_value: libc::sigval {
            sival_ptr: std::ptr::null_mut(),
        },
        _pad: [0; SIGINFO_PAD],
    };
    // SAFETY: same size (asserted above), and every byte is initialized.
    let info: libc::siginfo_t = unsafe { std::mem::transmute(probe) };
    assert!(info.si_signo == libc::SIGINT && info.si_code == libc::SI_QUEUE);
    assert!(unsafe { info.si_pid() } == 0x1234 && unsafe { info.si_uid() } == 0x5678);
};

/// The server's side: interrupt cell `id` in worker `pid`, delivering
/// SIGINT to its main thread (tid == pid) so the handler never runs on
/// another thread (see the module docs).
///
/// The caller must own `pid` as an unreaped child, so it can't name a
/// reused process.
pub fn interrupt(pid: u32, id: u64) -> io::Result<()> {
    let info = QueuedSigInfo {
        si_signo: libc::SIGINT,
        si_errno: 0,
        si_code: libc::SI_QUEUE,
        #[cfg(target_pointer_width = "64")]
        _align: 0,
        si_pid: unsafe { libc::getpid() },
        si_uid: unsafe { libc::getuid() },
        si_value: libc::sigval {
            sival_ptr: std::ptr::without_provenance_mut(id as usize),
        },
        _pad: [0; SIGINFO_PAD],
    };
    let pid = pid as libc::pid_t;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_tgsigqueueinfo,
            pid,
            pid,
            libc::SIGINT,
            &info as *const QueuedSigInfo,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cell id we write is the one libc (and so the worker's handler)
    /// reads back.
    #[test]
    fn libc_reads_back_the_cell_id_we_queue() {
        let id: u64 = 0x0123_4567;
        let probe = QueuedSigInfo {
            si_signo: libc::SIGINT,
            si_errno: 0,
            si_code: libc::SI_QUEUE,
            #[cfg(target_pointer_width = "64")]
            _align: 0,
            si_pid: 1,
            si_uid: 2,
            si_value: libc::sigval {
                sival_ptr: std::ptr::without_provenance_mut(id as usize),
            },
            _pad: [0; SIGINFO_PAD],
        };
        // SAFETY: same size (asserted at compile time), fully initialized.
        let info: libc::siginfo_t = unsafe { std::mem::transmute(probe) };
        assert_eq!(unsafe { info.si_value() }.sival_ptr.addr() as u64, id);
    }
}
