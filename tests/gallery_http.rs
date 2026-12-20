//! The gallery: a read-only HTTP view of the boards on its own listener,
//! hardened against browsers on other origins (DNS rebinding, script in
//! model-generated SVG).

mod common;

use chrono::Utc;
use common::*;
use rmcp::ServiceExt;
use rmcp::model::ProtocolVersion;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use scry_mcp::board::{AppState, Board, BoardsView, GalleryLocation, SharedState};
use scry_mcp::gallery::{APP_JS, BoundGallery, GallerySpec, PAGE_CSP, RunningGallery, SVG_CSP};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

const SCRIPTED_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><script>alert(document.cookie)</script><rect width="4" height="4"/></svg>"#;

fn state_with_board(location: GalleryLocation) -> SharedState {
    let state = AppState::new(Some(location));
    let now = Utc::now();
    state.boards.try_write().unwrap().insert(
        "demo board".into(),
        Board {
            name: "demo board".into(),
            width: 4,
            height: 4,
            svg: SCRIPTED_SVG.into(),
            png: vec![0x89, b'P', b'N', b'G'].into(),
            alt: String::new(),
            created_at: now,
            updated_at: now,
            version: 1,
            history: Vec::new(),
        },
    );
    state
}

/// Bind `spec`, fill a store with one board, and serve it.
async fn gallery(spec: &str) -> (RunningGallery, GalleryLocation) {
    let spec: GallerySpec = spec.parse().unwrap();
    let bound = BoundGallery::bind(&spec).await.expect("bind gallery");
    let location = bound.location().clone();
    let state = state_with_board(location.clone());
    (bound.serve(BoardsView::new(&state)), location)
}

fn authority(location: &GalleryLocation) -> String {
    match location {
        GalleryLocation::Http { authority } => authority.clone(),
        other => panic!("expected an HTTP gallery, got {other:?}"),
    }
}

async fn get(addr: &str, target: &str, host: &str) -> HttpResponse {
    http_tcp(addr, "GET", target, &[("Host", host)], b"").await
}

fn assert_page_headers(r: &HttpResponse) {
    assert_eq!(
        r.header("Content-Security-Policy"),
        Some(PAGE_CSP),
        "{:?}",
        r.headers
    );
    assert_eq!(r.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(r.header("Referrer-Policy"), Some("no-referrer"));
}

#[tokio::test]
async fn pages_have_csp_and_no_inline_script() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let addr = authority(&loc);
    for target in ["/gallery/", "/gallery/board/demo%20board"] {
        let r = get(&addr, target, "localhost").await;
        assert_eq!(r.status, 200, "{target}: {}", r.text());
        assert_page_headers(&r);
        let body = r.text();
        assert!(
            body.contains(r#"<script src="/gallery/app.js"></script>"#),
            "{body}"
        );
        assert_eq!(
            body.matches("<script").count(),
            1,
            "only the external app.js script: {body}"
        );
        assert!(!body.contains("onclick"), "no inline handlers: {body}");
        assert!(!body.contains("<style>"), "no inline style: {body}");
    }
    let page = get(&addr, "/gallery/board/demo%20board", "localhost").await;
    assert!(
        page.text().contains(r#"data-board="demo board""#),
        "{}",
        page.text()
    );
    // The SVG source is shown escaped, never live.
    assert!(
        page.text().contains("&lt;script&gt;alert"),
        "{}",
        page.text()
    );
    assert!(!page.text().contains("<script>alert"), "{}", page.text());
}

/// Board names may contain HTML metacharacters; nothing renders them raw.
#[tokio::test]
async fn board_names_are_escaped_everywhere() {
    let _wd = Watchdog::new(WATCHDOG);
    let nasty = r#"x"><img src=x onerror=alert(1)>"#;
    let spec: GallerySpec = "tcp:127.0.0.1:0".parse().unwrap();
    let bound = BoundGallery::bind(&spec).await.unwrap();
    let addr = authority(bound.location());
    let state = state_with_board(bound.location().clone());
    {
        let mut boards = state.boards.try_write().unwrap();
        let mut b = boards.remove("demo board").unwrap();
        b.name = nasty.into();
        boards.insert(nasty.into(), b);
    }
    let _g = bound.serve(BoardsView::new(&state));
    let encoded = scry_mcp::board::url_encode(nasty);
    for target in ["/gallery/".to_string(), format!("/gallery/board/{encoded}")] {
        let r = get(&addr, &target, "localhost").await;
        assert_eq!(r.status, 200, "{target}");
        let body = r.text();
        assert!(!body.contains("<img src=x"), "{target}: {body}");
        assert!(
            body.contains("&lt;img src=x onerror=alert(1)&gt;"),
            "{target}: {body}"
        );
    }
}

#[tokio::test]
async fn errors_and_missing_pages_carry_the_security_headers() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let addr = authority(&loc);
    for target in ["/nowhere", "/gallery/board/nope", "/gallery/board/nope/svg"] {
        let r = get(&addr, target, "localhost").await;
        assert_eq!(r.status, 404, "{target}");
        assert_page_headers(&r);
    }
}

#[tokio::test]
async fn static_assets_are_served() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let addr = authority(&loc);
    let js = get(&addr, "/gallery/app.js", "localhost").await;
    assert_eq!(js.status, 200);
    assert!(
        js.header("Content-Type")
            .unwrap()
            .starts_with("text/javascript")
    );
    assert_eq!(js.text(), APP_JS);
    assert!(js.text().contains("EventSource('/gallery/events')"));
    let css = get(&addr, "/gallery/style.css", "localhost").await;
    assert_eq!(css.status, 200);
    assert!(css.header("Content-Type").unwrap().starts_with("text/css"));
}

