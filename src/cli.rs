//! Command-line interface: verbs and their runners.
//!
//! Every way of running scry is an explicit verb. A bare `scry-mcp` prints
//! help and exits non-zero rather than silently starting an MCP server on
//! stdio.

use crate::board::AppState;
use crate::exec::{Executor, WorkerConfig, WorkerExecutor};
use crate::gallery;
use crate::server::{ScryServer, ServerOptions};
use clap::{Args, Parser, Subcommand};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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
    /// Internal: one notebook's Python worker, spawned by the server. Speaks
    /// a framed protocol on stdin/stdout; not for direct use.
    #[command(hide = true)]
    Worker,
}

#[derive(Debug, Args)]
pub struct StdioArgs {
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
    /// Creating one more fails with an error (nothing is evicted).
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u32).range(1..=4096))]
    pub max_workers: u32,
}

impl ExecArgs {
    /// The executor for these args, running workers from `worker_bin`.
    pub fn executor(&self, worker_bin: PathBuf) -> WorkerExecutor {
        let mut config = WorkerConfig::new(worker_bin);
        config.sandbox = !self.no_sandbox;
        config.max_workers = self.max_workers as usize;
        WorkerExecutor::new(config)
    }

    pub fn server_options(&self) -> ServerOptions {
        ServerOptions {
            exec_timeout: Duration::from_secs(self.exec_timeout),
        }
    }
}

/// Where board output goes besides the MCP response: the web gallery and/or
/// files on disk. Shared by every verb that serves MCP.
#[derive(Debug, Args)]
pub struct OutputArgs {
    /// Gallery web server bind address (only used with --port)
    #[arg(long, default_value = "127.0.0.1")]
    pub address: String,
    /// Gallery web server port. Omit to run headless (no HTTP listener).
    #[arg(long)]
    pub port: Option<u16>,
    /// Directory to write PNG/SVG output files. Created if it doesn't exist.
    #[arg(long)]
    pub output_dir: Option<PathBuf>,
}

/// How long an orderly shutdown may take when the client ends the session:
/// running cells get SIGINT, then SIGKILL after the grace period (cut to
/// half this); then every worker is reaped.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// The same after SIGTERM/SIGINT. Short, because an MCP stdio client sends
/// SIGTERM only after waiting for us to exit, and SIGKILL soon after (rmcp:
/// 3 s each).
pub const SIGNAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Run the `stdio` verb: MCP on stdin/stdout, optional gallery, until the
/// client closes the session.
pub async fn run_stdio(args: StdioArgs) -> anyhow::Result<()> {
    let OutputArgs {
        address,
        port,
        output_dir,
    } = args.output;

    if let Some(ref dir) = output_dir {
        std::fs::create_dir_all(dir).map_err(|e| {
            anyhow::anyhow!("Failed to create output directory {}: {}", dir.display(), e)
        })?;
        tracing::info!("File output enabled: {}", dir.display());
    }

    let gallery_addr = port.map(|p| (address, p));

    match &gallery_addr {
        Some((addr, port)) => tracing::info!("Scry MCP starting — gallery on {addr}:{port}"),
        None => tracing::info!("Scry MCP starting — headless (no gallery)"),
    }

    let state = AppState::new(gallery_addr.clone(), output_dir);

    let worker_bin = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot locate the scry-mcp binary to run workers: {e}"))?;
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

    // Spawn web gallery only if --port was provided
    let gallery_handle = if let Some((ref addr, port)) = gallery_addr {
        let gallery_router = gallery::router(state.clone());
        let bind_addr = format!("{addr}:{port}");
        let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
        tracing::info!("Gallery listening on {bind_addr}");

        Some(tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, gallery_router).await {
                tracing::error!("Gallery server error: {e}");
            }
        }))
    } else {
        None
    };

    // Installed before serving, so a signal is never the default (fatal) one.
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    let server = ScryServer::new(state, executor.clone(), args.exec.server_options());
    // On stdin EOF rmcp lets in-flight calls finish (up to 5 s) before
    // `waiting()` returns, while an MCP client SIGTERMs us after 3 s: a
    // signal ends the session too, and stops the workers faster.
    let (served, within) = match server.serve(stdio()).await {
        Ok(service) => tokio::select! {
            r = service.waiting() => {
                tracing::info!("MCP session ended, shutting down");
                (r.map(drop).map_err(anyhow::Error::from), SHUTDOWN_TIMEOUT)
            }
            _ = sigterm.recv() => {
                tracing::info!("SIGTERM, shutting down");
                (Ok(()), SIGNAL_SHUTDOWN_TIMEOUT)
            }
            _ = sigint.recv() => {
                tracing::info!("SIGINT, shutting down");
                (Ok(()), SIGNAL_SHUTDOWN_TIMEOUT)
            }
        },
        Err(e) => {
            tracing::error!("MCP serve error: {e:?}");
            (Err(e.into()), SHUTDOWN_TIMEOUT)
        }
    };

    // Stop the workers while the runtime still runs, so they are reaped
    // rather than left to PR_SET_PDEATHSIG and the kernel.
    let report = executor.shutdown(within).await;
    if !report.abandoned.is_empty() {
        tracing::error!(
            "workers SIGKILLed but not confirmed reaped (stuck in the kernel?): {}",
            report.abandoned.join(", ")
        );
    }
    if !report.unfinished.is_empty() {
        tracing::error!(
            "workers still busy after {within:?}: {}",
            report.unfinished.join(", ")
        );
    }

    if let Some(handle) = gallery_handle {
        handle.abort();
    }

    served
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
            "--port",
            "3333",
            "--output-dir",
            "/tmp/x",
        ])
        .expect("stdio with args parses");
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        assert_eq!(args.output.port, Some(3333));
        assert_eq!(args.output.address, "127.0.0.1");
        assert_eq!(args.output.output_dir, Some(PathBuf::from("/tmp/x")));
    }

    #[test]
    fn exec_defaults_are_sandboxed_30s_16_workers() {
        let cli = Cli::try_parse_from(["scry-mcp", "stdio"]).unwrap();
        let Command::Stdio(args) = cli.command else {
            panic!("expected stdio");
        };
        assert!(!args.exec.no_sandbox, "sandbox defaults on");
        assert_eq!(args.exec.exec_timeout, 30);
        assert_eq!(args.exec.max_workers, 16);
        let executor = args.exec.executor(PathBuf::from("/bin/false"));
        assert!(executor.config().sandbox);
        assert_eq!(
            args.exec.server_options().exec_timeout,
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
        let executor = args.exec.executor(PathBuf::from("/bin/false"));
        assert!(!executor.config().sandbox);
        assert_eq!(executor.config().max_workers, 2);
        assert_eq!(
            args.exec.server_options().exec_timeout,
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
        assert!(
            !help.contains("worker"),
            "worker verb must not be advertised: {help}"
        );
    }

    #[test]
    fn output_args_are_not_global() {
        // `--port` belongs to a verb; it must not be accepted before one.
        // A verb is present here, so the only way this fails is that `--port`
        // is unknown at the top level. (Without the verb, clap would error for
        // the missing subcommand whether or not `--port` were global.)
        let err = Cli::try_parse_from(["scry-mcp", "--port", "3333", "stdio"])
            .expect_err("--port before the verb must not parse");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}
