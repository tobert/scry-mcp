//! The archive: every published board version and every cell, kept on disk
//! in the state dir so they outlive the process.
//!
//! Scry archives, agents recall, scry never restores: after a restart the
//! board store is loaded from here (the gallery and `whiteboard_list` show
//! archived boards at once), but no Python state comes back. A notebook's
//! first result in a new interpreter says so and names its cell log.
//!
//! Layout of a state dir:
//!
//! ```text
//! <state>/
//!   format                     "scry-archive 1"
//!   lock                       flocked for the process lifetime
//!   boards/<enc(board)>/
//!     v000001.svg              the published SVG (with <desc> if alt was given)
//!     v000001.png              its rendering
//!     v000001.json             metadata; written last, so it commits the version
//!     deleted                  present once the board has been deleted
//!   notebooks/<enc(notebook)>/
//!     cells.jsonl              one JSON object per cell, appended
//!     outputs/<cell>-<k>.<ext> what cell <cell> displayed, item <k>, one
//!                              file per representation (png, jpg, svg,
//!                              md, tex, json, html, txt); `.svg.png` is
//!                              scry's rendering of an SVG output
//! ```
//!
//! Durability: files are written to a temporary name, fsynced, and renamed
//! into place, then the directory is fsynced. A board version's SVG and PNG
//! are durable before its metadata is written, and a version without
//! metadata is not loaded. Each cell entry is one `write` of one line on an
//! `O_APPEND` descriptor, then `fdatasync`; a failed write is truncated
//! away. A torn last line found at startup (a crash mid-append) is logged
//! as an error: if it is a whole entry missing only its newline, the
//! newline is added and the entry kept; otherwise it is moved aside into
//! `cells.jsonl.torn-<offset>-<time>` and truncated away. Earlier entries
//! are untouched. Anything else unreadable stops startup with an
//! error naming the file: scry won't append to a log it can't read.
//!
//! Names on disk ([`encode_name`]) are an injective encoding of the board
//! or notebook name; the real name is kept in the metadata and checked
//! against the directory name on load.
//!
//! Deleting a board (`whiteboard_delete`) writes its `deleted` marker: the
//! highest version number reserved for it then. The board is hidden while
//! its latest committed version is no higher, so the next version written
//! brings it back by being committed, with no second step a crash could
//! interrupt. Numbers continue past the marker.
//!
//! Nothing is ever deleted from disk. To prune, stop scry and delete files
//! yourself.

use crate::board::{Board, Snapshot};
use crate::exec::{Captured, DisplayKind, Outcome};
use crate::socket::{self, CreateMissing};
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The marker file naming the archive format.
pub const FORMAT_FILE: &str = "format";
/// Its contents for this version of the layout.
pub const FORMAT: &str = "scry-archive 1\n";
/// The lock file, flocked for the process lifetime.
pub const LOCK_FILE: &str = "lock";
pub const BOARDS_DIR: &str = "boards";
pub const NOTEBOOKS_DIR: &str = "notebooks";
/// A notebook's cell log, in `notebooks/<enc>/`.
pub const CELL_LOG: &str = "cells.jsonl";
/// A notebook's display outputs, in `notebooks/<enc>/`.
pub const OUTPUTS_DIR: &str = "outputs";
/// A deleted board's marker, in `boards/<enc>/`.
pub const DELETED_FILE: &str = "deleted";
/// Temporary files start with this; encoded names never do.
const TMP_PREFIX: &str = ".tmp.";
/// Earlier versions kept in memory per board (the gallery's history). The
/// archive keeps them all.
pub const MEMORY_HISTORY: usize = 50;
/// Longest encoded name kept whole; longer ones are cut and hashed.
const MAX_ENCODED: usize = 200;
/// How much of a cut encoded name is kept before the hash.
const CUT_ENCODED: usize = 150;

/// The default state dir for `serve` on `socket` (its canonical path):
/// `$XDG_STATE_HOME/scry/<socket-stem>-<hash8>`, with `$HOME/.local/state`
/// for an unset or empty `XDG_STATE_HOME` (the XDG default). `hash8` is
/// the first 8 hex digits of the SHA-256 of the socket path, so sockets
/// with the same name in different directories get different archives.
pub fn default_state_dir(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
    socket: &Path,
) -> anyhow::Result<PathBuf> {
    let base = match xdg_state_home.filter(|d| !d.is_empty()) {
        Some(dir) => {
            let dir = Path::new(dir);
            if !dir.is_absolute() {
                bail!(
                    "XDG_STATE_HOME is a relative path ({}); it must be absolute. Pass \
                     --state-dir PATH instead.",
                    dir.display()
                );
            }
            dir.to_path_buf()
        }
        None => {
            let Some(home) = home.filter(|h| !h.is_empty()) else {
                bail!(
                    "neither XDG_STATE_HOME nor HOME is set, so there is no default state \
                     dir ($XDG_STATE_HOME/scry/...). Pass --state-dir PATH."
                );
            };
            let home = Path::new(home);
            if !home.is_absolute() {
                bail!(
                    "HOME is a relative path ({}); it must be absolute. Pass --state-dir \
                     PATH instead.",
                    home.display()
                );
            }
            home.join(".local").join("state")
        }
    };
    let Some(stem) = socket.file_stem() else {
        bail!("socket path {} has no file name", socket.display());
    };
    let digest = Sha256::digest(socket.as_os_str().as_bytes());
    let mut dir_name = stem.to_os_string();
    dir_name.push(format!("-{}", hex(&digest[..4])));
    Ok(base.join("scry").join(dir_name))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The on-disk name for a board or notebook name. Injective: bytes outside
/// `[A-Za-z0-9_.-]` (and a leading `.`) become `%XX`, so `%` itself is
/// always encoded and decoding is unambiguous. An encoding longer than 200
/// bytes is cut to its first 150 (never inside a `%XX`) followed by `~` and
/// 32 hex digits of the name's SHA-256; `~` is always encoded otherwise, so
/// the two forms never meet. The real name is kept in the metadata.
pub fn encode_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    // Where each encoded atom ends, to cut between atoms.
    let mut boundaries = Vec::with_capacity(name.len());
    for (i, b) in name.bytes().enumerate() {
        match b {
            b'.' if i == 0 => out.push_str("%2E"),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
        boundaries.push(out.len());
    }
    if out.len() <= MAX_ENCODED {
        return out;
    }
    let cut = boundaries
        .iter()
        .copied()
        .take_while(|&end| end <= CUT_ENCODED)
        .last()
        .unwrap_or(0);
    let digest = Sha256::digest(name.as_bytes());
    format!("{}~{}", &out[..cut], hex(&digest[..16]))
}

/// The metadata of one board version, `v<N>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VersionMeta {
    pub board: String,
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub alt: String,
    /// When the board was first created.
    pub board_created_at: DateTime<Utc>,
    pub published_at: DateTime<Utc>,
    /// The notebook and cell that produced it.
    pub notebook: String,
    pub cell: u64,
}

impl VersionMeta {
    /// Make `width` and `height` those of `png`, the version's image: older
    /// versions of scry recorded the canvas asked for instead. The file on
    /// disk stays as it is.
    pub fn take_image_size(&mut self, png: &[u8]) {
        match crate::display::image_dimensions(png, "image/png") {
            Ok(size) => (self.width, self.height) = size,
            Err(e) => tracing::warn!(
                "board {:?} version {}: cannot read its PNG's size ({e}); using the metadata's",
                self.board,
                self.version
            ),
        }
    }
}