#[tokio::test]
async fn raw_svg_is_sandboxed() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let r = get(
        &authority(&loc),
        "/gallery/board/demo%20board/svg",
        "localhost",
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("Content-Type"), Some("image/svg+xml"));
    assert_eq!(
        r.header("Content-Security-Policy"),
        Some("default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox")
    );
    assert_eq!(SVG_CSP, r.header("Content-Security-Policy").unwrap());
    assert_eq!(r.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(r.text(), SCRIPTED_SVG);
}

#[tokio::test]
async fn only_get_and_head_are_allowed() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let addr = authority(&loc);
    let head = http_tcp(&addr, "HEAD", "/gallery/", &[("Host", "localhost")], b"").await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
        for target in ["/gallery/", "/gallery/board/demo%20board", "/nowhere"] {
            let r = http_tcp(&addr, method, target, &[("Host", "localhost")], b"{}").await;
            assert_eq!(r.status, 405, "{method} {target}: {}", r.text());
            assert_eq!(r.header("Allow"), Some("GET, HEAD"));
            assert_page_headers(&r);
        }
    }
}

#[tokio::test]
async fn foreign_host_headers_are_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let addr = authority(&loc);
    for host in [
        "evil.example",
        "evil.example:80",
        "localhost.evil.example",
        "127.0.0.2",
    ] {
        let r = get(&addr, "/gallery/", host).await;
        assert_eq!(r.status, 403, "Host {host}: {}", r.text());
        assert_page_headers(&r);
    }
    let no_host = http_tcp(&addr, "GET", "/gallery/", &[], b"").await;
    assert_eq!(no_host.status, 403, "missing Host is refused");
    for host in [
        "localhost",
        "localhost:8080",
        "127.0.0.1",
        addr.as_str(),
        "[::1]:3333",
    ] {
        assert_eq!(
            get(&addr, "/gallery/", host).await.status,
            200,
            "Host {host}"
        );
    }
}

