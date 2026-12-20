//! Spawn worker processes from one thread that never exits.
//!
//! `PR_SET_PDEATHSIG` fires when the *thread* that forked the child exits,
//! not the process. Forking from whatever thread happens to poll a future
//! (a `spawn_blocking` thread retires after ten idle seconds; a test's
//! runtime thread ends with the test) would kill healthy workers. So every
//! fork happens on a dedicated thread that lives as long as the process.
//! The thread enters the caller's runtime context, so the `tokio::process`
//! child (its pipes and reaping) belongs to the caller's runtime.
//!
//! The thread is serial and `Command::spawn` is synchronous, so a requester
//! may give up (shutdown, its timeout) while its job is queued or being
//! forked. Then:
//! - a queued job is skipped: the thread checks, just before forking,
//!   whether anyone still waits for the child;
//! - a child forked for nobody (the requester left while `spawn` ran) is
//!   SIGKILLed with its process group while it is still our unreaped child,
//!   then reaped, by whichever side holds it: the thread, if the requester
//!   was gone when the child was ready ([`kill_late_child`]), or the
//!   requester's [`Pending`], if it gave up with the child already sent;
//! - the job's [`SpawnClaim`] is held until the job is settled, so
//!   `shutdown()` sees spawns still in progress and the notebook's name
//!   stays reserved. A forked child travels with the claim, so whoever
//!   holds the child holds the claim: the requester keeps it until the
//!   child is a worker or its teardown is settled (reaped, or recorded as
//!   lingering, which reserves the name from then on). A spawn error drops
//!   the thread's share before replying. Either way the claim has ended by
//!   the time the requester has its answer, so a failed create never finds
//!   its own job still counted as in progress.

use super::worker_executor::{SpawnClaim, kill_late_child};
use std::io;
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use tokio::process::{Child, Command};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// What the spawner thread answers: the child with the job's claim, or why
/// it couldn't fork.
type Reply = io::Result<(Child, Arc<SpawnClaim>)>;

struct SpawnRequest {
    command: Command,
    runtime: Handle,
    /// A forked child travels with the job's claim, so whoever holds the
    /// child holds the claim; a spawn error releases it before the reply.
    reply: oneshot::Sender<Reply>,
    claim: Arc<SpawnClaim>,
    #[cfg(test)]
    hooks: super::hooks::Hooks,
}

fn spawner() -> &'static mpsc::Sender<SpawnRequest> {
    static SPAWNER: OnceLock<mpsc::Sender<SpawnRequest>> = OnceLock::new();
    SPAWNER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<SpawnRequest>();
        std::thread::Builder::new()
            .name("scry-worker-spawner".into())
            .spawn(move || {
                // `tx` lives in the static, so this loop never ends and the
                // thread never exits.
                for req in rx {
                    run_job(req);
                }
            })
            .expect("spawn the scry-worker-spawner thread");
        tx
    })
}

fn run_job(req: SpawnRequest) {
    let SpawnRequest {
        mut command,
        runtime,
        reply,
        claim,
        #[cfg(test)]
        hooks,
    } = req;
    #[cfg(test)]
    hooks.hold(super::hooks::SpawnHold::BeforeSpawn);
    if reply.is_closed() {
        tracing::debug!("skipped a worker spawn: its requester gave up while it was queued");
        return; // drops the command (closing our copies of its fds) and the claim
    }
    let result = {
        let _ctx = runtime.enter();
        command.spawn()
    };
    // Our copies of the worker's ends of its pipes and socket close now, so
    // they see EOF when the worker's side closes.
    drop(command);
    #[cfg(test)]
    {
        if result.is_ok() {
            hooks
                .spawned
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        hooks.hold(super::hooks::SpawnHold::AfterSpawn);
    }
    let result = match result {
        Ok(child) => Ok((child, claim)),
        Err(e) => {
            // No process: nothing to account for once the requester knows.
            drop(claim);
            Err(e)
        }
    };
    // A child comes back if the requester left while we forked.
    let late = reply.send(result).err().and_then(Result::ok);
    // Done with the job otherwise: the claim went with the reply, or was
    // dropped with the spawn error.
    #[cfg(test)]
    if late.is_none() {
        hooks.hold(super::hooks::SpawnHold::AfterReply);
    }
    if let Some((child, claim)) = late {
        tracing::warn!("a worker was forked after its requester gave up; killing it");
        kill_late_child(child, Some(&runtime), claim);
    }
}

/// A spawn job's reply. Dropping it gives the job up: a queued job is then
/// skipped, and a child already sent is killed with its process group.
pub struct Pending {
    rx: Option<oneshot::Receiver<Reply>>,
    claim: Option<Arc<SpawnClaim>>,
}

impl Pending {
    /// Wait for the child, with the job's claim: the caller holds it until
    /// it has a worker or has settled the child's teardown (reaped, or
    /// recorded as lingering). Cancel-safe: if this future is dropped, the
    /// `Pending` still owns the reply.
    pub async fn child(&mut self) -> io::Result<(Child, Arc<SpawnClaim>)> {
        let rx = self.rx.as_mut().expect("child() is called once");
        let result = rx.await;
        self.rx = None;
        // Our own share ends here; a child's travels on with it.
        self.claim = None;
        result.map_err(|_| io::Error::other("the worker spawner thread dropped the request"))?
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        // From here the thread can't send: it skips the job if it hasn't
        // started it, or kills the child itself if it is forking it now.
        rx.close();
        if let Ok(Ok((child, claim))) = rx.try_recv() {
            // Sent just before we gave up: ours to clean up.
            kill_late_child(child, Handle::try_current().ok().as_ref(), claim);
        }
    }
}

/// Queue `command` for the spawner thread. Must be called inside a tokio
/// runtime; the child is registered with that runtime. `claim` is held until
/// the job is done with (see the module docs).
pub fn submit(
    command: Command,
    claim: SpawnClaim,
    #[cfg(test)] hooks: super::hooks::Hooks,
) -> io::Result<Pending> {
    let (reply, rx) = oneshot::channel();
    let claim = Arc::new(claim);
    spawner()
        .send(SpawnRequest {
            command,
            runtime: Handle::current(),
            reply,
            claim: claim.clone(),
            #[cfg(test)]
            hooks: hooks.clone(),
        })
        .map_err(|_| io::Error::other("the worker spawner thread is gone"))?;
    #[cfg(test)]
    hooks
        .queued
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(Pending {
        rx: Some(rx),
        claim: Some(claim),
    })
}