/// A board's `deleted` marker.
#[derive(Debug, Serialize, Deserialize)]
struct DeletionMarker {
    board: String,
    /// Versions up to this one are deleted.
    version: u64,
    deleted_at: DateTime<Utc>,
}

/// A board version as published, to write.
pub struct NewVersion<'a> {
    pub board: &'a str,
    pub svg: &'a str,
    pub png: &'a [u8],
    pub alt: &'a str,
    pub width: u32,
    pub height: u32,
    pub board_created_at: DateTime<Utc>,
    pub published_at: DateTime<Utc>,
    pub notebook: &'a str,
    pub cell: u64,
}

/// Where a saved version's files are.
#[derive(Debug, Clone)]
pub struct SavedVersion {
    pub version: u64,
    pub svg: PathBuf,
    pub png: PathBuf,
    pub meta: PathBuf,
}

// How a cell ended, as logged. The first six are the executor's outcomes.
// (`//`: these are in an outputSchema.)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    Ok,
    // The cell raised.
    Error,
    // Interrupted (SIGINT) and stopped within the grace period; the
    // namespace survived.
    Interrupted,
    // Interrupted, didn't stop, worker killed; the namespace is gone.
    Killed,
    // Killed while still being sent to a worker that had stopped reading:
    // the cell never started.
    NotDelivered,
    // The worker exited on its own; the namespace is gone.
    Crashed,
    // The worker broke the protocol and was killed; the cell may have run.
    WorkerFailed,
    // The executor refused or couldn't start the cell (e.g. the worker
    // couldn't be restarted). Nothing ran.
    NotRun,
    // The client cancelled the call after the cell was handed to the
    // executor. If it had started it was interrupted; its output was not
    // captured.
    Cancelled,
}

impl CellStatus {
    pub fn of(outcome: &Outcome) -> Self {
        match outcome {
            Outcome::Ok => CellStatus::Ok,
            Outcome::Error { .. } => CellStatus::Error,
            Outcome::Interrupted { .. } => CellStatus::Interrupted,
            Outcome::Killed {
                delivered: true, ..
            } => CellStatus::Killed,
            Outcome::Killed {
                delivered: false, ..
            } => CellStatus::NotDelivered,
            Outcome::Crashed { .. } => CellStatus::Crashed,
        }
    }
}

/// A board version a cell produced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardRef {
    pub board: String,
    pub version: u64,
}

/// A display output a cell produced, as logged: where its file is.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputRef {
    /// Which displayed object (1-based, in display order).
    pub index: usize,
    pub kind: DisplayKind,
    pub mime: String,
    /// Relative to the notebook's directory (`outputs/3-1.png`); `None` if
    /// this instance has no archive or the file couldn't be saved.
    pub file: Option<String>,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// scry's PNG rendering of the item's SVG, not something the cell made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rendered: bool,
    /// `text/plain` up to [`LOGGED_TEXT`] bytes, for reading the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Longest `text/plain` copied into a cell entry (the file has all of it).
pub const LOGGED_TEXT: usize = 4096;

/// One line of a cell log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CellEntry {
    /// Numbered from 1 per notebook, continuing across restarts.
    pub cell: u64,
    /// `<notebook>#<cell>`, as shown in tool results.
    pub id: String,
    pub notebook: String,
    pub code: String,
    pub status: CellStatus,
    /// What went wrong, for anything but `ok`: the traceback, or the
    /// executor's explanation.
    pub error: Option<String>,
    /// The cell ran but its SVG was rejected (malformed XML, render error).
    pub svg_error: Option<String>,
    /// Something this cell produced could not be archived.
    pub archive_error: Option<String>,
    pub stdout: String,
    pub stdout_truncated_bytes: u64,
    pub stderr: String,
    pub stderr_truncated_bytes: u64,
    /// The board version this cell published, if any. With an
    /// `archive_error`, it may be one that was written but not synced, and so
    /// not shown until a restart.
    pub board_version: Option<BoardRef>,
    /// This cell was the first to run in its namespace (no earlier cell
    /// ran there): the notebook's first cell in this server process, or the
    /// first after a close, a requested restart or its worker dying. Cells
    /// from here on rebuild state from scratch. A cancelled cell counts if
    /// it was delivered to the worker.
    pub new_namespace: bool,
    /// Why the previous worker died, if this cell was the first in the
    /// namespace that replaced it.
    pub restart_reason: Option<String>,
    pub sandbox: bool,
    /// The notebook's loadout. (Absent in logs from before loadouts: those
    /// cells ran on the stdlib set the `svg` loadout has now.)
    #[serde(default)]
    pub loadout: Option<String>,
    /// The tool that ran the cell (`scry_cell`, `whiteboard_write`; older
    /// logs say `python` or `whiteboard`).
    #[serde(default)]
    pub tool: Option<String>,
    /// What the cell displayed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputRef>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub duration_ms: u64,
}

impl CellEntry {
    pub fn set_output(&mut self, stdout: &Captured, stderr: &Captured) {
        self.stdout = stdout.text.clone();
        self.stdout_truncated_bytes = stdout.truncated_bytes;
        self.stderr = stderr.text.clone();
        self.stderr_truncated_bytes = stderr.truncated_bytes;
    }
}

/// What the archive held for a notebook at startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NotebookHistory {
    /// Entries in its cell log.
    pub cells: u64,
    /// The highest cell number logged (cells continue from here).
    pub last_cell: u64,
}

/// What [`Archive::open`] loaded.
#[derive(Default)]
pub struct Loaded {
    /// Every board with at least one complete version: the latest as
    /// current, up to [`MEMORY_HISTORY`] earlier ones as history.
    pub boards: Vec<Board>,
    pub notebooks: HashMap<String, NotebookHistory>,
    /// Deleted boards (not in `boards`): the last version each had.
    pub deleted: HashMap<String, u64>,
}

/// An open, locked state dir. Writes are blocking: call them from
/// `spawn_blocking`.
pub struct Archive {
    root: PathBuf,
    /// The state dir, opened for reading (so it can be fsynced).
    dir: OwnedFd,
    /// Per board (by encoded name): the highest version number reserved,
    /// whether or not its files were all written, or covered by its deletion
    /// marker. New versions take the next one, so nothing is overwritten.
    versions: Mutex<HashMap<String, u64>>,
    /// Per board (by encoded name): the last version committed by a save
    /// that then failed to sync. Not shown here, but a restart may show it.
    unsynced: Mutex<HashMap<String, u64>>,
    _lock: File,
    /// Tests only: what the first write to reach a point does there.
    #[cfg(test)]
    pub(crate) hold: Mutex<Option<(ArchiveHold, Held)>>,
}

/// What a write does at its [`ArchiveHold`]. Tests only.
#[cfg(test)]
pub(crate) enum Held {
    /// Block until the gate opens.
    Gate(Arc<crate::exec::hooks::Gate>),
    /// Panic, as a bug in the writer would.
    Panic,
    /// Fail there, as an I/O error would.
    Fail,
}

