//! MCP over Streamable HTTP, for `scry-mcp serve` on a Unix socket.
//!
//! rmcp's [`StreamableHttpService`] is mounted at `/mcp`, stateless
//! (`legacy_session_mode = false`) with plain JSON responses. Every request
//! gets a clone of one [`ScryServer`], so every client of the socket shares
//! one namespace: the same boards, executor and Python state. A scry process
//! has one namespace; to partition, run more processes on more sockets.
//!
//! Browsers must never talk to this endpoint: any request carrying an
//! `Origin` header is refused (403), as is any `Host` other than a loopback
//! name. Connections from another uid are refused before either check
//! ([`crate::socket::peer_cred_layer`]).

use crate::server::ScryServer;
use crate::socket;
use axum::Router;
use axum::middleware;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The URL path MCP is served on. kaijutsu's default URL for a
/// `unix_socket` server is `http://localhost/mcp`.
pub const MCP_PATH: &str = "/mcp";

/// `Host` values accepted on the MCP endpoint (any port).
pub const ALLOWED_HOSTS: &[&str] = &["localhost", "127.0.0.1", "::1"];

/// The rmcp transport config for scry: stateless, JSON responses, loopback
/// `Host` only, and every `Origin` refused.
pub fn http_config(ct: CancellationToken) -> StreamableHttpServerConfig {
    StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_allowed_hosts(ALLOWED_HOSTS.iter().copied())
        // Empty allowlist + enforcement: any request with an Origin is 403.
        .with_allowed_origins(Vec::<String>::new())
        .enforce_origin_validation()
        .with_cancellation_token(ct)
}

/// The rmcp service. Its factory hands out clones of `server`, never fresh
/// state: [`ScryServer`] clones share their board store and executor.
pub fn mcp_service(
    server: ScryServer,
    ct: CancellationToken,
) -> StreamableHttpService<ScryServer, NeverSessionManager> {
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        http_config(ct),
    )
}

/// `/mcp` behind the peer-uid check. Serve it with
/// `into_make_service_with_connect_info::<socket::PeerCred>()`.
pub fn router(server: ScryServer, ct: CancellationToken) -> Router {
    Router::new()
        .route_service(MCP_PATH, mcp_service(server, ct))
        .layer(middleware::from_fn(socket::peer_cred_layer))
}
