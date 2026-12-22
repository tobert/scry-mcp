use crate::archive::ArchiveReader;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{RwLock, broadcast};

/// An earlier version of a board, kept in memory (the latest
/// [`crate::archive::MEMORY_HISTORY`]); the archive, when there is one,
/// keeps them all.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub svg: Arc<str>,
    pub png: Arc<[u8]>,
    pub alt: String,
    pub timestamp: DateTime<Utc>,
    pub version: u64,
    /// The cell that drew it, kept only without an archive (with one, the
    /// cell log has it).
    pub source: Option<Source>,
}

/// The cell that drew a board version.
#[derive(Clone, Debug)]
pub struct Source {
    pub cell: u64,
    pub code: Arc<str>,
}

/// A board: it exists once something has been published to it, and `width`
/// and `height` are its image's. `svg` and `png` are shared so readers (the gallery,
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
    /// The current image's version: 1 for the first published. With an
    /// archive, its number on disk.
    pub version: u64,
    /// The cell that drew the current image; `None` for one loaded from
    /// the archive, whose cell log has it.
    pub source: Option<Source>,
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
    Deleted,
}

pub struct AppState {
    pub boards: RwLock<HashMap<String, Board>>,
    /// Deleted boards: the last version each had, so writing to the name
    /// again continues from it. Change it only under `boards`' write lock,
    /// so a reader holding the read lock sees the two agree.
    pub deleted: Mutex<HashMap<String, u64>>,
    pub event_tx: broadcast::Sender<BoardEvent>,
    /// Where the gallery listens, if it runs; used to tell models where a
    /// board can be viewed.
    pub gallery: Option<GalleryLocation>,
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
    /// Reached through a proxy (e.g. `tailscale serve`) at a public URL
    /// (`--gallery-url`): links use `base` (`scheme://host[:port]`, no
    /// trailing slash). `listener` says where the gallery itself listens,
    /// for logs and instructions.
    Public { base: String, listener: String },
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
            GalleryLocation::Public { base, listener } => {
                format!("{base}/gallery/ (proxied to {listener})")
            }
        }
    }

    /// Where board `name` can be viewed; it shows the latest version.
    pub fn board_ref(&self, name: &str) -> String {
        self.link(&Self::board_path(name))
    }

    /// Board `name`'s path in any gallery.
    pub fn board_path(name: &str) -> String {
        format!("/gallery/board/{}", url_encode(name))
    }

    /// Where version `version` of board `name` can be viewed, for good:
    /// archived versions never change.
    pub fn version_ref(&self, name: &str, version: u64) -> String {
        self.link(&format!("/gallery/board/{}/v/{version}", url_encode(name)))
    }

    fn link(&self, path: &str) -> String {
        match self {
            GalleryLocation::Http { authority } => format!("http://{authority}{path}"),
            GalleryLocation::Public { base, .. } => format!("{base}{path}"),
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
    archive: Option<ArchiveReader>,
}

impl BoardsView {
    pub fn new(state: &SharedState) -> Self {
        Self {
            state: state.clone(),
            archive: None,
        }
    }

    /// Also read archived versions (the gallery's permalinks) from
    /// `archive`, which can only read.
    pub fn with_archive(mut self, archive: ArchiveReader) -> Self {
        self.archive = Some(archive);
        self
    }

    /// The archive's read-only view, if there is an archive.
    pub fn archive(&self) -> Option<&ArchiveReader> {
        self.archive.as_ref()
    }

    /// Run `f` with a shared borrow of every board, under the store's read
    /// lock. Keep `f` short: copy out what you need (`svg`/`png` are `Arc`s)
    /// and build pages after it returns, so readers never hold up a
    /// cell publishing its board.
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

impl AppState {
    pub fn new(gallery: Option<GalleryLocation>) -> SharedState {
        let (event_tx, _) = broadcast::channel(64);
        Arc::new(AppState {
            boards: RwLock::new(HashMap::new()),
            deleted: Mutex::default(),
            event_tx,
            gallery,
        })
    }

    /// Where board `name` can be viewed in the gallery, if one runs.
    pub fn board_url(&self, name: &str) -> Option<String> {
        Some(self.gallery.as_ref()?.board_ref(name))
    }

    /// Where version `version` of board `name` can be viewed in the
    /// gallery, if one runs. Only archived versions are served there.
    pub fn version_url(&self, name: &str, version: u64) -> Option<String> {
        Some(self.gallery.as_ref()?.version_ref(name, version))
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
    fn a_public_url_replaces_the_listener_in_links() {
        let public = GalleryLocation::Public {
            base: "https://box.tailnet.ts.net:8443".into(),
            listener: "HTTP on unix socket /run/user/1/scry/gallery.sock".into(),
        };
        assert_eq!(
            public.board_ref("a b"),
            "https://box.tailnet.ts.net:8443/gallery/board/a%20b"
        );
        assert_eq!(
            public.version_ref("a b", 7),
            "https://box.tailnet.ts.net:8443/gallery/board/a%20b/v/7"
        );
        let d = public.describe();
        assert!(
            d.starts_with("https://box.tailnet.ts.net:8443/gallery/"),
            "{d}"
        );
        assert!(d.contains("/run/user/1/scry/gallery.sock"), "{d}");
    }

    #[test]
    fn version_refs_follow_the_gallery_location() {
        let tcp = GalleryLocation::Http {
            authority: "127.0.0.1:3333".into(),
        };
        assert_eq!(
            tcp.version_ref("x", 12),
            "http://127.0.0.1:3333/gallery/board/x/v/12"
        );
        let unix = GalleryLocation::Unix {
            socket: PathBuf::from("/s/g.sock"),
        };
        let r = unix.version_ref("x", 3);
        assert!(
            r.starts_with("/gallery/board/x/v/3 on unix socket /s/g.sock"),
            "{r}"
        );
        let state = AppState::new(Some(tcp));
        assert_eq!(
            state.version_url("x", 2).as_deref(),
            Some("http://127.0.0.1:3333/gallery/board/x/v/2")
        );
        assert_eq!(AppState::new(None).version_url("x", 2), None);
    }
}