/// Where [`Archive::hold`] stops a write. Tests only.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveHold {
    /// A board version's number is reserved; none of its files is written.
    SaveVersion,
    /// The cell log is open; the entry is not yet written.
    AppendCell,
    /// A board version's metadata is renamed into place; its directory is
    /// not yet synced. ([`Held::Fail`] fails that sync.)
    CommitSync,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Archive").field("root", &self.root).finish()
    }
}

/// `O_RDONLY | O_DIRECTORY` open of `name` in `dir`, never following a
/// symlink.
fn open_dir_at(dir: &OwnedFd, name: &str) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Open subdirectory `name` of `dir`, creating it (0700, then fsyncing
/// `dir`) if it is missing.
fn ensure_dir_at(dir: &OwnedFd, name: &str, path: &Path) -> anyhow::Result<OwnedFd> {
    match open_dir_at(dir, name) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOENT) => {
            match rustix::fs::mkdirat(dir, name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot create {}", path.display()));
                }
            }
            rustix::fs::fsync(dir)
                .with_context(|| format!("cannot fsync the parent of {}", path.display()))?;
            open_dir_at(dir, name).with_context(|| format!("cannot open {}", path.display()))
        }
        Err(e) => Err(e).with_context(|| {
            format!(
                "cannot open {} (it must be a directory, not a symlink)",
                path.display()
            )
        }),
    }
}

/// The names in `dir`, without `.` and `..`.
fn list_dir(dir: &OwnedFd, path: &Path) -> anyhow::Result<Vec<String>> {
    let (names, odd) = list_names(dir, path)?;
    for name in odd {
        tracing::warn!("ignoring {}/{name}: not a name scry writes", path.display());
    }
    Ok(names)
}

/// The names in `dir` (sorted), and separately, lossily, those that
/// aren't UTF-8 (never names scry writes).
fn list_names(dir: &OwnedFd, path: &Path) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let entries = rustix::fs::Dir::read_from(dir)
        .with_context(|| format!("cannot list {}", path.display()))?;
    let (mut names, mut odd) = (Vec::new(), Vec::new());
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot list {}", path.display()))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        match std::str::from_utf8(name) {
            Ok(name) => names.push(name.to_string()),
            Err(_) => odd.push(String::from_utf8_lossy(name).into_owned()),
        }
    }
    names.sort();
    odd.sort();
    Ok((names, odd))
}

/// Read regular file `name` in `dir`; `None` if it doesn't exist.
fn read_at(dir: &OwnedFd, name: &str, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let fd = match rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot open {}", path.display())),
    };
    let st = rustix::fs::fstat(&fd).with_context(|| format!("cannot stat {}", path.display()))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        bail!("{} is not a regular file", path.display());
    }
    let mut bytes = Vec::with_capacity(st.st_size as usize);
    File::from(fd)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(Some(bytes))
}

/// Write `bytes` to `name` in `dir` atomically: a temporary file, fsynced,
/// then renamed over `name`. The caller fsyncs `dir` to make the rename
/// durable.
fn write_atomic(dir: &OwnedFd, name: &str, bytes: &[u8], path: &Path) -> anyhow::Result<()> {
    let tmp = format!("{TMP_PREFIX}{name}");
    let fd = rustix::fs::openat(
        dir,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .with_context(|| format!("cannot create a temporary file for {}", path.display()))?;
    let mut file = File::from(fd);
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("cannot write {}", path.display()))?;
    drop(file);
    rustix::fs::renameat(dir, tmp.as_str(), dir, name)
        .with_context(|| format!("cannot move {} into place", path.display()))?;
    Ok(())
}

fn fsync_dir(dir: &OwnedFd, path: &Path) -> anyhow::Result<()> {
    rustix::fs::fsync(dir).with_context(|| format!("cannot fsync directory {}", path.display()))
}

/// `v000001.svg` → `(1, "svg")`.
fn parse_version_file(name: &str) -> Option<(u64, &str)> {
    let rest = name.strip_prefix('v')?;
    let (num, ext) = rest.split_once('.')?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((num.parse().ok()?, ext))
}

fn version_file(version: u64, ext: &str) -> String {
    format!("v{version:06}.{ext}")
}

/// [`Archive::save_board_version`]'s error when the version was written
/// and committed (its metadata is in place) but syncing its directory
/// failed: it is on disk, and may or may not survive a crash. A scry that
/// restarts without a crash loads it.
#[derive(Debug)]
pub struct Unsynced {
    pub version: u64,
    pub meta: PathBuf,
    pub cause: String,
}

impl std::fmt::Display for Unsynced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "version {} was written ({} is in place), but syncing its directory failed ({}), \
             so it may not survive a crash",
            self.version,
            self.meta.display(),
            self.cause
        )
    }
}

impl std::error::Error for Unsynced {}

/// [`Archive::delete_board`]'s error when the marker is in place but
/// syncing its directory failed: the board is deleted unless a crash
/// loses the marker.
#[derive(Debug)]
pub struct UnsyncedDelete {
    pub version: u64,
    pub cause: String,
}

impl std::fmt::Display for UnsyncedDelete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the deletion was written but syncing its directory failed ({}), so the board \
             may reappear after a crash",
            self.cause
        )
    }
}

impl std::error::Error for UnsyncedDelete {}

impl Archive {
    /// Open the state dir at `path` (created 0700, parents too, if missing),
    /// lock it, and load what it holds. The path gets the same checks as a
    /// socket directory: no symlinks or `..`, every ancestor root's or ours
    /// and not writable by others (unless sticky), the dir itself ours and
    /// private. A second process on the same dir gets an error naming it.
    /// An existing directory must be empty or a scry archive.
    pub fn open(path: &Path) -> anyhow::Result<(Archive, Loaded)> {
        let root = std::path::absolute(path)
            .with_context(|| format!("cannot resolve state dir {}", path.display()))?;
        let pinned = socket::open_private_dir(&root, "state dir", CreateMissing::All)?;
        let dir = open_dir_at(&pinned, ".")
            .with_context(|| format!("cannot open state dir {}", root.display()))?;
        drop(pinned);

        // Refuse a foreign directory before creating anything in it. The
        // lock file and a partial `format` (a first start that died before
        // its rename) are ours, not foreign: a racing first start must reach
        // the lock and get the clear "is using" error.
        let format_path = root.join(FORMAT_FILE);
        let partial_format = format!("{TMP_PREFIX}{FORMAT_FILE}");
        if read_at(&dir, FORMAT_FILE, &format_path)?.is_none() {
            // A name that isn't UTF-8 is never ours: foreign too.
            let (names, odd) = list_names(&dir, &root)?;
            let foreign: Vec<_> = names
                .into_iter()
                .filter(|n| n != LOCK_FILE && *n != partial_format)
                .chain(odd)
                .collect();
            if !foreign.is_empty() {
                bail!(
                    "state dir {} is not empty and is not a scry archive (it has no {FORMAT_FILE} \
                     file; it has {}). Use a new or empty directory for --state-dir.",
                    root.display(),
                    foreign.join(", ")
                );
            }
        }
        let lock_path = root.join(LOCK_FILE);
        let lock =
            socket::lock_file_at(&dir, OsStr::new(LOCK_FILE), &lock_path, "state dir", || {
                format!(
                    "another scry-mcp process is using the state dir {} (its lock {} is held). \
                     Stop it, or give this one a different --state-dir.",
                    root.display(),
                    lock_path.display()
                )
            })?;
        // Under the lock, look again: another process may have set it up
        // between our check and our lock.
        match read_at(&dir, FORMAT_FILE, &format_path)? {
            Some(bytes) if bytes == FORMAT.as_bytes() => {}
            Some(bytes) => bail!(
                "state dir {} holds an archive in a format this scry doesn't know ({}: {:?}); \
                 refusing to touch it",
                root.display(),
                format_path.display(),
                String::from_utf8_lossy(&bytes)
            ),
            None => {
                if list_dir(&dir, &root)?.contains(&partial_format) {
                    remove_partial(&dir, &partial_format, &root)?;
                }
                write_atomic(&dir, FORMAT_FILE, FORMAT.as_bytes(), &format_path)?;
                fsync_dir(&dir, &root)?;
                tracing::info!("created a new archive in {}", root.display());
            }
        }
        // Leftovers at the top level are partial writes too.
        for name in list_dir(&dir, &root)? {
            if name.starts_with(TMP_PREFIX) {
                remove_partial(&dir, &name, &root)?;
            }
        }
        let archive = Archive {
            root,
            dir,
            versions: Mutex::new(HashMap::new()),
            unsynced: Mutex::default(),
            _lock: lock,
            #[cfg(test)]
            hold: Mutex::new(None),
        };
        let (boards, deleted) = archive.load_boards()?;
        let notebooks = archive.load_notebooks()?;
        Ok((
            archive,
            Loaded {
                boards,
                notebooks,
                deleted,
            },
        ))
    }

