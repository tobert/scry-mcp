//! Command-line interface: verbs and their runners.
//!
//! Every way of running scry is an explicit verb. A bare `scry-mcp` prints
//! help and exits non-zero rather than silently starting an MCP server on
//! stdio.

use crate::board::AppState;
use crate::gallery;
use crate::server::ScryServer;
use clap::{Args, Parser, Subcommand};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use std::path::PathBuf;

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
}

#[derive(Debug, Args)]
pub struct StdioArgs {
    #[command(flatten)]
    pub output: OutputArgs,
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

    let server = ScryServer::new(state);
    let service = server.serve(stdio()).await.inspect_err(|e| {
        tracing::error!("MCP serve error: {e:?}");
    })?;

    service.waiting().await?;
    tracing::info!("MCP session ended, shutting down");

    if let Some(handle) = gallery_handle {
        handle.abort();
    }

    Ok(())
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
        let Command::Stdio(args) = cli.command;
        assert_eq!(args.output.port, Some(3333));
        assert_eq!(args.output.address, "127.0.0.1");
        assert_eq!(args.output.output_dir, Some(PathBuf::from("/tmp/x")));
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
