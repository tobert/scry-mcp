//! Command-line interface: verbs and their runners.
//!
//! Every way of running scry is an explicit verb. A bare `scry-mcp` prints
//! help and exits non-zero rather than silently starting an MCP server on
//! stdio.

use crate::archive::{self, Archive};
use crate::board::{AppState, BoardsView};
use crate::exec::{Executor, WorkerConfig, WorkerExecutor};
use crate::gallery::{
    BoundGallery, GalleryOptions, GallerySpec, GalleryUrl, RunningGallery, parse_host_name,
};
use crate::http_serve::{self, HttpServer};
use crate::loadout::{LoadoutSet, Status};
use crate::mcp_http;
use crate::sd_notify::Notifier;
use crate::server::{Instance, ScryServer, ServerOptions};
use crate::socket;
use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use rmcp::ServiceExt;
use rmcp::transport::stdio_pipes;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "scry-mcp",
    version,
    about = "Computational scrying glass — MCP visual scratchpad",
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Serve MCP over stdin/stdout (for clients that spawn scry as a child process).
    Stdio(StdioArgs),
    /// Serve MCP (Streamable HTTP, path /mcp) on a Unix domain socket. Every
    /// client of the socket shares one namespace. There is no TCP option.
    Serve(ServeArgs),
    /// Internal: one notebook's Python worker, spawned by the server. Speaks
    /// a framed protocol on stdin/stdout; not for direct use.
    #[command(hide = true)]
    Worker,
}

#[derive(Debug, Args)]
pub struct StdioArgs {
    #[command(flatten)]
    pub runtime: RuntimeArgs,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Unix socket to serve MCP on [default: $XDG_RUNTIME_DIR/scry/mcp.sock].
    /// Its directory must be yours and not group/world-writable (it is
    /// created 0700 if missing); the socket is 0600 and only your uid may
    /// connect.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    #[command(flatten)]
    pub runtime: RuntimeArgs,
}

/// Flags every MCP-serving verb shares.
#[derive(Debug, Args)]
pub struct RuntimeArgs {
    #[command(flatten)]
    pub output: OutputArgs,
    #[command(flatten)]
    pub exec: ExecArgs,
}

/// How Python runs. Shared by every verb that serves MCP.
#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Turn off the advisory sandbox: unrestricted imports and the normal
    /// builtins (open, exec, eval, ...). Python runs with the server's full
    /// user privileges either way; the sandbox only prevents accidents.
    #[arg(long)]
    pub no_sandbox: bool,
    /// Seconds a cell may run before it is interrupted (SIGINT, raising
    /// KeyboardInterrupt). A cell that ignores the interrupt for 3 more
    /// seconds has its worker killed and its notebook state is lost.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=86_400))]
    pub exec_timeout: u64,
    /// Most notebooks at once; each has its own Python worker process.
    /// Creating one more fails with an error (nothing is evicted; close one
    /// with the notebook_close tool).
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u32).range(1..=4096))]
    pub max_workers: u32,
    /// A directory of loadouts (each subdirectory has SKILL.md and
    /// loadout.toml). Repeatable; later ones replace earlier loadouts of the
    /// same name, and all of them replace built-ins and those in
    /// $XDG_CONFIG_HOME/scry/loadouts. A malformed loadout stops startup.
    #[arg(long = "loadouts", value_name = "DIR")]
    pub loadout_dirs: Vec<PathBuf>,
    /// The loadout for a new notebook when a call names none (and for
    /// every board `whiteboard_write` creates). It must be available.
    #[arg(long, value_name = "NAME", default_value = crate::loadout::DEFAULT_LOADOUT)]
    pub default_loadout: String,
}

impl ExecArgs {
    /// The executor for these args, running workers from `worker_bin`.
    pub fn executor(&self, worker_bin: PathBuf) -> WorkerExecutor {
        let mut config = WorkerConfig::new(worker_bin);
        config.sandbox = !self.no_sandbox;
        config.max_workers = self.max_workers as usize;
        WorkerExecutor::new(config)
    }

    /// Options for these args, with the built-in loadouts (unchecked):
    /// [`Self::loadouts`] gives the real set.
    pub fn server_options(&self, instance: Instance) -> ServerOptions {
        ServerOptions {
            exec_timeout: Duration::from_secs(self.exec_timeout),
            instance,
            default_loadout: self.default_loadout.clone(),
            ..ServerOptions::default()
        }
    }