    /// Tests only: the first write to reach `at` does what the hold says.
    #[cfg(test)]
    fn hold(&self, at: ArchiveHold) -> anyhow::Result<()> {
        let held = {
            let mut hold = self.hold.lock().unwrap();
            match &*hold {
                Some((point, _)) if *point == at => hold.take().map(|(_, held)| held),
                _ => None,
            }
        };
        match held {
            Some(Held::Gate(gate)) => gate.pass(),
            Some(Held::Panic) => panic!("test hold: the archive writer panics at {at:?}"),
            Some(Held::Fail) => bail!("test hold: an I/O error at {at:?}"),
            None => {}
        }
        Ok(())
    }

    /// The state dir.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where notebook `name`'s cell log is (or will be).
    pub fn cell_log_path(&self, notebook: &str) -> PathBuf {
        self.root
            .join(NOTEBOOKS_DIR)
            .join(encode_name(notebook))
            .join(CELL_LOG)
    }

    /// Where notebook `name`'s display outputs are (or will be).
    pub fn outputs_dir_path(&self, notebook: &str) -> PathBuf {
        self.root
            .join(NOTEBOOKS_DIR)
            .join(encode_name(notebook))
            .join(OUTPUTS_DIR)
    }

    /// Durably save display output files for `notebook`, named by the
    /// caller (`<cell>-<k>.<ext>`; never reused, since cell numbers only
    /// grow). Returns their paths. All of them are durable before this
    /// returns, so a cell entry written afterwards never points at a file
    /// that isn't there.
    pub fn save_outputs(
        &self,
        notebook: &str,
        files: &[(String, &[u8])],
    ) -> anyhow::Result<Vec<PathBuf>> {
        let enc = encode_name(notebook);
        let notebooks_path = self.root.join(NOTEBOOKS_DIR);
        let nb_path = notebooks_path.join(&enc);
        let out_path = nb_path.join(OUTPUTS_DIR);
        let notebooks = ensure_dir_at(&self.dir, NOTEBOOKS_DIR, &notebooks_path)?;
        let nb = ensure_dir_at(&notebooks, &enc, &nb_path)?;
        let dir = ensure_dir_at(&nb, OUTPUTS_DIR, &out_path)?;
        let mut paths = Vec::with_capacity(files.len());
        let saved = |paths: &Vec<PathBuf>| {
            format!(
                "{} of {} output file(s) were written to {} before this",
                paths.len(),
                files.len(),
                out_path.display()
            )
        };
        for (name, bytes) in files {
            if name.is_empty() || name.contains('/') || name.starts_with('.') {
                bail!(
                    "refusing to save an output named {name:?}; {}",
                    saved(&paths)
                );
            }
            let path = out_path.join(name);
            // Archived bytes are never replaced. A cell number is reused
            // only after a lost cell log entry (see docs/archive.md).
            if path.symlink_metadata().is_ok() {
                bail!(
                    "refusing to replace archived output {} (was this cell number used \
                     before?); {}",
                    path.display(),
                    saved(&paths)
                );
            }
            write_atomic(&dir, name, bytes, &path).with_context(|| saved(&paths))?;
            paths.push(path);
        }
        fsync_dir(&dir, &out_path)?;
        Ok(paths)
    }

    /// Where version `version` of board `board` keeps its `ext` file.
    pub fn version_path(&self, board: &str, version: u64, ext: &str) -> PathBuf {
        self.board_dir_path(board).join(version_file(version, ext))
    }

    /// Where board `name`'s versions are (or will be).
    pub fn board_dir_path(&self, board: &str) -> PathBuf {
        self.root.join(BOARDS_DIR).join(encode_name(board))
    }

    /// Durably save a new version of a board; returns its number and paths.
    /// The SVG and PNG are durable before the metadata that commits them is
    /// written.
    pub fn save_board_version(&self, v: &NewVersion<'_>) -> anyhow::Result<SavedVersion> {
        let board = v.board;
        let enc = encode_name(board);
        let boards_path = self.root.join(BOARDS_DIR);
        let board_path = boards_path.join(&enc);
        let boards = ensure_dir_at(&self.dir, BOARDS_DIR, &boards_path)?;
        let dir = ensure_dir_at(&boards, &enc, &board_path)?;
        // Reserve the number first: a failed write leaves files we must
        // never overwrite or mistake for this version.
        let version = {
            let mut versions = self.versions.lock().unwrap();
            let v = versions.entry(enc.clone()).or_insert(0);
            *v = v.checked_add(1).with_context(|| {
                format!(
                    "board {:?} has no version number left after {v}; look for a stray file in {}",
                    board,
                    board_path.display()
                )
            })?;
            *v
        };
        #[cfg(test)]
        self.hold(ArchiveHold::SaveVersion)?;
        let (svg_name, png_name, meta_name) = (
            version_file(version, "svg"),
            version_file(version, "png"),
            version_file(version, "json"),
        );
        let saved = SavedVersion {
            version,
            svg: board_path.join(&svg_name),
            png: board_path.join(&png_name),
            meta: board_path.join(&meta_name),
        };
        write_atomic(&dir, &svg_name, v.svg.as_bytes(), &saved.svg)?;
        write_atomic(&dir, &png_name, v.png, &saved.png)?;
        fsync_dir(&dir, &board_path)?;
        let meta = VersionMeta {
            board: v.board.to_string(),
            version,
            width: v.width,
            height: v.height,
            alt: v.alt.to_string(),
            board_created_at: v.board_created_at,
            published_at: v.published_at,
            notebook: v.notebook.to_string(),
            cell: v.cell,
        };
        let mut json = serde_json::to_vec_pretty(&meta).expect("version metadata serializes");
        json.push(b'\n');
        write_atomic(&dir, &meta_name, &json, &saved.meta)?;
        // The version is committed (its metadata is in place); only its
        // durability is in question if this fails.
        let synced = Ok(());
        #[cfg(test)]
        let synced = synced.and_then(|()| self.hold(ArchiveHold::CommitSync));
        if let Err(e) = synced.and_then(|()| fsync_dir(&dir, &board_path)) {
            self.unsynced.lock().unwrap().insert(enc, version);
            return Err(Unsynced {
                version,
                meta: saved.meta.clone(),
                cause: format!("{e:#}"),
            }
            .into());
        }
        Ok(saved)
    }

