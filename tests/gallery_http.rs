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
    let state = AppState::new(Some(location), None);
    let now = Utc::now();
    state.boards.try_write().unwrap().insert(
        "demo board".into(),
        Board {
            name: "demo board".into(),
            width: 4,
            height: 4,
            svg: SCRIPTED_SVG.into(),
            png: vec![0x89, b'P', b'N', b'G'],
            alt: String::new(),
            created_at: now,
            updated_at: now,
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
