//! The web gallery: a read-only view of the boards, on its own listener.
//!
//! The gallery never reaches the executor: its router's state is a
//! [`BoardsView`], which can only read boards and subscribe to changes. It
//! answers GET and HEAD only, checks `Host` against an allowlist (a DNS
//! rebinding defence), and sends a CSP with every response. Raw SVG is
//! model-generated and may contain `<script>`, so it is served with a CSP
//! that sandboxes it away from the gallery's origin.

use crate::board::{BoardsView, GalleryLocation, html_escape, url_encode};
use crate::http_serve::{self, HttpServer};
use crate::socket::{self, SocketGuard};
use anyhow::Context;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_core::Stream;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{self, Poll};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// CSP for gallery pages: scripts and styles only from the gallery itself
/// (no inline script), images from the gallery or `data:` URLs.
pub const PAGE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";

/// CSP for raw, model-generated SVG: no script, and `sandbox` gives it an
/// opaque origin so it can't act on the gallery's.
pub const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox";

/// Where the gallery listens: `tcp:HOST:PORT` (IPv6 hosts bracketed, e.g.
/// `tcp:[::1]:3333`) or `unix:PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GallerySpec {
    /// `host` is stored without brackets.
    Tcp {
        host: String,
        port: u16,
    },
    Unix(PathBuf),
}

impl FromStr for GallerySpec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const FORMS: &str = "expected tcp:HOST:PORT (e.g. tcp:127.0.0.1:3333 or tcp:[::1]:3333) \
                             or unix:PATH";
        if let Some(rest) = s.strip_prefix("unix:") {
            if rest.is_empty() {
                return Err(format!("empty socket path in gallery spec '{s}'; {FORMS}"));
            }
            return Ok(GallerySpec::Unix(PathBuf::from(rest)));
        }
        let Some(rest) = s.strip_prefix("tcp:") else {
            return Err(format!("unknown gallery spec '{s}'; {FORMS}"));
        };
        let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or_else(|| format!("unclosed '[' in gallery spec '{s}'; {FORMS}"))?;
            let port = after
                .strip_prefix(':')
                .ok_or_else(|| format!("missing :PORT after ']' in gallery spec '{s}'; {FORMS}"))?;
            if host.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(format!(
                    "'{host}' in brackets is not an IPv6 address in gallery spec '{s}'"
                ));
            }
            (host, port)
        } else {
            let (host, port) = rest
                .rsplit_once(':')
                .ok_or_else(|| format!("missing :PORT in gallery spec '{s}'; {FORMS}"))?;
            if host.contains(':') {
                return Err(format!(
                    "IPv6 hosts must be bracketed in gallery spec '{s}', e.g. tcp:[::1]:3333"
                ));
            }
            (host, port)
        };
        if host.is_empty() {
            return Err(format!("empty host in gallery spec '{s}'; {FORMS}"));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("bad port '{port}' in gallery spec '{s}'; {FORMS}"))?;
        Ok(GallerySpec::Tcp {
            host: host.to_string(),
            port,
        })
    }
}

impl fmt::Display for GallerySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GallerySpec::Tcp { host, port } if host.contains(':') => {
                write!(f, "tcp:[{host}]:{port}")
            }
            GallerySpec::Tcp { host, port } => write!(f, "tcp:{host}:{port}"),
            GallerySpec::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

/// `Host` names the gallery answers to: loopback names plus, for TCP, the
/// configured bind host. Any port is accepted (an `ssh -L` tunnel changes
/// it); any other name is refused, so a DNS-rebinding page can't read boards.
#[derive(Debug, Clone)]
pub struct HostPolicy {
    names: Vec<String>,
}

impl HostPolicy {
    pub fn new(extra: Option<&str>) -> Self {
        let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(h) = extra {
            let h = h.trim_matches(['[', ']']).to_ascii_lowercase();
            if !names.contains(&h) {
                names.push(h);
            }
        }
        Self { names }
    }

    /// Whether a `Host` header value names this gallery.
    pub fn allows(&self, host_header: &str) -> bool {
        let Some(host) = host_of_authority(host_header) else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        self.names.contains(&host)
    }
}