    /// The last version of `board` that was committed here but not synced
    /// ([`Unsynced`]), if any: a restart may show it.
    pub fn unsynced_version(&self, board: &str) -> Option<u64> {
        let unsynced = self.unsynced.lock().unwrap();
        unsynced.get(&encode_name(board)).copied()
    }

    /// Durably mark board `board` deleted. Its versions stay on disk.
    /// Returns the highest version number the marker covers.
    pub fn delete_board(&self, board: &str) -> anyhow::Result<u64> {
        let enc = encode_name(board);
        let boards_path = self.root.join(BOARDS_DIR);
        let board_path = boards_path.join(&enc);
        let boards = ensure_dir_at(&self.dir, BOARDS_DIR, &boards_path)?;
        let dir = ensure_dir_at(&boards, &enc, &board_path)?;
        // Every number reserved, committed or not: a version that is on
        // disk but was never published must not bring the board back.
        let version = *self.versions.lock().unwrap().entry(enc).or_insert(0);
        let mut json = serde_json::to_vec(&DeletionMarker {
            board: board.to_string(),
            version,
            deleted_at: Utc::now(),
        })
        .expect("deletion markers serialize");
        json.push(b'\n');
        write_atomic(&dir, DELETED_FILE, &json, &board_path.join(DELETED_FILE))?;
        if let Err(e) = fsync_dir(&dir, &board_path) {
            return Err(UnsyncedDelete {
                version,
                cause: format!("{e:#}"),
            }
            .into());
        }
        Ok(version)
    }

    /// Durably append `entry` to its notebook's cell log: one `write` of one
    /// line on an `O_APPEND` descriptor, then `fdatasync`. If either fails,
    /// the log is truncated back to where it was. Returns the log's path.
    pub fn append_cell(&self, entry: &CellEntry) -> anyhow::Result<PathBuf> {
        let enc = encode_name(&entry.notebook);
        let notebooks_path = self.root.join(NOTEBOOKS_DIR);
        let nb_path = notebooks_path.join(&enc);
        let log_path = nb_path.join(CELL_LOG);
        let notebooks = ensure_dir_at(&self.dir, NOTEBOOKS_DIR, &notebooks_path)?;
        let dir = ensure_dir_at(&notebooks, &enc, &nb_path)?;
        let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match rustix::fs::openat(&dir, CELL_LOG, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => {
                let fd = rustix::fs::openat(
                    &dir,
                    CELL_LOG,
                    flags | OFlags::CREATE | OFlags::EXCL,
                    Mode::from_raw_mode(0o600),
                )
                .with_context(|| format!("cannot create {}", log_path.display()))?;
                // The new name is durable before any entry is written to
                // it, whatever happens to this append.
                fsync_dir(&dir, &nb_path)?;
                fd
            }
            Err(e) => return Err(e).with_context(|| format!("cannot open {}", log_path.display())),
        };
        let st = rustix::fs::fstat(&fd)
            .with_context(|| format!("cannot stat {}", log_path.display()))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            bail!("{} is not a regular file", log_path.display());
        }
        let before = st.st_size as u64;
        let mut line = serde_json::to_vec(entry).expect("cell entries serialize");
        line.push(b'\n');
        let mut file = File::from(fd);
        #[cfg(test)]
        self.hold(ArchiveHold::AppendCell)?;
        if let Err(e) = file.write_all(&line).and_then(|()| file.sync_data()) {
            // Don't leave a partial line for the next entry to run into.
            let undo = rustix::fs::ftruncate(&file, before).and_then(|()| rustix::fs::fsync(&file));
            return Err(e).with_context(|| {
                format!(
                    "cannot append cell {} to {}{}",
                    entry.id,
                    log_path.display(),
                    match undo {
                        Ok(()) => String::new(),
                        Err(u) => format!(
                            " (and truncating the partial line away failed too: {u}; the \
                             next start will set it aside)"
                        ),
                    }
                )
            });
        }
        Ok(log_path)
    }

    /// Every live board, and each deleted one's last version.
    fn load_boards(&self) -> anyhow::Result<(Vec<Board>, HashMap<String, u64>)> {
        let boards_path = self.root.join(BOARDS_DIR);
        let boards_dir = ensure_dir_at(&self.dir, BOARDS_DIR, &boards_path)?;
        let mut boards = Vec::new();
        let mut deleted = HashMap::new();
        let mut versions = self.versions.lock().unwrap();
        for enc in list_dir(&boards_dir, &boards_path)? {
            let board_path = boards_path.join(&enc);
            let dir = open_dir_at(&boards_dir, &enc).with_context(|| {
                format!(
                    "cannot open {} (entries in {} must be directories)",
                    board_path.display(),
                    boards_path.display()
                )
            })?;
            // version -> extensions present
            let mut files: BTreeMap<u64, Vec<String>> = BTreeMap::new();
            for name in list_dir(&dir, &board_path)? {
                if name.starts_with(TMP_PREFIX) {
                    remove_partial(&dir, &name, &board_path)?;
                    continue;
                }
                if name == DELETED_FILE {
                    continue;
                }
                match parse_version_file(&name) {
                    Some((n, ext)) => files.entry(n).or_default().push(ext.to_string()),
                    None => tracing::warn!(
                        "ignoring {}: not a file scry writes",
                        board_path.join(&name).display()
                    ),
                }
            }
            let max_file = files.keys().next_back().copied().unwrap_or(0);
            let marker = read_marker(&dir, &enc, &board_path)?;
            let marked = marker.as_ref().map_or(0, |m| m.version);
            versions.insert(enc.clone(), max_file.max(marked));
            let board = load_board(&dir, &enc, &board_path, &files)?;
            match (marker, board) {
                // A newer version is a rewrite: the marker is history.
                (Some(m), Some(board)) if board.version > m.version => boards.push(board),
                (Some(m), _) => {
                    deleted.insert(m.board, m.version);
                }
                (None, Some(board)) => boards.push(board),
                (None, None) => {}
            }
        }
        boards.sort_by_key(|b| b.created_at);
        Ok((boards, deleted))
    }

    fn load_notebooks(&self) -> anyhow::Result<HashMap<String, NotebookHistory>> {
        let notebooks_path = self.root.join(NOTEBOOKS_DIR);
        let notebooks_dir = ensure_dir_at(&self.dir, NOTEBOOKS_DIR, &notebooks_path)?;
        let mut out = HashMap::new();
        for enc in list_dir(&notebooks_dir, &notebooks_path)? {
            let nb_path = notebooks_path.join(&enc);
            let dir = open_dir_at(&notebooks_dir, &enc).with_context(|| {
                format!(
                    "cannot open {} (entries in {} must be directories)",
                    nb_path.display(),
                    notebooks_path.display()
                )
            })?;
            for name in list_dir(&dir, &nb_path)? {
                if name.starts_with(TMP_PREFIX) {
                    remove_partial(&dir, &name, &nb_path)?;
                }
            }
            let out_path = nb_path.join(OUTPUTS_DIR);
            match open_dir_at(&dir, OUTPUTS_DIR) {
                Ok(out) => {
                    for name in list_dir(&out, &out_path)? {
                        if name.starts_with(TMP_PREFIX) {
                            remove_partial(&out, &name, &out_path)?;
                        }
                    }
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot open {}", out_path.display()));
                }
            }
            if let Some((name, history)) = scan_cell_log(&dir, &enc, &nb_path)? {
                out.insert(name, history);
            }
        }
        Ok(out)
    }
}

