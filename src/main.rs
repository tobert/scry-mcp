use clap::Parser;
use scry_mcp::cli::{Cli, Command, run_stdio};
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
            // Tracing MUST go to stderr — stdout is the MCP JSON-RPC transport.
            // RUST_LOG, when set, is taken as-is (an invalid value is an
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
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(run_stdio(args))
        }
    }
}