    /// Every loadout: built-ins, `$XDG_CONFIG_HOME/scry/loadouts`, then
    /// `--loadouts`, checked strictly; the default must be among them.
    pub fn loadouts(&self) -> anyhow::Result<LoadoutSet> {
        let set = LoadoutSet::discover(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
            &self.loadout_dirs,
        )?;
        if set.get(&self.default_loadout).is_none() {
            anyhow::bail!(
                "--default-loadout {}: no such loadout (loadouts: {})",
                self.default_loadout,
                set.names().join(", ")
            );
        }
        Ok(set)
    }
}

/// Start a worker on every loadout (in parallel) to find out which can be
/// used, and log it. An unavailable default loadout is an error.
pub async fn probe_loadouts(
    mut loadouts: LoadoutSet,
    executor: Arc<dyn Executor>,
    default: &str,
) -> anyhow::Result<LoadoutSet> {
    let started = std::time::Instant::now();
    loadouts.probe(executor.clone()).await;
    tracing::info!(
        "checked {} loadout(s) in {:.2}s",
        loadouts.names().len(),
        started.elapsed().as_secs_f64()
    );
    if let Some(Status::Unavailable(why)) = loadouts.status(default, executor.sandboxed()) {
        anyhow::bail!("the default loadout {default} is unavailable: {why}");
    }
    Ok(loadouts)
}

/// Where board output goes besides the MCP response: the web gallery and
/// the archive. Shared by every verb that serves MCP.
#[derive(Debug, Args)]
pub struct OutputArgs {
    /// Serve the read-only web gallery on its own listener: tcp:HOST:PORT
    /// (e.g. tcp:127.0.0.1:3333, tcp:[::1]:3333) or unix:PATH. Omit to run
    /// without a gallery.
    #[arg(long, value_name = "SPEC")]
    pub gallery: Option<GallerySpec>,
    /// Also answer to this Host name (repeatable): a DNS hostname, no port
    /// or wildcard, e.g. the machine's MagicDNS name when `tailscale serve`
    /// proxies the gallery from a TCP listener. The gallery otherwise
    /// refuses names other than loopback and its bind host (a DNS
    /// rebinding defence).
    #[arg(long, value_name = "NAME", requires = "gallery", value_parser = parse_host_name)]
    pub gallery_host: Vec<String>,
    /// The gallery's public base URL, for the links scry hands out, e.g.
    /// https://box.tailnet.ts.net:8443/ behind tailscale serve. http or
    /// https, path / (the gallery needs a port of its own; it can't live
    /// under a sub-path). Its host is answered to as if given with
    /// --gallery-host.
    #[arg(long, value_name = "URL", requires = "gallery")]
    pub gallery_url: Option<GalleryUrl>,
    /// Archive every cell and board version in this directory, and load it
    /// at startup. Created 0700 if missing; it must be empty or an archive,
    /// and one process at a time may use it. Nothing in it is ever deleted.
    /// [default for serve: $XDG_STATE_HOME/scry/<socket-stem>-<hash8>; for
    /// stdio: no archive]
    #[arg(long, value_name = "PATH")]
    pub state_dir: Option<PathBuf>,
    /// Removed in favour of --state-dir; kept (hidden) to say so.
    #[arg(long, hide = true, value_name = "DIR", value_parser = output_dir_removed)]
    pub output_dir: Option<PathBuf>,
}

impl OutputArgs {
    /// How the gallery is reached besides its listener.
    pub fn gallery_options(&self) -> GalleryOptions {
        GalleryOptions {
            hosts: self.gallery_host.clone(),
            url: self.gallery_url.clone(),
        }
    }
}

/// `--output-dir` is gone: fail with directions rather than "unexpected
/// argument".
fn output_dir_removed(_: &str) -> Result<PathBuf, String> {
    Err(
        "--output-dir was removed. Board versions (SVG and PNG, every version) are now \
         written to the archive: pass --state-dir PATH (serve archives by default) and find \
         them under PATH/boards/."
            .into(),
    )
}

/// How long an orderly shutdown may take when the client ends the session:
/// running cells get SIGINT, then SIGKILL after the grace period (cut to
/// half this); then every worker is reaped.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// The same after SIGTERM/SIGINT. Short, because an MCP stdio client sends
/// SIGTERM only after waiting for us to exit, and SIGKILL soon after (rmcp:
/// 3 s each).
pub const SIGNAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// What both verbs run: the board store, the executor, the MCP handler and
/// the gallery. Both verbs stop it through [`Runtime::shutdown`], whether
/// they end normally, on a signal or with an error.
struct Runtime {
    server: ScryServer,
    executor: Arc<WorkerExecutor>,
    gallery: Option<RunningGallery>,
}