/// A leftover temporary file is a write that never completed (it was never
/// renamed into place): remove it, loudly.
fn remove_partial(dir: &OwnedFd, name: &str, dir_path: &Path) -> anyhow::Result<()> {
    let path = dir_path.join(name);
    tracing::warn!(
        "removing {}: an incomplete write from an earlier run",
        path.display()
    );
    rustix::fs::unlinkat(dir, name, AtFlags::empty())
        .with_context(|| format!("cannot remove {}", path.display()))
}

/// A version read back: its metadata, SVG and PNG.
type LoadedVersion = (VersionMeta, Arc<str>, Arc<[u8]>);

/// Which file of a board version to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionPart {
    Svg,
    Png,
}

impl VersionPart {
    fn ext(self) -> &'static str {
        match self {
            VersionPart::Svg => "svg",
            VersionPart::Png => "png",
        }
    }
}

/// A read-only view of the archive's board versions, for the gallery's
/// permalinks. It finds a version by board name (through [`encode_name`],
/// so no path is ever built from the name) and number, reads only
/// committed versions (with metadata that matches), opens everything
/// relative to the state dir's descriptor without following symlinks, and
/// can't write. Its reads are blocking: call them from `spawn_blocking`.
#[derive(Clone)]
pub struct ArchiveReader {
    root: PathBuf,
    dir: Arc<OwnedFd>,
}

impl std::fmt::Debug for ArchiveReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveReader")
            .field("root", &self.root)
            .finish()
    }
}

impl Archive {
    /// A read-only view of this archive's board versions. It has its own
    /// descriptor for the state dir and none of the archive's write paths.
    pub fn reader(&self) -> anyhow::Result<ArchiveReader> {
        let dir = open_dir_at(&self.dir, ".")
            .with_context(|| format!("cannot open state dir {}", self.root.display()))?;
        Ok(ArchiveReader {
            root: self.root.clone(),
            dir: Arc::new(dir),
        })
    }
}

impl ArchiveReader {
    /// Board `board`'s directory, if it has one.
    fn board_dir(&self, board: &str) -> anyhow::Result<Option<(OwnedFd, String, PathBuf)>> {
        let boards_path = self.root.join(BOARDS_DIR);
        let boards = match open_dir_at(&self.dir, BOARDS_DIR) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot open {}", boards_path.display()));
            }
        };
        let enc = encode_name(board);
        let board_path = boards_path.join(&enc);
        match open_dir_at(&boards, &enc) {
            Ok(fd) => Ok(Some((fd, enc, board_path))),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(e).with_context(|| {
                format!(
                    "cannot open {} (it must be a directory, not a symlink)",
                    board_path.display()
                )
            }),
        }
    }

    /// The metadata of version `version` of board `board`, if that version
    /// is committed. An error means the archive holds something scry didn't
    /// write there (metadata for another board, a symlink, ...).
    pub fn meta(&self, board: &str, version: u64) -> anyhow::Result<Option<VersionMeta>> {
        if version == 0 {
            return Ok(None);
        }
        let Some((dir, enc, board_path)) = self.board_dir(board)? else {
            return Ok(None);
        };
        read_meta(&dir, &enc, &board_path, version)
    }

    /// The code of cell `cell` of `notebook`, which published version
    /// `version` of the board of that name; `Ok(Err(why))` if the log
    /// doesn't have it.
    pub fn cell_code(
        &self,
        notebook: &str,
        cell: u64,
        version: u64,
    ) -> anyhow::Result<Result<String, String>> {
        /// The fields of a [`CellEntry`] needed here.
        #[derive(Deserialize)]
        struct Line {
            cell: u64,
            code: String,
            board_version: Option<BoardRef>,
        }
        let enc = encode_name(notebook);
        let log_path = self.root.join(NOTEBOOKS_DIR).join(&enc).join(CELL_LOG);
        let missing = || {
            Ok(Err(format!(
                "there is no cell log at {}",
                log_path.display()
            )))
        };
        let open = open_dir_at(&self.dir, NOTEBOOKS_DIR)
            .and_then(|notebooks| open_dir_at(&notebooks, &enc))
            .and_then(|dir| {
                rustix::fs::openat(
                    &dir,
                    CELL_LOG,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
            });
        let file = match open {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return missing(),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot open {}", log_path.display()));
            }
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            reader
                .read_until(b'\n', &mut line)
                .with_context(|| format!("cannot read {}", log_path.display()))?;
            // The end, or a line another call is still appending.
            if line.last() != Some(&b'\n') {
                break;
            }
            let entry: Line = serde_json::from_slice(&line)
                .with_context(|| format!("bad line in {}", log_path.display()))?;
            // A number can be given out again after a lost entry, so the
            // cell must also say it published this version.
            if entry.cell == cell
                && entry
                    .board_version
                    .is_some_and(|b| b.board == notebook && b.version == version)
            {
                return Ok(Ok(entry.code));
            }
        }
        Ok(Err(format!(
            "the cell log {} has no entry for cell {notebook}#{cell} publishing this version",
            log_path.display()
        )))
    }

    /// A committed version's metadata and one of its files; `None` if the
    /// version isn't committed or the file is gone (pruned by hand).
    pub fn read(
        &self,
        board: &str,
        version: u64,
        part: VersionPart,
    ) -> anyhow::Result<Option<(VersionMeta, Vec<u8>)>> {
        if version == 0 {
            return Ok(None);
        }
        let Some((dir, enc, board_path)) = self.board_dir(board)? else {
            return Ok(None);
        };
        let Some(meta) = read_meta(&dir, &enc, &board_path, version)? else {
            return Ok(None);
        };
        let name = version_file(version, part.ext());
        Ok(read_at(&dir, &name, &board_path.join(&name))?.map(|bytes| (meta, bytes)))
    }
}

/// A board's deletion marker, if it has one.
fn read_marker(
    dir: &OwnedFd,
    enc: &str,
    board_path: &Path,
) -> anyhow::Result<Option<DeletionMarker>> {
    let path = board_path.join(DELETED_FILE);
    let Some(bytes) = read_at(dir, DELETED_FILE, &path)? else {
        return Ok(None);
    };
    let marker: DeletionMarker = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "{} is not a valid deletion marker; refusing to guess. Fix or remove it.",
            path.display()
        )
    })?;
    if encode_name(&marker.board) != enc {
        bail!(
            "{} names board {:?}, which belongs in {}, not {enc}",
            path.display(),
            marker.board,
            encode_name(&marker.board)
        );
    }
    Ok(Some(marker))
}