/// The host part of `host[:port]` / `[v6][:port]`, or None if malformed.
fn host_of_authority(authority: &str) -> Option<&str> {
    let port_ok = |p: &str| p.is_empty() || p.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        match after.strip_prefix(':') {
            Some(p) if port_ok(p) => Some(host),
            None if after.is_empty() => Some(host),
            _ => None,
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, p)) if port_ok(p) && !host.contains(':') && !host.is_empty() => Some(host),
            Some(_) => None,
            None if !authority.is_empty() => Some(authority),
            None => None,
        }
    }
}

/// How much the gallery serves at once. It shares a process with MCP, so a
/// read-only gallery must not be able to exhaust it.
#[derive(Debug, Clone)]
pub struct GalleryLimits {
    /// Connections open at once; past this the gallery stops accepting
    /// until one closes.
    pub max_connections: usize,
    /// Live-reload (SSE) streams at once; past this `/gallery/events`
    /// answers 503. Each stream holds its slot until it closes.
    pub max_sse_streams: usize,
    /// Time allowed for a request head, and for an idle keep-alive
    /// connection to send its next one.
    pub header_read_timeout: Duration,
}

impl Default for GalleryLimits {
    fn default() -> Self {
        Self {
            max_connections: 64,
            max_sse_streams: 32,
            header_read_timeout: Duration::from_secs(10),
        }
    }
}

/// How long [`RunningGallery::stop`] lets requests finish before closing
/// their connections.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What gallery handlers get: a read-only board view, the SSE slots, and
/// the token that ends SSE streams at shutdown.
#[derive(Clone)]
pub struct GalleryState {
    view: BoardsView,
    sse_slots: Arc<Semaphore>,
    shutdown: CancellationToken,
}

impl GalleryState {
    pub fn new(view: BoardsView, max_sse_streams: usize, shutdown: CancellationToken) -> Self {
        Self {
            view,
            sse_slots: Arc::new(Semaphore::new(max_sse_streams)),
            shutdown,
        }
    }
}

/// The gallery's routes and hardening, over a read-only board view. With
/// `check_peer`, connections from another uid get 403 (Unix sockets only:
/// the server must supply `ConnectInfo<PeerCred>`, as
/// [`crate::http_serve`] does).
pub fn router(state: GalleryState, hosts: HostPolicy, check_peer: bool) -> Router {
    let mut app = Router::new()
        .route("/", get(|| async { Redirect::permanent("/gallery/") }))
        .route("/gallery/", get(gallery_index))
        .route("/gallery/app.js", get(app_js))
        .route("/gallery/style.css", get(style_css))
        .route("/gallery/board/{name}", get(board_detail))
        .route("/gallery/board/{name}/png", get(board_png))
        .route("/gallery/board/{name}/svg", get(board_svg))
        .route("/gallery/events", get(sse_handler))
        .with_state(state)
        .layer(middleware::from_fn_with_state(Arc::new(hosts), host_check))
        .layer(middleware::from_fn(method_check));
    if check_peer {
        app = app.layer(middleware::from_fn(socket::peer_cred_layer));
    }
    // Outermost last: headers go on every response, including the 403/405
    // answers from the checks above.
    app.layer(middleware::from_fn(security_headers))
}

async fn method_check(request: Request, next: Next) -> Response {
    if request.method() == Method::GET || request.method() == Method::HEAD {
        return next.run(request).await;
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "GET, HEAD")],
        "Method Not Allowed: the gallery is read-only\n",
    )
        .into_response()
}

async fn host_check(
    State(hosts): State<Arc<HostPolicy>>,
    request: Request,
    next: Next,
) -> Response {
    let header_host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok());
    let uri_host = request.uri().authority().map(|a| a.as_str());
    let ok = match (header_host, uri_host) {
        (None, None) => false,
        (h, u) => h.is_none_or(|h| hosts.allows(h)) && u.is_none_or(|u| hosts.allows(u)),
    };
    if ok {
        return next.run(request).await;
    }
    tracing::warn!(
        host = ?header_host,
        "gallery rejected a request for a host it doesn't serve (possible DNS rebinding)"
    );
    (
        StatusCode::FORBIDDEN,
        "Forbidden: Host header is not allowed\n",
    )
        .into_response()
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(PAGE_CSP),
        );
    }
    response
}

/// A gallery listener, bound but not yet serving. Bind first so the actual
/// address (e.g. for port 0) is known before boards are created.
pub struct BoundGallery {
    listener: GalleryListener,
    location: GalleryLocation,
    hosts: HostPolicy,
}

