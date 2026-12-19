use clap::Parser;
use scry_mcp::cli::{Cli, Command, run_stdio};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Parse first: a bare `scry-mcp` prints help and exits before any setup.
    let cli = Cli::parse();

    // Tracing MUST go to stderr — stdout is the MCP JSON-RPC transport.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("scry_mcp=info".parse()?))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    match cli.command {
        Command::Stdio(args) => run_stdio(args).await,
    }
}
