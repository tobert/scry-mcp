use clap::Parser;
use scry_mcp::cli::{Cli, Command, run_stdio};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Parse first: a bare `scry-mcp` prints help and exits before any setup.
    let cli = Cli::parse();

    // Tracing MUST go to stderr — stdout is the MCP JSON-RPC transport.
    // RUST_LOG, when set, is taken as-is (and an invalid value is an error, not
    // a silent fallback). Unset, scry logs at info.
    let filter = match std::env::var_os(EnvFilter::DEFAULT_ENV) {
        Some(_) => EnvFilter::try_from_default_env()?,
        None => EnvFilter::new("scry_mcp=info"),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    match cli.command {
        Command::Stdio(args) => run_stdio(args).await,
    }
}