enum GalleryListener {
    Tcp(tokio::net::TcpListener),
    Unix(socket::PrivateSocket),
}

impl BoundGallery {
    pub async fn bind(spec: &GallerySpec) -> anyhow::Result<Self> {
        match spec {
            GallerySpec::Tcp { host, port } => {
                let listener = tokio::net::TcpListener::bind((host.as_str(), *port))
                    .await
                    .with_context(|| format!("cannot bind the gallery on {spec}"))?;
                let local = listener
                    .local_addr()
                    .context("cannot read the gallery's bound address")?;
                if !local.ip().is_loopback() {
                    tracing::warn!(
                        "gallery bound to non-loopback address {local}: anyone who can reach \
                         it and sends Host: {host} can read every board"
                    );
                }
                let authority = if host.contains(':') {
                    format!("[{host}]:{}", local.port())
                } else {
                    format!("{host}:{}", local.port())
                };
                Ok(Self {
                    listener: GalleryListener::Tcp(listener),
                    location: GalleryLocation::Http { authority },
                    hosts: HostPolicy::new(Some(host)),
                })
            }
            GallerySpec::Unix(path) => {
                let sock = socket::bind_private(path, "gallery socket").await?;
                let location = GalleryLocation::Unix {
                    socket: sock.guard.path().to_path_buf(),
                };
                Ok(Self {
                    listener: GalleryListener::Unix(sock),
                    location,
                    hosts: HostPolicy::new(None),
                })
            }
        }
    }

    pub fn location(&self) -> &GalleryLocation {
        &self.location
    }

    /// Start serving `view` with the default [`GalleryLimits`].
    pub fn serve(self, view: BoardsView) -> RunningGallery {
        self.serve_with(view, GalleryLimits::default())
    }

    pub fn serve_with(self, view: BoardsView, limits: GalleryLimits) -> RunningGallery {
        let location = self.location.describe();
        let shutdown = CancellationToken::new();
        let state = GalleryState::new(view, limits.max_sse_streams, shutdown.clone());
        let serve_limits = http_serve::Limits {
            max_connections: Some(limits.max_connections),
            header_read_timeout: limits.header_read_timeout,
        };
        let (listener, guard, check_peer) = match self.listener {
            GalleryListener::Tcp(l) => (http_serve::Listener::Tcp(l), None, false),
            GalleryListener::Unix(sock) => (
                http_serve::Listener::Unix(sock.listener),
                Some(sock.guard),
                true,
            ),
        };
        let app = router(state, self.hosts, check_peer);
        RunningGallery {
            server: Some(HttpServer::spawn(
                listener,
                app,
                serve_limits,
                shutdown,
                "gallery",
            )),
            guard,
            location,
        }
    }
}

/// A serving gallery. [`RunningGallery::stop`] closes the listener and every
/// connection (waiting for them), then removes its socket file, if it has
/// one. Dropping it instead aborts the listener and every connection
/// without waiting for them to unwind, and removes the socket at once.
pub struct RunningGallery {
    server: Option<HttpServer>,
    guard: Option<SocketGuard>,
    location: String,
}

impl RunningGallery {
    /// Stop serving: in-flight requests get [`STOP_GRACE`] to finish, SSE
    /// streams end, idle connections close, then whatever is left is
    /// aborted. Returns once all of that is done; then the socket file (if
    /// any) is removed.
    pub async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            let report = server.stop(STOP_GRACE).await;
            if report.aborted > 0 {
                tracing::warn!(
                    "gallery on {}: closed {} connection(s) that didn't finish in {STOP_GRACE:?}",
                    self.location,
                    report.aborted
                );
            }
        }
        // Drop runs next: logs, and the guard removes the socket.
    }
}

impl Drop for RunningGallery {
    fn drop(&mut self) {
        // Aborts the listener and, with it, every connection.
        self.server.take();
        self.guard.take();
        tracing::info!("gallery on {} stopped", self.location);
    }
}

