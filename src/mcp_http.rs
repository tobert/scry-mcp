//! MCP over Streamable HTTP, for `scry-mcp serve` on a Unix socket.
//!
//! rmcp's [`StreamableHttpService`] is mounted at `/mcp`, stateless
//! (`legacy_session_mode = false`) with plain JSON responses. Every request
//! gets a clone of one [`ScryServer`], so every client of the socket shares
//! one namespace: the same boards, executor and Python state. A scry process
//! has one namespace; to partition, run more processes on more sockets.
//!
//! Browsers must never talk to this endpoint. [`request_guard`] enforces
//! scry's policy itself, before rmcp sees the request (rmcp's own Host and
//! Origin checks stay on as a second layer): any `Origin` header, whatever
//! its value (`null` and empty included) or count, is refused with 403;
//! there must be exactly one `Host`, naming `localhost`, `127.0.0.1` or
//! `[::1]` (any port); and an absolute-form request target must name the
//! same authority as `Host`. Connections from another uid are refused before
//! any of that ([`crate::socket::peer_cred_layer`]).

use crate::server::ScryServer;
use crate::socket;
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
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

/// `/mcp` behind the peer-uid check, then [`request_guard`]. The server
/// must supply `ConnectInfo<PeerCred>` ([`crate::http_serve`] does).
pub fn router(server: ScryServer, ct: CancellationToken) -> Router {
    Router::new()
        .route_service(MCP_PATH, mcp_service(server, ct))
        .layer(middleware::from_fn(request_guard))
        // Added last, so it runs first.
        .layer(middleware::from_fn(socket::peer_cred_layer))
}

/// Middleware: 403 for anything [`check_request`] refuses, before the
/// request can reach rmcp (and so any tool).
pub async fn request_guard(request: Request, next: Next) -> Response {
    match check_request(request.headers(), request.uri()) {
        Ok(()) => next.run(request).await,
        Err(why) => {
            tracing::warn!("refused an MCP request: {why}");
            (StatusCode::FORBIDDEN, format!("Forbidden: {why}\n")).into_response()
        }
    }
}

/// scry's request policy for `/mcp`. See the module docs.
pub fn check_request(headers: &HeaderMap, uri: &Uri) -> Result<(), String> {
    if headers.contains_key(header::ORIGIN) {
        return Err(
            "requests carrying an Origin header are refused: browsers may not use \
                    this endpoint"
                .into(),
        );
    }
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = match (hosts.next(), hosts.next()) {
        (Some(h), None) => h,
        (None, _) => return Err("the Host header is missing".into()),
        (Some(_), Some(_)) => return Err("more than one Host header".into()),
    };
    let host = host
        .to_str()
        .map_err(|_| "the Host header is not visible ASCII".to_string())?;
    if !is_loopback_authority(host) {
        return Err(format!(
            "Host {host:?} is not localhost, 127.0.0.1 or [::1] (with an optional port)"
        ));
    }
    if let Some(authority) = uri.authority()
        && !authority.as_str().eq_ignore_ascii_case(host)
    {
        return Err(format!(
            "the request target names {:?} but Host is {host:?}",
            authority.as_str()
        ));
    }
    Ok(())
}

/// `localhost`, `127.0.0.1` or `[::1]`, then optionally `:` and a port.
/// `localhost` in any case; nothing else (no trailing dot, no other
/// spelling of an address).
pub fn is_loopback_authority(authority: &str) -> bool {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        match rest.split_once(']') {
            Some((host, port)) => (host, port),
            None => return false,
        }
    } else {
        match authority.find(':') {
            Some(i) => (&authority[..i], &authority[i..]),
            None => (authority, ""),
        }
    };
    let port_ok = match port.strip_prefix(':') {
        None => port.is_empty(),
        Some(digits) => {
            !digits.is_empty() && digits.len() <= 5 && digits.bytes().all(|b| b.is_ascii_digit())
        }
    };
    let bracketed = authority.starts_with('[');
    let host_ok = if bracketed {
        host == "::1"
    } else {
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
    };
    port_ok && host_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_authorities() {
        for ok in [
            "localhost",
            "LOCALHOST",
            "localhost:8080",
            "127.0.0.1",
            "127.0.0.1:80",
            "[::1]",
            "[::1]:9",
        ] {
            assert!(is_loopback_authority(ok), "{ok} should be allowed");
        }
        for bad in [
            "",
            "localhost.",
            "localhost:",
            "localhost:abc",
            "localhost:123456",
            "localhost:80:80",
            "localhost.evil.example",
            "evil.example",
            "127.0.0.2",
            "127.1",
            "::1",
            "[::1",
            "[::1]x",
            "[::2]",
            "[0:0:0:0:0:0:0:1]",
            "[::1%lo]",
            " localhost",
        ] {
            assert!(!is_loopback_authority(bad), "{bad:?} should be refused");
        }
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn request_policy() {
        let path: Uri = "/mcp".parse().unwrap();
        assert!(check_request(&headers(&[("host", "localhost")]), &path).is_ok());
        for (h, why) in [
            (vec![("host", "localhost"), ("origin", "null")], "Origin"),
            (vec![("host", "localhost"), ("origin", "")], "Origin"),
            (vec![], "missing"),
            (
                vec![("host", "localhost"), ("host", "localhost")],
                "more than one",
            ),
            (vec![("host", "evil.example")], "not localhost"),
        ] {
            let err = check_request(&headers(&h), &path).unwrap_err();
            assert!(err.contains(why), "{h:?}: {err}");
        }
        let abs: Uri = "http://localhost:1/mcp".parse().unwrap();
        assert!(check_request(&headers(&[("host", "localhost:1")]), &abs).is_ok());
        let err = check_request(&headers(&[("host", "localhost:2")]), &abs).unwrap_err();
        assert!(err.contains("request target names"), "{err}");
    }
}