/// The gallery's Host handling is as strict as the MCP endpoint's: exactly
/// one Host, a valid port, and an absolute-form target naming the same
/// authority as Host. (Its allowlist differs: loopback names plus the bind
/// host, any port.)
#[tokio::test]
async fn host_and_request_target_must_agree() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:127.0.0.1:0").await;
    let addr = authority(&loc);
    let refused: &[(&str, &[(&str, &str)])] = &[
        ("/gallery/", &[("Host", "localhost"), ("Host", "localhost")]),
        ("/gallery/", &[("Host", "localhost:99999")]),
        ("/gallery/", &[("Host", "localhost:")]),
        ("http://localhost/gallery/", &[]),
        ("http://evil.example/gallery/", &[("Host", "localhost")]),
        ("http://localhost:1/gallery/", &[("Host", "127.0.0.1")]),
        ("http://localhost:1/gallery/", &[("Host", "localhost:2")]),
    ];
    for (target, headers) in refused {
        let r = http_tcp(&addr, "GET", target, headers, b"").await;
        assert_eq!(r.status, 403, "{target} {headers:?}: {}", r.text());
        assert_page_headers(&r);
    }
    for (target, host) in [
        ("http://localhost/gallery/", "localhost"),
        ("http://LOCALHOST:1/gallery/", "localhost:1"),
    ] {
        let r = http_tcp(&addr, "GET", target, &[("Host", host)], b"").await;
        assert_eq!(r.status, 200, "{target} Host {host}: {}", r.text());
    }
}

#[tokio::test]
async fn ipv6_loopback_gallery() {
    let _wd = Watchdog::new(WATCHDOG);
    let (_g, loc) = gallery("tcp:[::1]:0").await;
    let addr = authority(&loc);
    assert!(addr.starts_with("[::1]:"), "{addr}");
    let r = get(&addr, "/gallery/", &addr).await;
    assert_eq!(r.status, 200, "{}", r.text());
}

#[tokio::test]
async fn unix_gallery_is_a_private_socket() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let sock = dir.path().join("gallery.sock");
    let (g, loc) = gallery(&format!("unix:{}", sock.display())).await;
    assert_eq!(
        loc,
        GalleryLocation::Unix {
            socket: sock.clone()
        }
    );
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600);

    let r = http_unix(&sock, "GET", "/gallery/", &[("Host", "localhost")], b"").await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_page_headers(&r);
    let bad = http_unix(&sock, "GET", "/gallery/", &[("Host", "evil.example")], b"").await;
    assert_eq!(bad.status, 403);
    let post = http_unix(&sock, "POST", "/gallery/", &[("Host", "localhost")], b"").await;
    assert_eq!(post.status, 405);

    drop(g);
    assert!(!sock.exists(), "socket removed when the gallery stops");
}

#[tokio::test]
async fn unix_gallery_refuses_a_non_socket_path() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let path = dir.path().join("gallery.sock");
    std::fs::write(&path, "keep me").unwrap();
    let spec: GallerySpec = format!("unix:{}", path.display()).parse().unwrap();
    let err = BoundGallery::bind(&spec).await.err().expect("must refuse");
    assert!(err.to_string().contains("not a socket"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me");
}

/// The gallery socket follows the MCP socket's path rules: no symlinks.
#[tokio::test]
async fn unix_gallery_refuses_a_symlinked_directory() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let spec: GallerySpec = format!("unix:{}", link.join("gallery.sock").display())
        .parse()
        .unwrap();
    let err = BoundGallery::bind(&spec).await.err().expect("must refuse");
    assert!(format!("{err:#}").contains("is a symlink"), "{err:#}");
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
}

/// The gallery socket gets the same length check as the MCP socket.
#[tokio::test]
async fn unix_gallery_path_too_long_for_clients_is_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let deep = dir.path().join("d".repeat(60));
    std::fs::create_dir(&deep).unwrap();
    let sock_dir = deep.join("e".repeat(60));
    let sock = sock_dir.join("g.sock");
    assert!(sock.as_os_str().len() > 107, "{}", sock.display());
    let spec: GallerySpec = format!("unix:{}", sock.display()).parse().unwrap();
    let err = BoundGallery::bind(&spec).await.err().expect("must refuse");
    assert!(format!("{err:#}").contains("too long"), "{err:#}");
    assert!(!sock_dir.exists(), "nothing was created");
}

// --- through the binary: board references follow the gallery spec ------------------

fn gallery_line(text: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix("Gallery: "))
        .unwrap_or_else(|| panic!("no Gallery: line in {text}"))
        .to_string()
}