/// A gallery page. `title` and `board` are raw text (escaped here); `body`
/// is HTML.
fn page(title: &str, board: Option<&str>, body: &str) -> String {
    let title = html_escape(title);
    let data_board = board
        .map(|b| format!(r#" data-board="{}""#, html_escape(b)))
        .unwrap_or_default();
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<link rel="stylesheet" href="/gallery/style.css">
</head>
<body{data_board}>
{body}
<script src="/gallery/app.js"></script>
</body>
</html>"#
    )
}

/// What the index shows of one board, copied out of the store.
struct CardInfo {
    name: String,
    has_png: bool,
    width: u32,
    height: u32,
    updated_at: chrono::DateTime<chrono::Utc>,
}

async fn gallery_index(State(state): State<GalleryState>) -> Html<String> {
    let mut boards = state
        .view
        .read(|boards| {
            boards
                .values()
                .map(|b| CardInfo {
                    name: b.name.clone(),
                    has_png: !b.png.is_empty(),
                    width: b.width,
                    height: b.height,
                    updated_at: b.updated_at,
                })
                .collect::<Vec<_>>()
        })
        .await;
    // Everything below runs without the store's lock.
    boards.sort_by_key(|b| std::cmp::Reverse(b.updated_at));
    let mut cards = String::new();
    for board in &boards {
        let name_url = url_encode(&board.name);
        let name_html = html_escape(&board.name);
        let img_tag = if board.has_png {
            format!(r#"<img src="/gallery/board/{name_url}/png" alt="{name_html}" loading="lazy">"#)
        } else {
            "<div class=\"placeholder\">No render yet</div>".to_string()
        };
        cards.push_str(&format!(
            r#"<a class="card" href="/gallery/board/{name_url}">
                <div class="card-img">{img_tag}</div>
                <div class="card-info">
                    <h2>{name_html}</h2>
                    <span class="dim">{w}x{h} &middot; {updated}</span>
                </div>
            </a>"#,
            w = board.width,
            h = board.height,
            updated = board.updated_at.format("%H:%M:%S"),
        ));
    }

    if cards.is_empty() {
        cards = "<p class=\"empty\">No boards yet. Use the whiteboard tool to create one.</p>"
            .to_string();
    }

    Html(page(
        "Scry Gallery",
        None,
        &format!(
            r#"<header><h1>Scry Gallery</h1></header>
<main class="grid">{cards}</main>"#
        ),
    ))
}

async fn board_detail(State(state): State<GalleryState>, Path(name): Path<String>) -> Response {
    let name_html = html_escape(&name);
    let name_url = url_encode(&name);
    // Copy out (Arc clones), then encode and escape without the lock.
    let board = state
        .view
        .read(|boards| {
            boards.get(&name).map(|b| {
                (
                    b.png.clone(),
                    b.svg.clone(),
                    b.width,
                    b.height,
                    b.updated_at,
                    b.history.len(),
                )
            })
        })
        .await;
    let Some((png, svg, w, h, updated, history_len)) = board else {
        return (
            StatusCode::NOT_FOUND,
            Html(page(
                "Scry — not found",
                None,
                &format!(
                    r#"<h1>Board not found: {name_html}</h1>
<a href="/gallery/">Back to gallery</a>"#
                ),
            )),
        )
            .into_response();
    };
    let img_section = if !png.is_empty() {
        let b64 = BASE64.encode(&png);
        format!(
            r#"<div class="board-img">
                <img src="data:image/png;base64,{b64}" alt="{name_html}">
            </div>
            <div class="links">
                <a href="/gallery/board/{name_url}/png">Raw PNG</a>
                <a href="/gallery/board/{name_url}/svg">Raw SVG</a>
            </div>"#
        )
    } else {
        "<p>No render yet.</p>".to_string()
    };
    let body = format!(
        r#"<header>
    <a href="/gallery/" class="back">&larr; Gallery</a>
    <h1>{name_html}</h1>
    <span class="dim">{w}x{h} &middot; Updated {updated} &middot; {history_len} snapshots</span>
</header>
<main>
    {img_section}
    <details>
        <summary>SVG Source</summary>
        <pre><code>{svg_escaped}</code></pre>
    </details>
</main>"#,
        updated = updated.format("%Y-%m-%d %H:%M:%S UTC"),
        svg_escaped = html_escape(&svg),
    );
    Html(page(&format!("Scry — {name}"), Some(&name), &body)).into_response()
}

async fn board_png(State(state): State<GalleryState>, Path(name): Path<String>) -> Response {
    let png = state
        .view
        .read(|boards| {
            boards
                .get(&name)
                .filter(|b| !b.png.is_empty())
                .map(|b| b.png.clone())
        })
        .await;
    match png {
        Some(png) => ([(header::CONTENT_TYPE, "image/png")], png.to_vec()).into_response(),
        None => (StatusCode::NOT_FOUND, "Board not found or no render").into_response(),
    }
}

async fn board_svg(State(state): State<GalleryState>, Path(name): Path<String>) -> Response {
    let svg = state
        .view
        .read(|boards| {
            boards
                .get(&name)
                .filter(|b| !b.svg.is_empty())
                .map(|b| b.svg.clone())
        })
        .await;
    match svg {
        Some(svg) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("image/svg+xml"),
            );
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(SVG_CSP),
            );
            (headers, svg.to_string()).into_response()
        }
        None => (StatusCode::NOT_FOUND, "Board not found or no SVG").into_response(),
    }
}