/// A version's metadata, checked against its directory (`enc`) and number;
/// `None` if it has none (not committed, or not there).
fn read_meta(
    dir: &OwnedFd,
    enc: &str,
    board_path: &Path,
    version: u64,
) -> anyhow::Result<Option<VersionMeta>> {
    let meta_name = version_file(version, "json");
    let meta_path = board_path.join(&meta_name);
    let Some(meta) = read_at(dir, &meta_name, &meta_path)? else {
        return Ok(None);
    };
    // Written atomically: if it doesn't parse, something other than scry
    // changed it.
    let meta: VersionMeta = serde_json::from_slice(&meta).with_context(|| {
        format!(
            "{} is not valid board version metadata; refusing to guess. Fix or remove it.",
            meta_path.display()
        )
    })?;
    if meta.version != version {
        bail!(
            "{} says it is version {}; refusing to guess which is right",
            meta_path.display(),
            meta.version
        );
    }
    if encode_name(&meta.board) != enc {
        bail!(
            "{} names board {:?}, which belongs in {}, not {}; refusing to load two \
             directories for one board",
            meta_path.display(),
            meta.board,
            encode_name(&meta.board),
            enc
        );
    }
    Ok(Some(meta))
}

/// A complete version: its metadata (checked against the directory and file
/// names) and data.
fn read_version(
    dir: &OwnedFd,
    enc: &str,
    board_path: &Path,
    version: u64,
) -> anyhow::Result<Option<LoadedVersion>> {
    let Some(meta) = read_meta(dir, enc, board_path, version)? else {
        return Ok(None);
    };
    let meta_path = board_path.join(version_file(version, "json"));
    let svg_name = version_file(version, "svg");
    let png_name = version_file(version, "png");
    let svg = read_at(dir, &svg_name, &board_path.join(&svg_name))?;
    let png = read_at(dir, &png_name, &board_path.join(&png_name))?;
    let (Some(svg), Some(png)) = (svg, png) else {
        tracing::warn!(
            "skipping {}: its SVG or PNG is missing (pruned by hand?)",
            meta_path.display()
        );
        return Ok(None);
    };
    let svg = String::from_utf8(svg)
        .with_context(|| format!("{} is not UTF-8", board_path.join(&svg_name).display()))?;
    Ok(Some((meta, Arc::from(svg), Arc::from(png))))
}

fn load_board(
    dir: &OwnedFd,
    enc: &str,
    board_path: &Path,
    files: &BTreeMap<u64, Vec<String>>,
) -> anyhow::Result<Option<Board>> {
    let mut found = Vec::new();
    for (&version, exts) in files.iter().rev() {
        if !exts.iter().any(|e| e == "json") {
            tracing::warn!(
                "{}: version {version} has no metadata (an interrupted write); not loading it",
                board_path.display()
            );
            continue;
        }
        if let Some(v) = read_version(dir, enc, board_path, version)? {
            found.push(v);
            if found.len() > MEMORY_HISTORY {
                break;
            }
        }
    }
    let mut found = found.into_iter();
    let Some((mut latest, svg, png)) = found.next() else {
        return Ok(None);
    };
    latest.take_image_size(&png);
    let mut history: Vec<Snapshot> = found
        .map(|(meta, svg, png)| Snapshot {
            svg,
            png,
            alt: meta.alt,
            timestamp: meta.published_at,
            version: meta.version,
            source: None,
        })
        .collect();
    history.reverse();
    Ok(Some(Board {
        name: latest.board,
        width: latest.width,
        height: latest.height,
        svg,
        png,
        alt: latest.alt,
        created_at: latest.board_created_at,
        updated_at: latest.published_at,
        version: latest.version,
        source: None,
        history,
    }))
}

/// Read a cell log: every complete line must be a cell entry for the same
/// notebook (the one `enc` encodes), numbered in increasing order. A torn
/// last line (no newline: a crash mid-append) is completed if it is a whole
/// entry, and otherwise moved aside to `cells.jsonl.torn-<offset>` and
/// truncated away, with an error logged either way.
fn scan_cell_log(
    dir: &OwnedFd,
    enc: &str,
    nb_path: &Path,
) -> anyhow::Result<Option<(String, NotebookHistory)>> {
    let log_path = nb_path.join(CELL_LOG);
    let fd = match rustix::fs::openat(
        dir,
        CELL_LOG,
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot open {}", log_path.display())),
    };
    let st =
        rustix::fs::fstat(&fd).with_context(|| format!("cannot stat {}", log_path.display()))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        bail!("{} is not a regular file", log_path.display());
    }
    let mut file = File::from(fd);
    let mut reader = BufReader::new(&mut file);
    let mut history = NotebookHistory::default();
    let mut name: Option<String> = None;
    let mut offset: u64 = 0;
    let mut line_no = 0u64;
    let mut line = Vec::new();
    let mut torn: Option<Vec<u8>> = None;
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .with_context(|| format!("cannot read {}", log_path.display()))?;
        if n == 0 {
            break;
        }
        line_no += 1;
        if line.last() != Some(&b'\n') {
            torn = Some(std::mem::take(&mut line));
            break;
        }
        let entry =
            parse_entry(&line[..line.len() - 1], enc, &mut name, &history).with_context(|| {
                format!(
                    "{} line {line_no} (byte {offset}): scry won't append to a log it can't \
                     read. Fix or move the file, then start scry again",
                    log_path.display()
                )
            })?;
        history.cells += 1;
        history.last_cell = entry;
        offset += n as u64;
    }
    drop(reader);
    if let Some(tail) = torn {
        let mut tail_name = name.clone();
        match parse_entry(&tail, enc, &mut tail_name, &history) {
            Ok(cell) => {
                // A whole entry whose newline didn't make it: complete it.
                tracing::error!(
                    "{} ended without a newline after cell {cell} (a crash mid-append); \
                     completing the line",
                    log_path.display()
                );
                file.seek(SeekFrom::End(0))
                    .and_then(|_| file.write_all(b"\n"))
                    .and_then(|()| file.sync_data())
                    .with_context(|| format!("cannot repair {}", log_path.display()))?;
                name = tail_name;
                history.cells += 1;
                history.last_cell = cell;
            }
            Err(why) => {
                // Unique, so an earlier set-aside fragment is never replaced.
                let stamp = Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
                let aside = format!("{CELL_LOG}.torn-{offset}-{stamp}");
                let aside_path = nb_path.join(&aside);
                tracing::error!(
                    "{} ends with a torn line at byte {offset} ({} bytes, {why:#}): a crash \
                     mid-append. Moving it to {} and truncating the log there; the {} entries \
                     before it are intact.",
                    log_path.display(),
                    tail.len(),
                    aside_path.display(),
                    history.cells
                );
                write_atomic(dir, &aside, &tail, &aside_path)?;
                fsync_dir(dir, nb_path)?;
                rustix::fs::ftruncate(&file, offset)
                    .and_then(|()| rustix::fs::fsync(&file))
                    .with_context(|| format!("cannot truncate {}", log_path.display()))?;
            }
        }
    }
    Ok(name.map(|n| (n, history)))
}