#[tokio::test]
async fn stdio_with_tcp_gallery_reports_a_working_url() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut cmd = Command::new(BIN);
    cmd.args(["stdio", "--gallery", "tcp:127.0.0.1:0"])
        .env("RUST_LOG", "warn");
    let (transport, _stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn scry-mcp stdio");
    let run = async {
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .expect("initialize");
        let result = to_json(
            &client
                .call_tool(whiteboard_call("e2e", VALID_SVG_CODE))
                .await
                .expect("tools/call"),
        );
        assert!(!is_error(&result), "{result}");
        let url = gallery_line(&result_text(&result));
        let rest = url.strip_prefix("http://127.0.0.1:").expect(&url);
        let (port, path) = rest.split_once('/').expect(&url);
        assert_ne!(port, "0", "the real port is reported: {url}");
        assert_eq!(path, "gallery/board/e2e");
        let png = http_tcp(
            &format!("127.0.0.1:{port}"),
            "GET",
            &format!("/{path}/png"),
            &[("Host", "localhost")],
            b"",
        )
        .await;
        assert_eq!(png.status, 200);
        assert_eq!(png.header("Content-Type"), Some("image/png"));
        assert!(png.body.starts_with(b"\x89PNG"));
        client.cancel().await.expect("cancel");
    };
    tokio::time::timeout(SERVE_DEADLINE, run)
        .await
        .expect("timed out");
}

#[tokio::test]
async fn serve_with_unix_gallery_reports_the_socket() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let mcp = dir.path().join("mcp.sock");
    let gsock = dir.path().join("gallery.sock");
    let gspec = format!("unix:{}", gsock.display());
    let mut serve = ServeProcess::start(&mcp, &["--gallery", &gspec]).await;
    let run = async {
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(StreamableHttpClientTransport::from_unix_socket(
                mcp.to_str().unwrap(),
                "http://localhost/mcp",
            ))
            .await
            .expect("initialize");
        let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
        assert!(
            instructions.contains(gsock.to_str().unwrap()),
            "{instructions}"
        );
        let result = to_json(
            &client
                .call_tool(whiteboard_call("u", VALID_SVG_CODE))
                .await
                .expect("tools/call"),
        );
        assert!(!is_error(&result), "{result}");
        let line = gallery_line(&result_text(&result));
        assert!(
            line.starts_with(&format!(
                "/gallery/board/u on unix socket {}",
                gsock.display()
            )),
            "{line}"
        );
        assert!(
            !line.contains("http://127"),
            "no browser URL for a unix gallery: {line}"
        );
        let png = http_unix(
            &gsock,
            "GET",
            "/gallery/board/u/png",
            &[("Host", "localhost")],
            b"",
        )
        .await;
        assert_eq!(png.status, 200);
        assert!(png.body.starts_with(b"\x89PNG"));
        client.cancel().await.expect("cancel");
    };
    tokio::time::timeout(SERVE_DEADLINE, run)
        .await
        .expect("timed out");

    let status = serve.signal_and_wait(libc::SIGTERM).await;
    assert!(status.success(), "{status}");
    for sock in [&mcp, &gsock] {
        assert!(
            !Path::new(sock).exists(),
            "{} removed at shutdown",
            sock.display()
        );
    }
}

// --- lifecycle and limits -----------------------------------------------------

use scry_mcp::gallery::GalleryLimits;
use std::time::Duration;

async fn gallery_with(limits: GalleryLimits) -> (RunningGallery, String, SharedState) {
    let spec: GallerySpec = "tcp:127.0.0.1:0".parse().unwrap();
    let bound = BoundGallery::bind(&spec).await.expect("bind gallery");
    let location = bound.location().clone();
    let state = state_with_board(location.clone());
    let addr = authority(&location);
    (
        bound.serve_with(BoardsView::new(&state), limits),
        addr,
        state,
    )
}

