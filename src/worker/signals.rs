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
    let (queued, id) = unsafe {
        let info = &*info;
        (
            info.si_code == libc::SI_QUEUE,
            info.si_value().sival_ptr.addr() as u64,
        )
    };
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

/// The server's side: interrupt cell `id` in worker `pid`.
pub fn interrupt(pid: u32, id: u64) -> io::Result<()> {
    let value = libc::sigval {
        sival_ptr: std::ptr::without_provenance_mut(id as usize),
    };
    if unsafe { libc::sigqueue(pid as libc::pid_t, libc::SIGINT, value) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