/// Parse and check one log line; returns its cell number.
fn parse_entry(
    line: &[u8],
    enc: &str,
    name: &mut Option<String>,
    history: &NotebookHistory,
) -> anyhow::Result<u64> {
    let entry: CellEntry = serde_json::from_slice(line).context("not a valid cell entry")?;
    if encode_name(&entry.notebook) != enc {
        bail!(
            "the entry is for notebook {:?}, whose log belongs in {}",
            entry.notebook,
            encode_name(&entry.notebook)
        );
    }
    if let Some(n) = name
        && *n != entry.notebook
    {
        bail!(
            "the entry is for notebook {:?}, earlier ones for {n:?}",
            entry.notebook
        );
    }
    if entry.cell <= history.last_cell {
        bail!(
            "cell {} comes after cell {}; cell numbers must increase",
            entry.cell,
            history.last_cell
        );
    }
    *name = Some(entry.notebook);
    Ok(entry.cell)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn default_state_dir_uses_xdg_state_home_and_a_path_hash() {
        let a = default_state_dir(
            Some(OsStr::new("/st")),
            Some(OsStr::new("/home/u")),
            Path::new("/run/user/1/scry/mcp.sock"),
        )
        .unwrap();
        let name = a.file_name().unwrap().to_str().unwrap();
        assert_eq!(a.parent().unwrap(), Path::new("/st/scry"));
        assert!(name.starts_with("mcp-"), "{name}");
        assert_eq!(name.len(), "mcp-".len() + 8, "{name}");
        assert!(name[4..].bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
        // Same stem, other directory: another archive.
        let b = default_state_dir(
            Some(OsStr::new("/st")),
            None,
            Path::new("/run/user/1/other/mcp.sock"),
        )
        .unwrap();
        assert_ne!(a, b);
        assert!(b.file_name().unwrap().to_str().unwrap().starts_with("mcp-"));
    }

    #[test]
    fn default_state_dir_falls_back_to_home_per_xdg_and_errors_without_it() {
        for unset in [None, Some(OsStr::new(""))] {
            let d = default_state_dir(
                unset,
                Some(OsStr::new("/home/u")),
                Path::new("/r/team.sock"),
            )
            .unwrap();
            assert!(
                d.starts_with("/home/u/.local/state/scry/"),
                "{}",
                d.display()
            );
            assert!(
                d.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("team-"),
                "{}",
                d.display()
            );
            let err = default_state_dir(unset, None, Path::new("/r/team.sock"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("--state-dir"), "{err}");
            let err = default_state_dir(unset, Some(OsStr::new("")), Path::new("/r/t.sock"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("HOME"), "{err}");
        }
        let err = default_state_dir(Some(OsStr::new("rel")), None, Path::new("/r/t.sock"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("relative"), "{err}");
    }

    fn decode(enc: &str) -> String {
        let b = enc.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' {
                out.push(u8::from_str_radix(&enc[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn names_that_used_to_collide_stay_distinct() {
        // The old sanitize_filename mapped all of these to "a_b".
        let names = [
            "a b", "a_b", "a?b", "a@b", "a%5Fb", "a%b", "a~b", "a\u{e9}b",
        ];
        let encoded: Vec<_> = names.iter().map(|n| encode_name(n)).collect();
        let mut unique = encoded.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "{encoded:?}");
        for (n, e) in names.iter().zip(&encoded) {
            assert_eq!(&decode(e), n, "round trip of {n:?} via {e}");
            assert!(
                e.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"%_.-".contains(&b)),
                "{e}"
            );
        }
    }

    #[test]
    fn weird_names_round_trip_and_are_safe_path_components() {
        for n in [
            "hello",
            "my-board_1.0",
            "x.",
            "a..b",
            "spaces in it",
            "日本語のボード",
            "emoji 🎨",
            "back\\slash",
            "tab\there",
            "%41",
        ] {
            let e = encode_name(n);
            assert_eq!(decode(&e), n, "{e}");
            assert!(!e.starts_with('.'), "{e}");
            assert!(!e.contains('/'), "{e}");
            assert!(e.len() <= 255, "{e}");
        }
        // A leading dot is encoded: no hidden files, no "." or "..".
        assert_eq!(encode_name(".x"), "%2Ex");
        assert_eq!(encode_name("x.y"), "x.y");
    }

    #[test]
    fn long_names_get_a_hash_and_stay_distinct() {
        let a = "界".repeat(42); // 126 bytes, 378 encoded
        let b = format!("{}x", "界".repeat(42));
        let (ea, eb) = (encode_name(&a), encode_name(&b));
        assert_ne!(ea, eb);
        for e in [&ea, &eb] {
            assert!(e.len() <= MAX_ENCODED, "{e}");
            let (prefix, hash) = e.split_once('~').expect("long form has ~");
            assert_eq!(hash.len(), 32);
            assert!(prefix.len() <= CUT_ENCODED);
            // Never cut inside a %XX.
            for (i, _) in prefix.match_indices('%') {
                assert!(i + 3 <= prefix.len(), "cut inside %XX: {prefix}");
            }
        }
        // A short name can't produce the long form.
        assert!(!encode_name("a~b").contains('~'));
    }

    /// Wrapping round would overwrite version 1.
    #[test]
    fn version_numbers_run_out_instead_of_wrapping() {
        let tmp = tempfile::tempdir().unwrap();
        let (archive, _) = Archive::open(&tmp.path().join("state")).unwrap();
        archive
            .versions
            .lock()
            .unwrap()
            .insert("b".into(), u64::MAX);
        let err = archive
            .save_board_version(&NewVersion {
                board: "b",
                svg: "<svg/>",
                png: b"png",
                alt: "",
                width: 1,
                height: 1,
                board_created_at: Utc::now(),
                published_at: Utc::now(),
                notebook: "b",
                cell: 1,
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("no version number"), "{err:#}");
        assert_eq!(archive.versions.lock().unwrap()["b"], u64::MAX);
    }

    #[test]
    fn version_file_names() {
        assert_eq!(version_file(7, "svg"), "v000007.svg");
        assert_eq!(parse_version_file("v000007.svg"), Some((7, "svg")));
        assert_eq!(
            parse_version_file("v1234567.json"),
            Some((1_234_567, "json"))
        );
        assert_eq!(parse_version_file("vx.svg"), None);
        assert_eq!(parse_version_file("v.svg"), None);
        assert_eq!(parse_version_file("notes.txt"), None);
    }

    #[test]
    fn statuses_follow_the_executor() {
        use crate::exec::InterruptCause;
        use std::time::Duration;
        let killed = |delivered| Outcome::Killed {
            cause: InterruptCause::Request,
            grace: Duration::from_secs(1),
            delivered,
        };
        assert_eq!(CellStatus::of(&Outcome::Ok), CellStatus::Ok);
        assert_eq!(
            CellStatus::of(&Outcome::Error {
                traceback: "x".into()
            }),
            CellStatus::Error
        );
        assert_eq!(CellStatus::of(&killed(true)), CellStatus::Killed);
        assert_eq!(CellStatus::of(&killed(false)), CellStatus::NotDelivered);
        assert_eq!(
            CellStatus::of(&Outcome::Crashed { status: "x".into() }),
            CellStatus::Crashed
        );
        assert_eq!(
            serde_json::to_value(CellStatus::NotDelivered).unwrap(),
            "not_delivered"
        );
    }
}