/// `stop()` means stopped: an idle keep-alive connection and an open SSE
/// stream are both closed before it returns, not left running detached.
#[tokio::test]
async fn stop_closes_keep_alive_and_sse_connections() {
    let _wd = Watchdog::new(WATCHDOG);
    let (gallery, addr, _state) = gallery_with(GalleryLimits::default()).await;
    let host = [("Host", "localhost")];

    let mut idle = tokio::net::TcpStream::connect(&addr).await.unwrap();
    assert_eq!(
        request_keep_open(&mut idle, "GET", "/gallery/style.css", &host).await,
        200
    );
    let mut sse = tokio::net::TcpStream::connect(&addr).await.unwrap();
    assert_eq!(
        request_keep_open(&mut sse, "GET", "/gallery/events", &host).await,
        200
    );

    tokio::time::timeout(Duration::from_secs(10), gallery.stop())
        .await
        .expect("stop() finishes");
    assert!(
        closed_within(&mut idle, Duration::from_secs(1)).await,
        "the keep-alive connection outlived stop()"
    );
    assert!(
        closed_within(&mut sse, Duration::from_secs(1)).await,
        "the SSE stream outlived stop()"
    );
    assert!(
        tokio::net::TcpStream::connect(&addr).await.is_err(),
        "the listener is closed"
    );
}

