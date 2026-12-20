//! A small HTTP/1.1 server loop for scry's listeners (the MCP socket and the
//! gallery), in place of `axum::serve`.
//!
//! `axum::serve` spawns every connection as a detached task, so aborting it
//! stops accepting but leaves accepted connections (keep-alive, SSE) running
//! with no way to wait for or end them. Here every connection task lives in
//! a [`JoinSet`] owned by the server task:
//!
//! - [`HttpServer::stop`] stops accepting, asks every connection to finish
//!   gracefully (in-flight requests complete, idle keep-alive connections
//!   close, and bodies watching [`HttpServer::shutdown_token`] end), then
//!   after the grace period aborts what is left and waits until every
//!   connection task is gone.
//! - Dropping an [`HttpServer`] aborts the server task, and dropping its
//!   `JoinSet` aborts every connection (they stop at their next await).
//!
//! Limits: an optional cap on open connections (past it, the loop stops
//! accepting until one closes; the kernel backlog holds the rest) and a
//! header read timeout, which in hyper also bounds how long an idle
//! keep-alive connection waits for its next request (both are tested in
//! `tests/gallery_http.rs`).

use crate::socket::PeerCred;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;
use tower::Service;

/// A listener to serve. Unix connections carry their peer credentials to
/// handlers as `ConnectInfo<PeerCred>`.
pub enum Listener {
    Tcp(tokio::net::TcpListener),
    Unix(tokio::net::UnixListener),
}

type Io = Either<tokio::net::TcpStream, tokio::net::UnixStream>;