/// A stream that ends when `shutdown` fires, holding an SSE slot until it is
/// dropped (with the response body).
struct SseStream<S> {
    inner: S,
    shutdown: Pin<Box<WaitForCancellationFutureOwned>>,
    _slot: OwnedSemaphorePermit,
}

impl<S: Stream + Unpin> Stream for SseStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<S::Item>> {
        if self.shutdown.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

async fn sse_handler(State(state): State<GalleryState>) -> Response {
    let Ok(slot) = state.sse_slots.clone().try_acquire_owned() else {
        tracing::warn!("gallery: too many live-reload streams; refusing another");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "10")],
            "Too many live-reload streams are open\n",
        )
            .into_response();
    };
    let events = BroadcastStream::new(state.view.subscribe()).filter_map(|result| {
        match result {
            Ok(event) => {
                let data = serde_json::json!({
                    "board": event.board_name,
                    "type": format!("{:?}", event.event_type),
                });
                Some(Ok::<_, Infallible>(Event::default().data(data.to_string())))
            }
            // This client missed events (the channel overflowed): tell it
            // to reload, so it never silently shows a stale board.
            Err(_) => Some(Ok(Event::default().data(
                serde_json::json!({ "board": null, "type": "Lagged" }).to_string(),
            ))),
        }
    });
    let stream = SseStream {
        inner: Box::pin(events),
        shutdown: Box::pin(state.shutdown.clone().cancelled_owned()),
        _slot: slot,
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn app_js() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
        .into_response()
}

async fn style_css() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS).into_response()
}

/// Live reload. A board page (`<body data-board=...>`) reloads when its board
/// changes; the index reloads on any change. `board: null` means events were
/// missed, so every page reloads.
pub const APP_JS: &str = r#"const board = document.body.dataset.board;
const es = new EventSource('/gallery/events');
es.onmessage = function (e) {
    const changed = JSON.parse(e.data).board;
    if (board === undefined || changed === null || changed === board) {
        location.reload();
    }
};
"#;

