//! Spawn worker processes from one thread that never exits.
//!
//! `PR_SET_PDEATHSIG` fires when the *thread* that forked the child exits,
//! not the process. Forking from whatever thread happens to poll a future
//! (a `spawn_blocking` thread retires after ten idle seconds; a test's
//! runtime thread ends with the test) would kill healthy workers. So every
//! fork happens on a dedicated thread that lives as long as the process.
//! The thread enters the caller's runtime context, so the `tokio::process`
//! child (its pipes and reaping) belongs to the caller's runtime.

use std::io;
use std::sync::OnceLock;
use std::sync::mpsc;
use tokio::process::{Child, Command};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

struct SpawnRequest {
    command: Command,
    runtime: Handle,
    reply: oneshot::Sender<io::Result<Child>>,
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
                for mut req in rx {
                    let _ctx = req.runtime.enter();
                    // The caller may have given up; the child is then dropped
                    // here and killed by kill_on_drop.
                    let _ = req.reply.send(req.command.spawn());
                }
            })
            .expect("spawn the scry-worker-spawner thread");
        tx
    })
}

/// Spawn `command` on the spawner thread. Must be called inside a tokio
/// runtime; the child is registered with that runtime.
pub async fn spawn(command: Command) -> io::Result<Child> {
    let (reply, rx) = oneshot::channel();
    spawner()
        .send(SpawnRequest {
            command,
            runtime: Handle::current(),
            reply,
        })
        .map_err(|_| io::Error::other("the worker spawner thread is gone"))?;
    rx.await
        .map_err(|_| io::Error::other("the worker spawner thread dropped the request"))?
}
