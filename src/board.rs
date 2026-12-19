use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};

#[derive(Clone, Debug)]
#[allow(dead_code)] // fields stored for future history/undo support
pub struct Snapshot {
    pub svg: Arc<str>,
    pub png: Arc<[u8]>,
    pub alt: String,
    pub timestamp: DateTime<Utc>,
}

/// A board. `svg` and `png` are shared so readers (the gallery,
/// `whiteboard_list`) copy them out of the store's lock in O(1) and do any
/// heavy work after releasing it.
pub struct Board {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub svg: Arc<str>,
    pub png: Arc<[u8]>,
    pub alt: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub history: Vec<Snapshot>,
}

#[derive(Clone, Debug)]
pub struct BoardEvent {
    pub board_name: String,
    pub event_type: BoardEventType,
}

#[derive(Clone, Debug)]
pub enum BoardEventType {
    Created,
    Updated,
}

pub struct AppState {
    pub boards: RwLock<HashMap<String, Board>>,
    pub event_tx: broadcast::Sender<BoardEvent>,
    /// Where the gallery listens, if it runs; used to tell models where a
    /// board can be viewed.
    pub gallery: Option<GalleryLocation>,
    pub output_dir: Option<PathBuf>,
}

pub type SharedState = Arc<AppState>;

/// A bound gallery listener's address, for telling people where boards are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryLocation {
    /// `http://{authority}`; `authority` is `host:port` with IPv6 hosts
    /// bracketed and the port actually bound.
    Http { authority: String },
    /// HTTP over a Unix socket: there is no browser URL.
    Unix { socket: PathBuf },
}

impl GalleryLocation {
    /// The gallery's own address, for logs and server instructions.
    pub fn describe(&self) -> String {
        match self {
            GalleryLocation::Http { authority } => format!("http://{authority}/gallery/"),
            GalleryLocation::Unix { socket } => format!(
                "HTTP on unix socket {} (path /gallery/; no browser URL)",
                socket.display()
            ),
        }
    }

    /// Where board `name` can be viewed.
    pub fn board_ref(&self, name: &str) -> String {
        let path = format!("/gallery/board/{}", url_encode(name));
        match self {
            GalleryLocation::Http { authority } => format!("http://{authority}{path}"),
            GalleryLocation::Unix { socket } => format!(
                "{path} on unix socket {} (no browser URL; e.g. curl --unix-socket {} \
                 http://localhost{path})",
                socket.display(),
                socket.display()
            ),
        }
    }
}

/// Read-only access to the board store, for the gallery. It can read boards
/// and subscribe to change events, nothing else: it holds no executor and
/// hands out only shared references.
#[derive(Clone)]
pub struct BoardsView {
    state: SharedState,
}

impl BoardsView {
    pub fn new(state: &SharedState) -> Self {
        Self {
            state: state.clone(),
        }
    }

    /// Run `f` with a shared borrow of every board, under the store's read
    /// lock. Keep `f` short: copy out what you need (`svg`/`png` are `Arc`s)
    /// and build pages after it returns, so readers never hold up a
    /// whiteboard call publishing its board.
    pub async fn read<R>(&self, f: impl FnOnce(&HashMap<String, Board>) -> R) -> R {
        f(&*self.state.boards.read().await)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BoardEvent> {
        self.state.event_tx.subscribe()
    }
}

/// Maximum board name length in bytes.
const MAX_NAME_LEN: usize = 128;

/// Validate a board name. Returns Ok(()) or an error message.
pub fn validate_board_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Board name cannot be empty".into());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!(
            "Board name too long ({} bytes, max {MAX_NAME_LEN})",
            name.len()
        ));
    }
    if name.contains('/') || name.contains('\0') || name.contains('\n') || name.contains('\r') {
        return Err("Board name cannot contain /, null, or newline characters".into());
    }
    // Must be valid as a URL path segment
    if name.starts_with('.') || name.starts_with(' ') || name.ends_with(' ') {
        return Err("Board name cannot start with '.' or have leading/trailing spaces".into());
    }
    Ok(())
}

/// Escape a string for safe embedding in HTML text content and attributes.
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Percent-encode a board name for use in URL paths.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// Convert a board name to a filesystem-safe filename.
/// Keeps `[A-Za-z0-9._-]`, replaces everything else with `_`.
pub fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

impl AppState {
    pub fn new(gallery: Option<GalleryLocation>, output_dir: Option<PathBuf>) -> SharedState {
        let (event_tx, _) = broadcast::channel(64);
        Arc::new(AppState {
            boards: RwLock::new(HashMap::new()),
            event_tx,
            gallery,
            output_dir,
        })
    }

    /// Where board `name` can be viewed in the gallery, if one runs.
    pub fn board_url(&self, name: &str) -> Option<String> {
        Some(self.gallery.as_ref()?.board_ref(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_board_name() {
        assert!(validate_board_name("hello").is_ok());
        assert!(validate_board_name("my-board-123").is_ok());
        assert!(validate_board_name("").is_err());
        assert!(validate_board_name("a/b").is_err());
        assert!(validate_board_name(".hidden").is_err());
        assert!(validate_board_name(&"x".repeat(200)).is_err());
    }

    #[test]
    fn test_html_escape() {
        assert_eq!(html_escape("<script>"), "&lt;script&gt;");
        assert_eq!(html_escape("a&b"), "a&amp;b");
        assert_eq!(html_escape(r#"x"y'z"#), "x&quot;y&#x27;z");
    }

    #[test]
    fn test_url_encode() {
        assert_eq!(url_encode("hello"), "hello");
        assert_eq!(url_encode("hello world"), "hello%20world");
        assert_eq!(url_encode("a/b"), "a%2Fb");
    }

    #[test]
    fn board_refs_follow_the_gallery_location() {
        let tcp = GalleryLocation::Http {
            authority: "[::1]:3333".into(),
        };
        assert_eq!(
            tcp.board_ref("a b"),
            "http://[::1]:3333/gallery/board/a%20b"
        );
        let unix = GalleryLocation::Unix {
            socket: PathBuf::from("/run/user/1/scry/gallery.sock"),
        };
        let r = unix.board_ref("x");
        assert!(
            r.starts_with("/gallery/board/x on unix socket /run/user/1/scry/gallery.sock"),
            "{r}"
        );
        assert!(r.contains("curl --unix-socket"), "{r}");
        assert!(
            !r.contains("http://localhost:"),
            "no port for a unix socket: {r}"
        );
    }

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("hello"), "hello");
        assert_eq!(sanitize_filename("my-board_1.0"), "my-board_1.0");
        assert_eq!(sanitize_filename("foo bar"), "foo_bar");
        assert_eq!(sanitize_filename("café"), "caf_");
        assert_eq!(sanitize_filename("a@b#c!d"), "a_b_c_d");
    }
}