/// After the workers are stopped, how long tool calls still in flight get
/// to send their (now failed) results before we stop waiting for them.
const IN_FLIGHT_GRACE: Duration = Duration::from_secs(2);

impl Runtime {
    /// `state_dir`: where to archive, if anywhere (`--state-dir`, or the
    /// verb's default).
    async fn start(
        args: &RuntimeArgs,
        instance: Instance,
        state_dir: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        // Everything fallible comes before the gallery starts serving, so
        // an error here leaves nothing running.
        let worker_bin =
            std::env::current_exe().context("cannot locate the scry-mcp binary to run workers")?;
        let loadouts = args.exec.loadouts()?;
        let archived = match state_dir {
            Some(dir) => {
                let (archive, loaded) = tokio::task::spawn_blocking(move || Archive::open(&dir))
                    .await
                    .context("opening the archive crashed")??;
                let cells: u64 = loaded.notebooks.values().map(|n| n.cells).sum();
                tracing::info!(
                    "Archive: {} ({} board(s), {} notebook(s), {cells} cell(s) loaded; \
                     nothing is deleted automatically)",
                    archive.root().display(),
                    loaded.boards.len(),
                    loaded.notebooks.len(),
                );
                Some((Arc::new(archive), loaded))
            }
            None => {
                tracing::info!("No archive: boards and cells are kept in memory only");
                None
            }
        };

        // The gallery's read-only view of archived versions (permalinks).
        let reader = match (&archived, &args.output.gallery) {
            (Some((archive, _)), Some(_)) => Some(archive.reader()?),
            _ => None,
        };
        // Bind before creating the store, so board URLs carry the real
        // address (e.g. the port chosen for tcp:HOST:0).
        let bound = match &args.output.gallery {
            Some(spec) => {
                Some(BoundGallery::bind_with(spec, &args.output.gallery_options()).await?)
            }
            None => None,
        };
        let state = AppState::new(bound.as_ref().map(|g| g.location().clone()));
        let executor = Arc::new(args.exec.executor(worker_bin));
        tracing::info!(
            "Python workers: sandbox {}, cell timeout {}s, max {} notebooks",
            if executor.config().sandbox {
                "on"
            } else {
                "OFF"
            },
            args.exec.exec_timeout,
            executor.config().max_workers,
        );
        let loadouts =
            probe_loadouts(loadouts, executor.clone(), &args.exec.default_loadout).await?;
        let mut options = args.exec.server_options(instance);
        options.archive = archived.as_ref().map(|(a, _)| a.clone());
        options.loadouts = Arc::new(loadouts);
        let server = ScryServer::new(state.clone(), executor.clone(), options);
        if let Some((_, loaded)) = archived {
            server.restore(loaded).await;
        }
        // The gallery reads archived versions (permalinks) through a view
        // that can only read.
        let view = match reader {
            Some(reader) => BoardsView::new(&state).with_archive(reader),
            None => BoardsView::new(&state),
        };
        let gallery = bound.map(|g| {
            tracing::info!("Gallery (read-only) on {}", g.location().describe());
            g.serve(view)
        });
        if gallery.is_none() {
            tracing::info!("No gallery (pass --gallery to serve one)");
        }
        Ok(Self {
            server,
            executor,
            gallery,
        })
    }

    /// A handle on the one MCP server: clones share everything.
    fn server(&self) -> ScryServer {
        self.server.clone()
    }