/// Each SSE stream holds a permit for its whole life; past the cap the
/// gallery answers 503 instead of piling up subscribers. Closing one frees
/// its permit.
#[tokio::test]
async fn sse_subscribers_are_capped() {
    let _wd = Watchdog::new(WATCHDOG);
    let limits = GalleryLimits {
        max_sse_streams: 2,
        ..GalleryLimits::default()
    };
    let (gallery, addr, _state) = gallery_with(limits).await;
    let host = [("Host", "localhost")];
    let mut streams = Vec::new();
    for _ in 0..2 {
        let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
        assert_eq!(
            request_keep_open(&mut s, "GET", "/gallery/events", &host).await,
            200
        );
        streams.push(s);
    }
    let over = get(&addr, "/gallery/events", "localhost").await;
    assert_eq!(over.status, 503, "{}", over.text());
    assert!(over.header("Retry-After").is_some());

    drop(streams.pop());
    let mut again = None;
    for _ in 0..50 {
        let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
        if request_keep_open(&mut s, "GET", "/gallery/events", &host).await == 200 {
            again = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(again.is_some(), "a closed stream frees its permit");
    gallery.stop().await;
}

/// Past the connection cap the gallery stops accepting until a connection
/// closes, instead of serving without bound.
#[tokio::test]
async fn connections_are_capped() {
    let _wd = Watchdog::new(WATCHDOG);
    let limits = GalleryLimits {
        max_connections: 2,
        ..GalleryLimits::default()
    };
    let (gallery, addr, _state) = gallery_with(limits).await;
    let host = [("Host", "localhost")];
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
        assert_eq!(
            request_keep_open(&mut s, "GET", "/gallery/style.css", &host).await,
            200
        );
        held.push(s);
    }
    let third = tokio::spawn({
        let addr = addr.clone();
        async move { get(&addr, "/gallery/style.css", "localhost").await.status }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!third.is_finished(), "a third connection was served");
    drop(held.pop());
    let status = tokio::time::timeout(Duration::from_secs(10), third)
        .await
        .expect("served once a slot frees")
        .unwrap();
    assert_eq!(status, 200);
    gallery.stop().await;
}

/// A connection that never finishes its request head is closed after the
/// header timeout instead of holding a slot forever.
#[tokio::test]
async fn slow_request_heads_time_out() {
    let _wd = Watchdog::new(WATCHDOG);
    let limits = GalleryLimits {
        header_read_timeout: Duration::from_millis(300),
        ..GalleryLimits::default()
    };
    let (gallery, addr, _state) = gallery_with(limits).await;
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    use tokio::io::AsyncWriteExt;
    s.write_all(b"GET /gallery/ HTTP/1.1\r\nHost: local")
        .await
        .unwrap();
    assert!(
        closed_within(&mut s, Duration::from_secs(5)).await,
        "a half-sent request head kept its connection"
    );
    gallery.stop().await;
}

/// An idle keep-alive connection (one complete request answered, then
/// nothing) is closed after the header timeout, not kept open forever: this
/// is distinct from a half-sent head.
#[tokio::test]
async fn idle_keep_alive_connections_time_out() {
    let _wd = Watchdog::new(WATCHDOG);
    let limits = GalleryLimits {
        header_read_timeout: Duration::from_millis(300),
        ..GalleryLimits::default()
    };
    let (gallery, addr, _state) = gallery_with(limits).await;
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let host = [("Host", "localhost")];
    assert_eq!(
        request_keep_open(&mut s, "GET", "/gallery/style.css", &host).await,
        200
    );
    // Still open right after the response: keep-alive is in effect.
    assert!(
        !closed_within(&mut s, Duration::from_millis(100)).await,
        "the connection closed at once; keep-alive is not being exercised"
    );
    let idle_since = std::time::Instant::now();
    assert!(
        closed_within(&mut s, Duration::from_secs(5)).await,
        "an idle keep-alive connection was never closed"
    );
    assert!(
        idle_since.elapsed() < Duration::from_secs(3),
        "closed only after {:?}",
        idle_since.elapsed()
    );
    gallery.stop().await;
}

// --- the binary: every way out removes a unix gallery -------------------------

async fn eventually_async<F, Fut>(within: Duration, mut cond: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let end = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < end {
        if cond().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// SIGTERM or SIGINT to `stdio` with a unix gallery, mid-session and with a
/// live-reload stream open: the process exits promptly, the stream is
/// closed and the socket is gone.
#[tokio::test]
async fn stdio_unix_gallery_is_cleaned_up_on_signals() {
    let _wd = Watchdog::new(WATCHDOG);
    for (sig, sig_name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGINT, "SIGINT")] {
        let dir = private_dir();
        let gsock = dir.path().join("gallery.sock");
        let mut cmd = Command::new(BIN);
        cmd.arg("stdio")
            .arg("--gallery")
            .arg(format!("unix:{}", gsock.display()))
            .env("RUST_LOG", "scry_mcp=info");
        let (transport, stderr) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn scry-mcp stdio");
        let log = collect(stderr.expect("piped stderr"));
        let pid = transport.id().expect("child pid");
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .expect("initialize");
        let mut sse = tokio::net::UnixStream::connect(&gsock).await.unwrap();
        assert_eq!(
            request_keep_open(&mut sse, "GET", "/gallery/events", &[("Host", "localhost")]).await,
            200
        );
        unsafe { libc::kill(pid as libc::pid_t, sig) };
        assert!(
            eventually(Duration::from_secs(10), || pid_not_running(pid)).await,
            "signal {sig}: stdio didn't exit"
        );
        assert!(closed_within(&mut sse, Duration::from_secs(1)).await);
        assert!(
            !gsock.exists(),
            "signal {sig}: the gallery socket was removed"
        );
        drop(client);
        let log = finished(log).await;
        assert!(log.contains(&format!("{sig_name}, shutting down")), "{log}");
        assert!(log.contains("removed socket"), "{log}");
        assert!(!log.contains("ERROR"), "{log}");
    }
}

/// On a signal, `stdio` stops its Python workers at once, not after the
/// gallery has spent its grace period on a connection that won't finish
/// (here, a large response its client never reads): a running cell is
/// interrupted, and every worker is gone while the gallery is still
/// waiting.
#[tokio::test]
async fn stdio_signal_stops_workers_without_waiting_for_the_gallery() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let gsock = dir.path().join("gallery.sock");
    let mut cmd = Command::new(BIN);
    cmd.args(["stdio", "--no-sandbox", "--exec-timeout", "600"])
        .arg("--gallery")
        .arg(format!("unix:{}", gsock.display()))
        .env("RUST_LOG", "scry_mcp=info");
    let (transport, stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scry-mcp stdio");
    let log = collect(stderr.expect("piped stderr"));
    let pid = transport.id().expect("child pid");
    let client = client_config(ProtocolVersion::V_2025_11_25)
        .serve(transport)
        .await
        .expect("initialize");
    // A board whose SVG is far larger than the socket buffers.
    let big = r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><!--' + 'x' * (8 << 20) + '--></svg>')"#;
    let made = to_json(
        &client
            .call_tool(whiteboard_call("big", big))
            .await
            .expect("tools/call"),
    );
    assert!(!is_error(&made), "{made}");
    let running = Marker::new("stdio-sig-busy");
    let peer = client.peer().clone();
    let spin = format!("{}\nwhile True: pass", running.touch_py());
    let busy = tokio::spawn(async move { peer.call_tool(whiteboard_call("busy", &spin)).await });
    running.wait(Duration::from_secs(10)).await;
    let workers = children_of(pid);
    assert_eq!(workers.len(), 2, "a worker per board: {workers:?}");

    // Its SVG, never read past the status line: the gallery's connection
    // stays mid-response until it is aborted.
    let mut stuck = tokio::net::UnixStream::connect(&gsock).await.unwrap();
    stuck
        .write_all(b"GET /gallery/board/big/svg HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0u8; 12];
    stuck.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");

    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    for &worker in &workers {
        assert!(
            eventually(Duration::from_secs(10), || pid_not_running(worker)).await,
            "worker {worker} was never stopped"
        );
    }
    assert!(
        gsock.exists(),
        "the worker was stopped only after the gallery had finished stopping"
    );
    assert!(
        eventually(Duration::from_secs(10), || pid_not_running(pid)).await,
        "stdio didn't exit"
    );
    let log = finished(log).await;
    let workers_stopped = log.find("stopped 2 Python worker(s)").expect(&log);
    let gallery_stopped = log.find("gallery.sock (path /gallery/; no browser URL) stopped");
    let gallery_stopped = gallery_stopped.expect(&log);
    assert!(workers_stopped < gallery_stopped, "{log}");
    assert!(
        log.contains("closed 1 connection(s) that didn't finish"),
        "{log}"
    );
    let _ = busy.await;
    drop(stuck);
    drop(client);
}

/// The session failing before it starts (stdin closed at once, so no
/// initialize) is also a way out that must remove the gallery socket. A
/// client that hangs up without initializing is an error, logged as one
/// and in the exit status: the operator should see why no session ran.
#[tokio::test]
async fn stdio_unix_gallery_is_cleaned_up_when_the_session_fails() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = private_dir();
    let gsock = dir.path().join("gallery.sock");
    let (stdin_r, stdin_w) = std::io::pipe().unwrap();
    let mut child = Command::new(BIN)
        .arg("stdio")
        .arg("--gallery")
        .arg(format!("unix:{}", gsock.display()))
        .env("RUST_LOG", "scry_mcp=info")
        .stdin(Stdio::from(stdin_r))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn scry-mcp stdio");
    let log = collect(child.stderr.take().expect("piped stderr"));
    assert!(
        eventually_async(SERVE_DEADLINE, || http_answers(&gsock)).await,
        "the stdio gallery never answered"
    );
    drop(stdin_w);
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("stdio exits once stdin closes")
        .unwrap();
    assert!(!status.success(), "no session is an error: {status}");
    assert!(!gsock.exists(), "the gallery socket was removed");
    let log = finished(log).await;
    assert!(
        log.contains(
            "ERROR scry_mcp::cli: MCP serve error: ConnectionClosed(\"initialize request\")"
        ),
        "{log}"
    );
    assert!(log.contains("removed socket"), "{log}");
    assert!(
        log.contains("Error: connection closed: initialize request"),
        "{log}"
    );
}

/// Read a child's stderr to the end in the background, so its log is
/// asserted on rather than spilled into the test output.
fn collect(mut stderr: tokio::process::ChildStderr) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut log = String::new();
        stderr
            .read_to_string(&mut log)
            .await
            .expect("read the child's stderr");
        log
    })
}

/// The whole log, once the child (and every process sharing its stderr)
/// has closed it.
async fn finished(log: tokio::task::JoinHandle<String>) -> String {
    tokio::time::timeout(SERVE_DEADLINE, log)
        .await
        .expect("the child's stderr closes")
        .unwrap()
}
