//! The tools that look after boards without running anything:
//! `whiteboard_view`, `whiteboard_list` and `whiteboard_delete`.
//!
//! View and list only read (the board store, and the archive off the async
//! threads), so they never wait behind a running cell and never start a
//! worker. Delete changes a board, so it takes the notebook's lease, and
//! the marker write and the in-memory removal happen in a task of their
//! own: a dropped call can't leave the two disagreeing.

use super::report::error_result;
use super::{BoardOpGuard, HookPoint, ScryServer, archive_write};
use crate::archive::{ArchiveReader, UnsyncedDelete, VersionPart};
use crate::board::{
    Board, BoardEvent, BoardEventType, GalleryLocation, Source, validate_board_name,
};
use crate::display::{self, Budget, Output, Usage};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ViewParams {
    /// Board name.
    pub name: String,
    /// An older version (default: latest).
    pub version: Option<u64>,
    /// Also return the Python that drew it.
    pub source: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DeleteParams {
    /// Board name.
    pub name: String,
}

/// Most board names an error lists.
const MAX_NAMES: usize = 20;
/// Longest alt text a list line carries, in bytes.
const MAX_LISTED_ALT: usize = 80;

/// A board version found in memory.
struct InMemory {
    png: Arc<[u8]>,
    alt: String,
    at: DateTime<Utc>,
    source: Option<Source>,
}

/// What `whiteboard_view` shows.
struct View {
    png: Arc<[u8]>,
    alt: String,
    at: DateTime<Utc>,
    version: u64,
    source: Option<Result<(u64, String), String>>,
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// "no board named 'x'", and what there is instead.
fn unknown_board(name: &str, boards: &HashMap<String, Board>) -> String {
    let mut names: Vec<&str> = boards.keys().map(String::as_str).collect();
    names.sort_unstable();
    let have = match names.len() {
        0 => "No boards yet.".to_string(),
        n if n > MAX_NAMES => format!(
            "Boards: {} and {} more (whiteboard_list).",
            names[..MAX_NAMES].join(", "),
            n - MAX_NAMES
        ),
        _ => format!("Boards: {}.", names.join(", ")),
    };
    format!("no board named '{name}'. {have}")
}

/// Version `version` of `name` from the archive, with the cell that drew it
/// if `want_source`. Blocking.
fn read_archived(
    reader: &ArchiveReader,
    name: &str,
    version: u64,
    want_source: bool,
) -> anyhow::Result<Option<View>> {
    let Some((mut meta, png)) = reader.read(name, version, VersionPart::Png)? else {
        return Ok(None);
    };
    meta.take_image_size(&png);
    let source = want_source.then(|| archived_source(reader, name, version));
    Ok(Some(View {
        png: png.into(),
        alt: meta.alt,
        at: meta.published_at,
        version,
        source,
    }))
}

/// The cell that drew version `version`, from its metadata and the cell
/// log; why not, if it can't be read. Blocking.
fn archived_source(
    reader: &ArchiveReader,
    name: &str,
    version: u64,
) -> Result<(u64, String), String> {
    let meta = reader
        .meta(name, version)
        .map_err(|e| format!("{e:#}"))?
        .ok_or("the archive has no metadata for this version")?;
    let code = reader
        .cell_code(&meta.notebook, meta.cell, version)
        .map_err(|e| format!("{e:#}"))??;
    Ok((meta.cell, code))
}

#[tool_router(router = board_tool_router, vis = "pub(super)")]
impl ScryServer {
    #[tool(name = "whiteboard_view")]
    async fn whiteboard_view(
        &self,
        Parameters(params): Parameters<ViewParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(self.view(params).await)
    }

    #[tool(name = "whiteboard_list")]
    async fn whiteboard_list(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(self.list().await)
    }

    #[tool(name = "whiteboard_delete")]
    async fn whiteboard_delete(
        &self,
        Parameters(params): Parameters<DeleteParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(self.delete(params.name, &context.ct).await)
    }
}

impl ScryServer {
    async fn view(&self, params: ViewParams) -> CallToolResult {
        let name = params.name;
        if let Err(msg) = validate_board_name(&name) {
            return error_result(msg);
        }
        let want_source = params.source.unwrap_or(false);
        // Copy out of the store; everything else happens without its lock.
        let (found, latest, version) = {
            let boards = self.state.boards.read().await;
            match boards.get(&name) {
                Some(b) => {
                    let version = params.version.unwrap_or(b.version);
                    let found = if version == b.version {
                        Some(InMemory {
                            png: b.png.clone(),
                            alt: b.alt.clone(),
                            at: b.updated_at,
                            source: b.source.clone(),
                        })
                    } else {
                        b.history
                            .iter()
                            .find(|s| s.version == version)
                            .map(|s| InMemory {
                                png: s.png.clone(),
                                alt: s.alt.clone(),
                                at: s.timestamp,
                                source: s.source.clone(),
                            })
                    };
                    (found, Some(b.version), version)
                }
                None => {
                    let deleted = self.state.deleted.lock().unwrap().contains_key(&name);
                    match params.version {
                        Some(v) if deleted && self.archive().is_some() => (None, None, v),
                        _ if deleted => {
                            return error_result(format!(
                                "board '{name}' was deleted. Drawing on it with \
                                 whiteboard_write brings it back.{}",
                                if self.archive().is_some() {
                                    " Its archived versions can still be viewed by number."
                                } else {
                                    ""
                                }
                            ));
                        }
                        _ => return error_result(unknown_board(&name, &boards)),
                    }
                }
            }
        };

        let archive = self.archive().cloned();
        let owned_name = name.clone();
        let shown = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let name = owned_name;
            let reader = archive.as_ref().map(|a| a.reader()).transpose()?;
            let view = match found {
                Some(m) => {
                    let source = want_source.then(|| match (&m.source, &reader) {
                        (Some(s), _) => Ok((s.cell, s.code.to_string())),
                        (None, Some(reader)) => archived_source(reader, &name, version),
                        (None, None) => Err("it was not kept".to_string()),
                    });
                    Some(View {
                        png: m.png,
                        alt: m.alt,
                        at: m.at,
                        version,
                        source,
                    })
                }
                None => match &reader {
                    Some(reader) => read_archived(reader, &name, version, want_source)?,
                    None => None,
                },
            };
            let Some(view) = view else { return Ok(None) };
            let size = display::image_dimensions(&view.png, "image/png")
                .map_err(|e| anyhow::anyhow!("cannot read the image's size: {e}"))?;
            let path = archive
                .as_ref()
                .map(|a| a.version_path(&name, view.version, "png"));
            let mut image = Output::board_png(view.png.to_vec(), size, path);
            display::fit_image(&mut image, Budget::default(), &mut Usage::default());
            Ok(Some((view, size, image)))
        })
        .await;
        let shown = match shown {
            Ok(r) => r,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => panic!("reading a board version was cancelled: {e}"),
        };
        let (view, (w, h), image) = match shown {
            Ok(Some(shown)) => shown,
            Ok(None) => {
                let have = match latest {
                    Some(latest) => format!(
                        "Its latest is version {latest}{}.",
                        if self.archive().is_some() {
                            ""
                        } else {
                            " (no archive: only the latest few earlier ones are kept)"
                        }
                    ),
                    None => "It was deleted.".to_string(),
                };
                return error_result(format!("board '{name}' has no version {version}. {have}"));
            }
            Err(e) => {
                tracing::error!(board = %name, version, "cannot show a board version: {e:#}");
                return error_result(format!(
                    "could not read version {version} of board '{name}': {e:#}"
                ));
            }
        };

        let mut text = format!(
            "Board: {name}\nVersion: {version}{}\nSize: {w}x{h}\nUpdated: {}",
            match latest {
                Some(latest) if latest != version => format!(" (latest {latest})"),
                Some(_) => String::new(),
                None => " (board deleted)".to_string(),
            },
            timestamp(view.at)
        );
        if !view.alt.is_empty() {
            text.push_str(&format!("\nAlt: {}", view.alt));
        }
        if latest == Some(version)
            && let Some(url) = self.state.board_url(&name)
        {
            text.push_str(&format!("\nGallery: {url}"));
        }
        // Only archived versions have permalinks.
        if self.archive().is_some()
            && let Some(url) = self.state.version_url(&name, version)
        {
            text.push_str(&format!("\nPermalink: {url}"));
        }
        if let Some(note) = &image.note {
            text.push_str(&format!("\nImage: {note}"));
        }
        match view.source {
            Some(Ok((cell, code))) => {
                let cut = display::truncate_text(&code, display::MAX_INLINE_TEXT);
                text.push_str(&format!("\n--- source (cell {name}#{cell}) ---\n{cut}"));
                if cut.len() < code.len() {
                    text.push_str(&match self.archive() {
                        Some(a) => format!(
                            "\n[... truncated; the whole cell is in {}]",
                            a.cell_log_path(&name).display()
                        ),
                        None => "\n[... truncated]".to_string(),
                    });
                }
            }
            Some(Err(why)) => text.push_str(&format!("\nSource not available: {why}.")),
            None => {}
        }
        let mut content = Vec::new();
        if image.inline {
            content.push(ContentBlock::image(
                BASE64.encode(image.inline_bytes()),
                "image/png",
            ));
        }
        content.push(ContentBlock::text(text));
        CallToolResult::success(content)
    }

    /// One line per board, most recently updated first.
    async fn list(&self) -> CallToolResult {
        // A unix gallery has no URL: say where once, then give paths.
        let unix = match &self.state.gallery {
            Some(GalleryLocation::Unix { socket }) => Some(format!(
                "Links are gallery paths on unix socket {}.",
                socket.display()
            )),
            _ => None,
        };
        let mut lines: Vec<(DateTime<Utc>, String, String)> = {
            let boards = self.state.boards.read().await;
            boards
                .values()
                .map(|b| {
                    let mut line = format!(
                        "{} | v{} | {}x{} | {}",
                        b.name,
                        b.version,
                        b.width,
                        b.height,
                        timestamp(b.updated_at)
                    );
                    if !b.alt.is_empty() {
                        let alt = b.alt.split_whitespace().collect::<Vec<_>>().join(" ");
                        let cut = display::truncate_text(&alt, MAX_LISTED_ALT);
                        let more = if cut.len() < alt.len() { "..." } else { "" };
                        line.push_str(&format!(" | {cut}{more}"));
                    }
                    if let Some(gallery) = &self.state.gallery {
                        let link = match gallery {
                            GalleryLocation::Unix { .. } => GalleryLocation::board_path(&b.name),
                            _ => gallery.board_ref(&b.name),
                        };
                        line.push_str(&format!(" | {link}"));
                    }
                    (b.updated_at, b.name.clone(), line)
                })
                .collect()
        };
        if lines.is_empty() {
            return CallToolResult::success(vec![ContentBlock::text(
                "No boards yet. Use whiteboard_write to create one.",
            )]);
        }
        lines.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let text = unix
            .into_iter()
            .chain(lines.into_iter().map(|(_, _, line)| line))
            .collect::<Vec<_>>()
            .join("\n");
        CallToolResult::success(vec![ContentBlock::text(text)])
    }

    pub(super) async fn delete(&self, name: String, ct: &CancellationToken) -> CallToolResult {
        let _in_flight = self.in_flight.token();
        if let Err(msg) = validate_board_name(&name) {
            return error_result(msg);
        }
        let lease = tokio::select! {
            biased;
            _ = ct.cancelled() => return error_result(format!(
                "Cancelled by the client before board '{name}' was deleted. Nothing changed."
            )),
            guard = self.board_ops.lock(&name) => guard,
        };
        {
            let boards = self.state.boards.read().await;
            if !boards.contains_key(&name) {
                let deleted = self.state.deleted.lock().unwrap().get(&name).copied();
                // A save that failed its last sync isn't shown here, but a
                // restart may show it: the deletion has to cover it.
                let uncovered = self
                    .archive()
                    .and_then(|a| a.unsynced_version(&name))
                    .is_some_and(|v| v > deleted.unwrap_or(0));
                if !uncovered {
                    return error_result(if deleted.is_some() {
                        format!("board '{name}' is already deleted.")
                    } else {
                        unknown_board(&name, &boards)
                    });
                }
            }
        }
        // From here it finishes, holding the lease, even if this call is
        // dropped.
        let server = self.clone();
        let task = self
            .in_flight
            .spawn(async move { server.delete_leased(name, lease).await });
        match task.await {
            Ok(result) => result,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => panic!("a board's deletion task was cancelled: {e}"),
        }
    }

    /// Record the deletion in the archive, then drop the board from memory.
    async fn delete_leased(&self, name: String, mut lease: BoardOpGuard) -> CallToolResult {
        let mut marked = None;
        let mut unsynced = None;
        if let Some(archive) = self.archive().cloned() {
            let board = name.clone();
            let written = archive_write(lease, move || match archive.delete_board(&board) {
                Ok(version) => Ok((version, None)),
                Err(e) => e
                    .downcast::<UnsyncedDelete>()
                    .map(|u| (u.version, Some(u.to_string()))),
            })
            .await;
            match written {
                Ok(((version, problem), held)) => {
                    lease = held;
                    marked = Some(version);
                    unsynced = problem;
                }
                Err((e, _lease)) => {
                    tracing::error!(board = %name, "board deletion NOT saved: {e}");
                    return error_result(format!(
                        "ARCHIVE ERROR: board '{name}' was NOT deleted: recording it failed: {e}"
                    ));
                }
            }
        }
        if let Some(hook) = &self.options.hook {
            hook(HookPoint::Deleting, &name, "").await;
        }
        let version = {
            let mut boards = self.state.boards.write().await;
            let version = marked.or_else(|| boards.get(&name).map(|b| b.version));
            if let Some(version) = version {
                self.state
                    .deleted
                    .lock()
                    .unwrap()
                    .insert(name.clone(), version);
            }
            boards.remove(&name).map(|b| b.version)
        };
        let _ = self.state.event_tx.send(BoardEvent {
            board_name: name.clone(),
            event_type: BoardEventType::Deleted,
        });
        drop(lease);
        tracing::info!(board = %name, "board deleted");
        let was = version.map_or(String::new(), |v| format!(" (was version {v})"));
        let kept = match self.archive() {
            Some(a) => format!(
                "It is hidden from the list and gallery. Its archive is kept in {}: \
                 permalinks still work and whiteboard_view takes a version number. Drawing on \
                 '{name}' again brings it back.",
                a.board_dir_path(&name).display()
            ),
            None => format!(
                "This instance has no archive, so its images are gone. Drawing on '{name}' \
                 again starts a new image at the next version number."
            ),
        };
        let text = format!("Deleted board '{name}'{was}. {kept}");
        match unsynced {
            None => CallToolResult::success(vec![ContentBlock::text(text)]),
            Some(problem) => error_result(format!("ARCHIVE ERROR: {problem}. {text}")),
        }
    }
}