    /// Stop the gallery (its connections closed and its socket removed)
    /// and, at the same time, every worker within `within`: running cells
    /// are interrupted, and a worker that won't stop is killed
    /// ([`Executor::shutdown`]; PR_SET_PDEATHSIG kills any stragglers when
    /// we exit). Concurrently, so Python doesn't keep running while the
    /// gallery spends its grace period on a connection that won't finish.
    /// After the workers, wait (bounded) for tool calls still in flight.
    /// Call it while the tokio runtime still runs, so workers are reaped
    /// rather than left to the kernel.
    async fn shutdown(mut self, within: Duration) {
        let gallery = async {
            if let Some(gallery) = self.gallery.take() {
                gallery.stop().await;
            }
        };
        let workers = async {
            let report = self.executor.shutdown(within).await;
            if !report.abandoned.is_empty() {
                tracing::error!(
                    "workers SIGKILLed but not confirmed reaped (stuck in the kernel?): {}",
                    report.abandoned.join(", ")
                );
            }
            if report.unfinished.is_empty() {
                tracing::info!("stopped {} Python worker(s)", report.closed.len());
            } else {
                tracing::error!(
                    "workers still busy after {within:?}: {}; they die with this process",
                    report.unfinished.join(", ")
                );
            }
            let in_flight = self.server.in_flight();
            in_flight.close();
            if tokio::time::timeout(IN_FLIGHT_GRACE, in_flight.wait())
                .await
                .is_err()
            {
                tracing::warn!(
                    "{} tool call(s) still running {IN_FLIGHT_GRACE:?} after the workers stopped",
                    in_flight.len()
                );
            }
        };
        tokio::join!(gallery, workers);
    }
}

/// SIGTERM and SIGINT, installed before anything starts so neither is ever
/// the default (fatal) action that would skip cleanup.
struct Signals {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
}

impl Signals {
    fn install() -> anyhow::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate()).context("installing SIGTERM handler")?,
            int: signal(SignalKind::interrupt()).context("installing SIGINT handler")?,
        })
    }

    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.term.recv() => "SIGTERM",
            _ = self.int.recv() => "SIGINT",
        }
    }
}

/// Run the `stdio` verb: MCP on stdin/stdout, optional gallery, until the
/// client closes the session or a signal arrives.
pub async fn run_stdio(args: StdioArgs) -> anyhow::Result<()> {
    let mut signals = Signals::install()?;
    tracing::info!("Scry MCP starting on stdio");
    let runtime = Runtime::start(
        &args.runtime,
        Instance::Stdio,
        args.runtime.output.state_dir.clone(),
    )
    .await?;
    // No `?` from here to the shutdown: every way out goes through it.
    let (served, within) = serve_stdio(&runtime, &mut signals).await;
    runtime.shutdown(within).await;
    served
}

/// Serve MCP on stdio until the session ends or a signal arrives. Returns
/// how it ended and how long shutdown may take.
async fn serve_stdio(runtime: &Runtime, signals: &mut Signals) -> (anyhow::Result<()>, Duration) {
    let service = tokio::select! {
        // stdio_pipes: when stdin/stdout are FIFOs (as MCP clients launch
        // us) reads go through the reactor and can be cancelled, so a
        // signal doesn't leave a blocking stdin read holding the runtime.
        s = runtime.server().serve(stdio_pipes()) => s,
        sig = signals.recv() => {
            tracing::info!("{sig} before the MCP session started, shutting down");
            return (Ok(()), SIGNAL_SHUTDOWN_TIMEOUT);
        }
    };
    let service = match service {
        Ok(service) => service,
        Err(e) => {
            tracing::error!("MCP serve error: {e:?}");
            return (Err(e.into()), SHUTDOWN_TIMEOUT);
        }
    };
    // On stdin EOF rmcp lets in-flight calls finish (up to 5 s) before
    // `waiting()` returns, while an MCP client SIGTERMs us after 3 s: a
    // signal ends the session too, and stops the workers faster.
    tokio::select! {
        r = service.waiting() => {
            tracing::info!("MCP session ended, shutting down");
            (r.map(drop).map_err(anyhow::Error::from), SHUTDOWN_TIMEOUT)
        }
        sig = signals.recv() => {
            tracing::info!("{sig}, shutting down");
            (Ok(()), SIGNAL_SHUTDOWN_TIMEOUT)
        }
    }
}

/// The socket `serve` uses: `--socket`, or the default under
/// `$XDG_RUNTIME_DIR`.
pub fn serve_socket_path(args: &ServeArgs) -> anyhow::Result<PathBuf> {
    match &args.socket {
        Some(p) => Ok(p.clone()),
        None => socket::default_mcp_socket(std::env::var_os("XDG_RUNTIME_DIR").as_deref()),
    }
}

/// `serve`'s default state dir for the socket at `socket` (bound, so it
/// exists): keyed by the socket's canonical path.
fn serve_state_dir(socket: &std::path::Path) -> anyhow::Result<PathBuf> {
    let canonical = std::fs::canonicalize(socket)
        .with_context(|| format!("cannot resolve the socket path {}", socket.display()))?;
    archive::default_state_dir(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        &canonical,
    )
}

