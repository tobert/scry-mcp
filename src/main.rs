use clap::Parser;
use scry_mcp::cli::{Cli, Command, run_serve, run_stdio};
use scry_mcp::sd_notify::{self, Notifier};
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    // Parse first: a bare `scry-mcp` prints help and exits before any setup.
    let cli = Cli::parse();

    match cli.command {
        // A worker owns its main thread (Python's signal handling needs it)
        // and its file descriptors; it sets up its own diagnostics and never
        // starts a tokio runtime.
        Command::Worker => scry_mcp::worker::main(),
        Command::Stdio(args) => {
            // Only `serve` notifies; stdio just keeps it from its workers.
            // SAFETY: no thread has been started yet.
            drop(unsafe { sd_notify::take_from_env() });
            serve_mcp(run_stdio(args))
        }
        Command::Serve(args) => {
            // Taken out of the environment before any thread or worker
            // exists, so no Python worker inherits it.
            // SAFETY: no thread has been started yet.
            let notifier = unsafe { sd_notify::take_from_env() }
                .map(|value| Notifier::new(&value))
                .transpose()?;
            serve_mcp(run_serve(args, notifier))
        }
    }
}

/// Set up logging and a runtime, then run an MCP-serving verb.
fn serve_mcp(verb: impl std::future::Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
    // Tracing MUST go to stderr — stdout is the MCP JSON-RPC transport for
    // `stdio`. RUST_LOG, when set, is taken as-is (an invalid value is an
    // error, not a silent fallback). Unset, scry logs at info.
    let filter = match std::env::var_os(EnvFilter::DEFAULT_ENV) {
        Some(_) => EnvFilter::try_from_default_env()?,
        None => EnvFilter::new("scry_mcp=info"),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(verb);
    // The verb has already stopped everything it started. What can remain
    // is a blocking read of stdin (when it isn't a pipe, rmcp falls back to
    // tokio's blocking stdin, whose reads can't be cancelled): don't let it
    // keep the process alive after a signal.
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    result
}
