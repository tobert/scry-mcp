//! Test-only hooks into the executor's process machinery.
//!
//! Some failure paths can't be produced on demand by a real process: a
//! worker stuck in the kernel after SIGKILL (uninterruptible sleep), a fork
//! that takes longer than its requester waits. These hooks let a test stand
//! in for them. The whole module is `cfg(test)`, so
//! the shipped binary and the integration tests (which link the crate
//! built without `cfg(test)`) carry none of it; the tests that use it are
//! unit tests in `worker_executor/tests.rs`. [`Gate`] is also used by the
//! board-lease tests in `server.rs`.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::watch;

#[derive(Debug, Clone, Default)]
pub struct Hooks {
    /// While this holds `true`, waiting to reap a worker doesn't start, as
    /// if the kernel hadn't let it go yet.
    pub stall_reap: Option<watch::Receiver<bool>>,
    /// Replaces [`super::REAP_TIMEOUT`].
    pub reap_timeout: Option<Duration>,
    /// Hold this executor's spawn jobs on the spawner thread at a point.
    pub spawn_gate: Option<(SpawnHold, Arc<Gate>)>,
    /// How many spawn jobs this executor put on the spawner's queue.
    pub queued: Arc<AtomicUsize>,
    /// How many of this executor's spawn jobs forked a process.
    pub spawned: Arc<AtomicUsize>,
    /// Fail the requester's setup of a worker it was just handed (where it
    /// opens the worker's pidfd), as an exhausted fd table would.
    pub fail_setup_after_spawn: bool,
}

impl Hooks {
    /// Called by the spawner thread at `at`: blocks there while the gate
    /// is set for `at` and not released.
    pub fn hold(&self, at: SpawnHold) {
        if let Some((point, gate)) = &self.spawn_gate
            && *point == at
        {
            gate.pass();
        }
    }
}

/// Where the spawner thread holds a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnHold {
    /// Taken off the queue, nothing done yet.
    BeforeSpawn,
    /// Forked (the child runs), not yet handed to the requester.
    AfterSpawn,
    /// The reply (child or spawn error) is sent; the thread is not yet
    /// done with the job.
    AfterReply,
}

/// Blocks a thread at a point until released. Once released, stays open.
#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct GateState {
    reached: bool,
    released: bool,
}

impl Gate {
    pub fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.reached = true;
        while !state.released {
            state = self.cv.wait(state).unwrap();
        }
    }

    /// Whether a thread has reached the gate.
    pub fn reached(&self) -> bool {
        self.state.lock().unwrap().reached
    }

    pub fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.cv.notify_all();
    }
}