/// How long in-flight MCP requests get to finish after SIGINT/SIGTERM.
const DRAIN: Duration = Duration::from_secs(5);
/// How long cancelled requests get to answer before connections are cut.
const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// Run the `serve` verb: MCP over Streamable HTTP on a private Unix socket
/// until SIGINT or SIGTERM. With a `notifier` (systemd's `NOTIFY_SOCKET`),
/// `READY=1` is sent once the socket is serving and the runtime has
/// started, and `STOPPING=1` when shutdown begins.
pub async fn run_serve(args: ServeArgs, notifier: Option<Notifier>) -> anyhow::Result<()> {
    // Before the socket exists, so a signal sent as soon as it appears is
    // handled (and the socket removed) rather than killing us.
    let mut signals = Signals::install()?;
    let path = serve_socket_path(&args)?;
    // From here an early return drops the guard, which removes the socket.
    let mcp = socket::bind_private(&path, "MCP socket").await?;
    let socket_path = mcp.guard.path().to_path_buf();
    let state_dir = match &args.runtime.output.state_dir {
        Some(dir) => dir.clone(),
        None => serve_state_dir(&socket_path)?,
    };
    let runtime = Runtime::start(
        &args.runtime,
        Instance::Shared {
            socket: socket_path.clone(),
        },
        Some(state_dir),
    )
    .await?;

    // No `?` from here to the shutdown: every way out goes through it.
    let ct = CancellationToken::new();
    let app = mcp_http::router(runtime.server(), ct.clone());
    let mut http = HttpServer::spawn(
        http_serve::Listener::Unix(mcp.listener),
        app,
        http_serve::Limits {
            // Only our uid can reach the socket.
            max_connections: None,
            header_read_timeout: Duration::from_secs(30),
        },
        CancellationToken::new(),
        "MCP",
    );
    tracing::info!(
        "Scry MCP serving http://localhost{} on unix socket {} — one namespace, shared by \
         every client of this socket",
        mcp_http::MCP_PATH,
        socket_path.display()
    );
    // The listener has been listening since before the runtime started
    // (connections wait in its backlog), its accept loop is spawned, and
    // the archive, executor and loadout probes are done.
    if let Some(n) = &notifier {
        // A newline in the path would start another assignment.
        let shown = socket_path.display().to_string().replace('\n', "\\n");
        n.notify(&format!(
            "READY=1\nSTATUS=Serving MCP at http://localhost{} on unix socket {shown}",
            mcp_http::MCP_PATH,
        ));
    }

    let outcome = tokio::select! {
        sig = signals.recv() => {
            tracing::info!("received {sig}, shutting down");
            Ok(())
        }
        msg = http.died() => {
            tracing::error!("{msg}");
            Err(anyhow::anyhow!("the MCP listener on {}: {msg}", socket_path.display()))
        }
    };
    if let Some(n) = &notifier {
        n.notify("STOPPING=1\nSTATUS=Shutting down");
    }
    // Stop accepting, and let in-flight requests finish for DRAIN. Only then
    // cancel the rmcp token, which cancels whatever is still running (its
    // cells are interrupted) so the clients get an answer. Then close what
    // is left and wait until every connection is gone.
    http.begin_stop();
    if !http.wait_stopped(DRAIN).await {
        tracing::warn!(
            "MCP requests still running after {}s; cancelling them",
            DRAIN.as_secs()
        );
        ct.cancel();
        if !http.wait_stopped(CANCEL_GRACE).await {
            tracing::warn!("closing the remaining MCP connections");
        }
    }
    ct.cancel();
    let report = http.force_stop().await;
    if report.aborted > 0 {
        tracing::warn!("closed {} MCP connection(s) mid-request", report.aborted);
    }
    runtime.shutdown(SHUTDOWN_TIMEOUT).await;
    // Removes the socket file, if it is still ours.
    drop(mcp.guard);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bare_invocation_is_an_error_not_stdio() {
        let err = Cli::try_parse_from(["scry-mcp"]).expect_err("bare scry-mcp must not parse");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn stdio_verb_parses_output_args() {
        let cli = Cli::try_parse_from([
            "scry-mcp",
            "stdio",
            "--gallery",
            "tcp:[::1]:3333",
            "--state-dir",
            "/tmp/x",
        ])
        .expect("stdio with args parses");
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        let output = args.runtime.output;
        assert_eq!(
            output.gallery,
            Some(GallerySpec::Tcp {
                host: "::1".into(),
                port: 3333
            })
        );
        assert_eq!(output.state_dir, Some(PathBuf::from("/tmp/x")));
    }

    #[test]
    fn serve_verb_shares_the_runtime_flags() {
        let cli = Cli::try_parse_from([
            "scry-mcp",
            "serve",
            "--socket",
            "/run/user/1000/s/mcp.sock",
            "--gallery",
            "unix:/run/user/1000/s/gallery.sock",
            "--no-sandbox",
            "--exec-timeout",
            "7",
            "--max-workers",
            "3",
            "--state-dir",
            "/tmp/y",
        ])
        .expect("serve with args parses");
        let Command::Serve(args) = cli.command else {
            panic!("expected serve");
        };
        assert_eq!(
            serve_socket_path(&args).unwrap(),
            PathBuf::from("/run/user/1000/s/mcp.sock")
        );
        let rt = args.runtime;
        assert_eq!(
            rt.output.gallery,
            Some(GallerySpec::Unix(PathBuf::from(
                "/run/user/1000/s/gallery.sock"
            )))
        );
        assert_eq!(rt.output.state_dir, Some(PathBuf::from("/tmp/y")));
        assert!(rt.exec.no_sandbox);
        assert_eq!(rt.exec.exec_timeout, 7);
        assert_eq!(rt.exec.max_workers, 3);
    }

    #[test]
    fn loadout_flags_repeat_and_default_to_svg() {
        let cli = Cli::try_parse_from([
            "scry-mcp",
            "serve",
            "--loadouts",
            "/a",
            "--loadouts",
            "/b",
            "--default-loadout",
            "plot",
        ])
        .unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("expected serve");
        };
        let exec = &args.runtime.exec;
        assert_eq!(
            exec.loadout_dirs,
            [PathBuf::from("/a"), PathBuf::from("/b")]
        );
        assert_eq!(exec.default_loadout, "plot");
        let opts = exec.server_options(Instance::Stdio);
        assert_eq!(opts.default_loadout, "plot");
        let cli = Cli::try_parse_from(["scry-mcp", "stdio"]).unwrap();
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        assert_eq!(args.runtime.exec.default_loadout, "svg");
        assert!(args.runtime.exec.loadout_dirs.is_empty());
    }

    #[test]
    fn gallery_spec_errors_reach_the_user() {
        let err = Cli::try_parse_from(["scry-mcp", "serve", "--gallery", "3333"])
            .expect_err("a bare port is not a gallery spec");
        assert!(err.to_string().contains("tcp:HOST:PORT"), "{err}");
    }

    #[test]
    fn gallery_host_and_url_flags_parse_and_need_a_gallery() {
        let cli = Cli::try_parse_from([
            "scry-mcp",
            "serve",
            "--gallery",
            "tcp:127.0.0.1:3333",
            "--gallery-host",
            "Box.Tailnet.ts.net",
            "--gallery-host",
            "box",
            "--gallery-url",
            "https://box.tailnet.ts.net:8443/",
        ])
        .expect("gallery flags parse");
        let Command::Serve(args) = cli.command else {
            panic!("expected serve");
        };
        let output = args.runtime.output;
        assert_eq!(output.gallery_host, ["box.tailnet.ts.net", "box"]);
        assert_eq!(
            output.gallery_url.as_ref().map(|u| u.base()),
            Some("https://box.tailnet.ts.net:8443".to_string())
        );
        let opts = output.gallery_options();
        assert_eq!(opts.hosts, ["box.tailnet.ts.net", "box"]);
        assert!(opts.url.is_some());

        for (flag, value) in [
            ("--gallery-host", "box.ts.net"),
            ("--gallery-url", "https://box.ts.net/"),
        ] {
            for verb in ["stdio", "serve"] {
                let err = Cli::try_parse_from(["scry-mcp", verb, flag, value])
                    .expect_err("needs --gallery");
                assert_eq!(
                    err.kind(),
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "{verb} {flag}: {err}"
                );
                assert!(err.to_string().contains("--gallery <SPEC>"), "{err}");
            }
        }
    }

    #[test]
    fn bad_gallery_hosts_and_urls_name_the_flag() {
        for args in [
            ["--gallery-host", "*.ts.net"],
            ["--gallery-host", "box.ts.net:8443"],
            ["--gallery-url", "https://box.ts.net/scry/"],
            ["--gallery-url", "box.ts.net"],
        ] {
            let err = Cli::try_parse_from(
                ["scry-mcp", "serve", "--gallery", "tcp:127.0.0.1:0"]
                    .into_iter()
                    .chain(args),
            )
            .expect_err("bad value");
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{err}");
            assert!(err.to_string().contains(args[0]), "{args:?}: {err}");
        }
    }

    #[test]
    fn stdio_has_no_archive_by_default() {
        let cli = Cli::try_parse_from(["scry-mcp", "stdio"]).unwrap();
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        assert_eq!(args.runtime.output.state_dir, None);
    }

    #[test]
    fn the_old_gallery_and_output_flags_are_gone() {
        for flag in ["--port", "--address"] {
            let err = Cli::try_parse_from(["scry-mcp", "stdio", flag, "3333"])
                .expect_err("old flag must not parse");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{flag}"
            );
        }
    }

    #[test]
    fn output_dir_is_removed_with_directions() {
        for verb in ["stdio", "serve"] {
            let err = Cli::try_parse_from(["scry-mcp", verb, "--output-dir", "/tmp/x"])
                .expect_err("--output-dir must not parse");
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{err}");
            let msg = err.to_string();
            assert!(msg.contains("--output-dir was removed"), "{msg}");
            assert!(msg.contains("--state-dir"), "{msg}");
        }
        let help = Cli::command()
            .find_subcommand_mut("stdio")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(!help.contains("--output-dir"), "{help}");
    }

    #[test]
    fn there_is_no_tcp_option_for_mcp() {
        let help = Cli::command()
            .find_subcommand_mut("serve")
            .expect("serve verb")
            .render_long_help()
            .to_string();
        for forbidden in ["--port", "--address", "--listen", "--bind", "--tcp"] {
            assert!(
                !help.contains(forbidden),
                "serve offers {forbidden}: {help}"
            );
        }
    }

    #[test]
    fn exec_defaults_are_sandboxed_30s_16_workers() {
        let cli = Cli::try_parse_from(["scry-mcp", "stdio"]).unwrap();
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        assert!(!args.runtime.exec.no_sandbox, "sandbox defaults on");
        assert_eq!(args.runtime.exec.exec_timeout, 30);
        assert_eq!(args.runtime.exec.max_workers, 16);
        let executor = args.runtime.exec.executor(PathBuf::from("/bin/false"));
        assert!(executor.config().sandbox);
        assert_eq!(
            args.runtime
                .exec
                .server_options(Instance::Stdio)
                .exec_timeout,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn exec_flags_parse() {
        let cli = Cli::try_parse_from([
            "scry-mcp",
            "stdio",
            "--no-sandbox",
            "--exec-timeout",
            "5",
            "--max-workers",
            "2",
        ])
        .unwrap();
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        let executor = args.runtime.exec.executor(PathBuf::from("/bin/false"));
        assert!(!executor.config().sandbox);
        assert_eq!(executor.config().max_workers, 2);
        assert_eq!(
            args.runtime
                .exec
                .server_options(Instance::Stdio)
                .exec_timeout,
            Duration::from_secs(5)
        );
    }

    #[test]
    fn exec_limits_reject_zero() {
        assert!(Cli::try_parse_from(["scry-mcp", "stdio", "--exec-timeout", "0"]).is_err());
        assert!(Cli::try_parse_from(["scry-mcp", "stdio", "--max-workers", "0"]).is_err());
    }

    #[test]
    fn worker_verb_parses_but_is_hidden() {
        let cli = Cli::try_parse_from(["scry-mcp", "worker"]).unwrap();
        assert!(matches!(cli.command, Command::Worker));
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("stdio"), "{help}");
        assert!(help.contains("serve"), "{help}");
        assert!(
            !help.contains("worker"),
            "worker verb must not be advertised: {help}"
        );
    }

    #[test]
    fn output_args_are_not_global() {
        // `--gallery` belongs to a verb; it must not be accepted before one.
        // A verb is present here, so the only way this fails is that
        // `--gallery` is unknown at the top level. (Without the verb, clap
        // would error for the missing subcommand whether or not it were
        // global.)
        let err = Cli::try_parse_from(["scry-mcp", "--gallery", "tcp:127.0.0.1:3333", "stdio"])
            .expect_err("--gallery before the verb must not parse");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}