const CSS: &str = r#"
:root {
    --bg: #1a1a2e;
    --surface: #16213e;
    --border: #0f3460;
    --text: #e0e0e0;
    --dim: #888;
    --accent: #e94560;
}
* { margin: 0; padding: 0; box-sizing: border-box; }
body {
    font-family: 'SF Mono', 'Cascadia Code', 'Fira Code', monospace;
    background: var(--bg);
    color: var(--text);
    min-height: 100vh;
}
header {
    padding: 1.5rem 2rem;
    border-bottom: 1px solid var(--border);
}
header h1 { font-size: 1.4rem; margin-bottom: 0.3rem; }
.back {
    color: var(--accent);
    text-decoration: none;
    font-size: 0.9rem;
}
.back:hover { text-decoration: underline; }
.dim { color: var(--dim); font-size: 0.85rem; }
main { padding: 2rem; }
.grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(300px, 1fr));
    gap: 1.5rem;
}
.card {
    display: block;
    color: inherit;
    text-decoration: none;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 8px;
    overflow: hidden;
    cursor: pointer;
    transition: border-color 0.2s;
}
.card:hover { border-color: var(--accent); }
.card-img {
    aspect-ratio: 4/3;
    display: flex;
    align-items: center;
    justify-content: center;
    background: #111;
    overflow: hidden;
}
.card-img img {
    max-width: 100%;
    max-height: 100%;
    object-fit: contain;
}
.card-info { padding: 0.8rem 1rem; }
.card-info h2 { font-size: 1rem; margin-bottom: 0.2rem; }
.placeholder {
    color: var(--dim);
    font-size: 0.9rem;
}
.empty {
    color: var(--dim);
    text-align: center;
    padding: 4rem;
    font-size: 1.1rem;
}
.board-img {
    text-align: center;
    margin: 1rem 0;
    background: #111;
    padding: 1rem;
    border-radius: 8px;
}
.board-img img {
    max-width: 100%;
    height: auto;
}
.links {
    margin: 1rem 0;
    display: flex;
    gap: 1rem;
}
.links a {
    color: var(--accent);
    text-decoration: none;
    font-size: 0.9rem;
}
.links a:hover { text-decoration: underline; }
details {
    margin: 1.5rem 0;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 1rem;
}
summary {
    cursor: pointer;
    font-weight: bold;
    margin-bottom: 0.5rem;
}
pre {
    overflow-x: auto;
    font-size: 0.8rem;
    line-height: 1.4;
    padding: 1rem;
    background: #111;
    border-radius: 4px;
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(host: &str, port: u16) -> GallerySpec {
        GallerySpec::Tcp {
            host: host.into(),
            port,
        }
    }

    #[test]
    fn parses_tcp_specs() {
        assert_eq!("tcp:127.0.0.1:3333".parse(), Ok(tcp("127.0.0.1", 3333)));
        assert_eq!("tcp:localhost:0".parse(), Ok(tcp("localhost", 0)));
        assert_eq!("tcp:[::1]:3333".parse(), Ok(tcp("::1", 3333)));
        assert_eq!("tcp:[::1]:0".parse(), Ok(tcp("::1", 0)));
    }

    #[test]
    fn parses_unix_specs() {
        assert_eq!(
            "unix:/run/user/1000/scry/gallery.sock".parse(),
            Ok(GallerySpec::Unix(PathBuf::from(
                "/run/user/1000/scry/gallery.sock"
            )))
        );
    }

    #[test]
    fn rejects_bad_specs() {
        for (spec, why) in [
            ("127.0.0.1:3333", "unknown gallery spec"),
            ("tcp:3333", "missing :PORT"),
            ("tcp::1:3333", "must be bracketed"),
            ("tcp:[::1]", "missing :PORT"),
            ("tcp:[::1:3333", "unclosed"),
            ("tcp:[nope]:3333", "not an IPv6"),
            ("tcp::3333", "empty host"),
            ("tcp:localhost:99999", "bad port"),
            ("tcp:localhost:", "bad port"),
            ("unix:", "empty socket path"),
            ("http://localhost:3333", "unknown gallery spec"),
        ] {
            let err = spec.parse::<GallerySpec>().unwrap_err();
            assert!(err.contains(why), "{spec}: {err}");
        }
    }

    #[test]
    fn spec_display_round_trips() {
        for s in ["tcp:127.0.0.1:3333", "tcp:[::1]:0", "unix:/a/b.sock"] {
            assert_eq!(s.parse::<GallerySpec>().unwrap().to_string(), s);
        }
    }

    #[test]
    fn host_policy_accepts_loopback_names_and_the_bind_host() {
        let p = HostPolicy::new(Some("gallery.lan"));
        for ok in [
            "localhost",
            "localhost:3333",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.0.0.1:3333",
            "[::1]",
            "[::1]:3333",
            "gallery.lan:3333",
        ] {
            assert!(p.allows(ok), "{ok} should be allowed");
        }
        for bad in [
            "evil.example",
            "evil.example:3333",
            "localhost.evil.example",
            "127.0.0.2",
            "[::2]:3333",
            "",
            "localhost:abc",
            "::1",
            "[::1]x",
        ] {
            assert!(!p.allows(bad), "{bad:?} should be refused");
        }
        assert!(!HostPolicy::new(None).allows("gallery.lan"));
    }

    #[test]
    fn host_policy_brackets_an_ipv6_bind_host() {
        assert!(HostPolicy::new(Some("fd00::5")).allows("[fd00::5]:3333"));
    }

    #[test]
    fn page_csp_needs_no_inline_script() {
        let script_src = PAGE_CSP
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("script-src"))
            .expect("script-src directive");
        assert_eq!(script_src, "script-src 'self'");
        assert!(!PAGE_CSP.contains("unsafe"), "{PAGE_CSP}");
    }
}
