//! Test-only hooks into the executor's process machinery.
//!
//! Some failure paths can't be produced on demand by a real process: a
//! worker stuck in the kernel after SIGKILL (uninterruptible sleep). These
//! hooks let a test stand in for them. The whole module is `cfg(test)`, so
//! the shipped binary and the integration tests (which link the crate
//! built without `cfg(test)`) carry none of it; the tests that use it are
//! unit tests in `worker_executor/tests.rs`.

use std::time::Duration;
use tokio::sync::watch;

#[derive(Debug, Clone, Default)]
pub struct Hooks {
    /// While this holds `true`, waiting to reap a worker doesn't start, as
    /// if the kernel hadn't let it go yet.
    pub stall_reap: Option<watch::Receiver<bool>>,
    /// Replaces [`super::REAP_TIMEOUT`].
    pub reap_timeout: Option<Duration>,
}