impl Listener {
    async fn accept(&self) -> std::io::Result<(Io, Option<PeerCred>)> {
        match self {
            Listener::Tcp(l) => {
                let (s, _) = l.accept().await?;
                Ok((Either::Left(s), None))
            }
            Listener::Unix(l) => {
                let (s, _) = l.accept().await?;
                let cred = PeerCred::of(&s);
                Ok((Either::Right(s), Some(cred)))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Most connections open at once; `None` for no cap.
    pub max_connections: Option<usize>,
    /// Time allowed for a request head, and for an idle keep-alive
    /// connection to start its next request.
    pub header_read_timeout: Duration,
}

/// What [`HttpServer::stop`] had to do.
#[derive(Debug, Default, Clone, Copy)]
pub struct StopReport {
    /// Connections still open after the grace period, aborted.
    pub aborted: usize,
}

/// A running server. See the module docs.
pub struct HttpServer {
    graceful: CancellationToken,
    force: CancellationToken,
    task: Option<JoinHandle<StopReport>>,
    /// The task's result, once [`Self::wait_stopped`] has seen it finish.
    done: Option<StopReport>,
    name: &'static str,
}

impl HttpServer {
    /// Serve `router` on `listener` in a task of its own. `name` labels logs.
    /// `shutdown` becomes [`Self::shutdown_token`]: pass the token that
    /// long-lived bodies in `router` already watch.
    pub fn spawn(
        listener: Listener,
        router: Router,
        limits: Limits,
        shutdown: CancellationToken,
        name: &'static str,
    ) -> Self {
        let graceful = shutdown;
        let force = CancellationToken::new();
        let task = tokio::spawn(run(
            listener,
            router,
            limits,
            graceful.clone(),
            force.clone(),
            name,
        ));
        Self {
            graceful,
            force,
            task: Some(task),
            done: None,
            name,
        }
    }

    /// Cancelled when shutdown starts. Long-lived response bodies (SSE)
    /// must end when it fires, or graceful shutdown waits on them.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.graceful.clone()
    }

    /// Stop accepting and ask connections to finish; doesn't wait.
    pub fn begin_stop(&self) {
        self.graceful.cancel();
    }

    /// Wait up to `within` for every connection to finish after
    /// [`Self::begin_stop`]. True if they all did.
    pub async fn wait_stopped(&mut self, within: Duration) -> bool {
        let Some(task) = self.task.as_mut() else {
            return true;
        };
        match tokio::time::timeout(within, task).await {
            Ok(result) => {
                self.task = None;
                self.done = Some(self.report(result));
                true
            }
            Err(_) => false,
        }
    }

    fn report(&self, result: Result<StopReport, tokio::task::JoinError>) -> StopReport {
        result.unwrap_or_else(|e| {
            tracing::error!("{}: server task failed: {e}", self.name);
            StopReport::default()
        })
    }

    /// Abort whatever is still open and wait until every connection task
    /// is gone.
    pub async fn force_stop(mut self) -> StopReport {
        self.graceful.cancel();
        self.force.cancel();
        self.finish().await
    }

    /// Stop gracefully, waiting up to `grace`, then force. Returns once the
    /// listener and every connection are closed.
    pub async fn stop(mut self, grace: Duration) -> StopReport {
        self.begin_stop();
        if !self.wait_stopped(grace).await {
            tracing::warn!(
                "{}: connections still open after {grace:?}; closing them",
                self.name
            );
        }
        self.force_stop().await
    }

    async fn finish(&mut self) -> StopReport {
        match self.task.take() {
            Some(task) => {
                let result = task.await;
                self.report(result)
            }
            None => self.done.take().unwrap_or_default(),
        }
    }

    /// Resolves only if the server task ends without being stopped (a
    /// panic): the accept loop otherwise runs until stopped.
    pub async fn died(&mut self) -> String {
        match self.task.as_mut() {
            Some(task) => match task.await {
                Ok(_) => {
                    self.task = None;
                    format!("{} stopped serving unexpectedly", self.name)
                }
                Err(e) => {
                    self.task = None;
                    format!("{} server task failed: {e}", self.name)
                }
            },
            None => std::future::pending().await,
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.graceful.cancel();
        self.force.cancel();
        if let Some(task) = self.task.take() {
            // Dropping the task's JoinSet aborts every connection.
            task.abort();
        }
    }
}

async fn run(
    listener: Listener,
    router: Router,
    limits: Limits,
    graceful: CancellationToken,
    force: CancellationToken,
    name: &'static str,
) -> StopReport {
    let mut conns = JoinSet::new();
    let slots = limits.max_connections.map(|n| Arc::new(Semaphore::new(n)));
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);

    loop {
        // Wait for a free slot before accepting: past the cap, new
        // connections wait in the kernel's backlog.
        let permit = match &slots {
            Some(slots) => tokio::select! {
                biased;
                _ = graceful.cancelled() => break,
                Some(_) = conns.join_next(), if !conns.is_empty() => continue,
                p = slots.clone().acquire_owned() => Some(p.expect("never closed")),
            },
            None => None,
        };
        let accepted = tokio::select! {
            biased;
            _ = graceful.cancelled() => break,
            Some(_) = conns.join_next(), if !conns.is_empty() => continue,
            a = listener.accept() => a,
        };
        let (io, peer) = match accepted {
            Ok(a) => a,
            Err(e) => {
                // EMFILE and friends: back off rather than spin.
                tracing::warn!("{name}: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let router = router.clone();
        let service = hyper::service::service_fn(move |req: hyper::Request<Incoming>| {
            let mut req = req.map(Body::new);
            if let Some(peer) = &peer {
                req.extensions_mut().insert(ConnectInfo(peer.clone()));
            }
            router.clone().call(req)
        });
        let conn = http.serve_connection(TokioIo::new(io), service);
        let graceful = graceful.clone();
        conns.spawn(async move {
            let _permit = permit;
            tokio::pin!(conn);
            let result = tokio::select! {
                r = conn.as_mut() => r,
                _ = graceful.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            if let Err(e) = result {
                tracing::debug!("{name}: connection ended: {e}");
            }
        });
    }
    drop(listener);

    // Graceful: wait for connections to finish, until forced.
    let mut report = StopReport::default();
    loop {
        tokio::select! {
            biased;
            _ = force.cancelled() => {
                report.aborted = conns.len();
                conns.shutdown().await;
                break;
            }
            next = conns.join_next() => if next.is_none() { break },
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Signals when dropped: the handler's future was torn down.
    struct DropFlag(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    /// A request whose handler never finishes doesn't hold `stop` past its
    /// grace period: the connection is aborted (and counted), the handler
    /// future is dropped, and the client sees the connection close.
    #[tokio::test]
    async fn stop_aborts_a_request_that_never_finishes() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let hooks = Arc::new(std::sync::Mutex::new(Some((started_tx, dropped_tx))));
        let router = Router::new().route(
            "/",
            get(move || {
                let hooks = hooks.clone();
                async move {
                    let (started, dropped) = hooks.lock().unwrap().take().expect("one request");
                    let _flag = DropFlag(Some(dropped));
                    let _ = started.send(());
                    std::future::pending::<()>().await;
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = HttpServer::spawn(
            Listener::Tcp(listener),
            router,
            Limits {
                max_connections: None,
                header_read_timeout: Duration::from_secs(10),
            },
            CancellationToken::new(),
            "test",
        );
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("the handler started")
            .unwrap();

        let report = tokio::time::timeout(
            Duration::from_secs(5),
            server.stop(Duration::from_millis(200)),
        )
        .await
        .expect("stop() returned despite the unfinished request");
        assert_eq!(report.aborted, 1, "{report:?}");
        tokio::time::timeout(Duration::from_secs(1), dropped_rx)
            .await
            .expect("the handler future was dropped by the time stop() returned")
            .unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(1), client.read(&mut buf))
            .await
            .expect("the client saw the connection end")
            .unwrap_or(0);
        assert_eq!(n, 0, "no response for an aborted request");
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "the listener is closed"
        );
    }
}
