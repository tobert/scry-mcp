//! Tool results for cells: the text the model reads, the image blocks, and
//! the `python` tool's `structuredContent` (whose schema is the tool's
//! `outputSchema`).

use crate::archive::{Archive, CellStatus, OutputRef};
use crate::display::{self, Output};
use crate::exec::{DisplayKind, Outcome, RunOutput};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::Serialize;

/// `structuredContent` of every `python` result for a cell that got a
/// number. The tool's `outputSchema` is generated from this type.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PythonResult {
    pub cell: CellInfo,
    /// The cell was the first to run in its namespace (first cell, or
    /// after a restart, a close, or its worker dying). When the namespace
    /// is not the one your last result ran in, `notices` starts with a
    /// note that says why, even if a cancelled cell ran in it first.
    pub new_namespace: bool,
    pub stdout: String,
    pub stderr: String,
    /// Bytes of output dropped over the per-stream cap.
    pub truncated: Truncated,
    /// The last expression's value as text (`text/plain`), if it had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Every representation of everything displayed, in display order.
    pub outputs: Vec<OutputInfo>,
    /// The board the cell published with `svg()`, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardInfo>,
    /// What went wrong: the traceback, or scry's explanation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Notes for the model: a new namespace (first, as in the text),
    /// dropped or downscaled outputs, archive problems.
    pub notices: Vec<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CellInfo {
    /// `<notebook>#<n>`.
    pub id: String,
    pub notebook: String,
    /// The cell's number in its notebook (continues across restarts).
    pub n: u64,
    pub status: CellStatus,
    pub loadout: String,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Truncated {
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

/// One representation of one displayed object.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OutputInfo {
    /// Which displayed object (1-based); its representations share it.
    pub index: usize,
    pub kind: DisplayKind,
    pub mime: String,
    /// The text, for text types except SVG (cut at 64 KiB; the archive has all
    /// of it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Where it is saved, if this instance archives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub bytes: u64,
    /// scry's PNG rendering of the object's SVG.
    pub rendered: bool,
    /// Shown in the result (an image block, or the object's text).
    pub inline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BoardInfo {
    pub name: String,
    pub version: u64,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub svg_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub png_path: Option<String>,
    /// Where the board can be viewed (its latest version), when a gallery
    /// runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gallery: Option<String>,
    /// Where this version can be viewed for good, when a gallery runs and
    /// the version was archived.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permalink: Option<String>,
    pub inline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl OutputInfo {
    pub fn of(o: &Output) -> Self {
        Self {
            index: o.index,
            kind: o.kind,
            mime: o.mime.clone(),
            // SVG source costs many tokens and is no use to read back.
            text: o
                .text()
                .filter(|_| o.mime != "image/svg+xml")
                .map(|t| display::truncate_text(t, display::MAX_INLINE_TEXT).to_string()),
            archive_path: o.archive_path.as_ref().map(|p| p.display().to_string()),
            width: o.width,
            height: o.height,
            bytes: o.data.len() as u64,
            rendered: o.rendered,
            inline: o.inline,
            note: o.note.clone(),
        }
    }
}

/// What the cell log records about an output.
pub fn output_ref(o: &Output) -> OutputRef {
    OutputRef {
        index: o.index,
        kind: o.kind,
        mime: o.mime.clone(),
        file: o
            .archive_path
            .as_ref()
            .map(|_| format!("{}/{}", crate::archive::OUTPUTS_DIR, o.file)),
        bytes: o.data.len() as u64,
        width: o.width,
        height: o.height,
        rendered: o.rendered,
        text: (o.mime == "text/plain")
            .then(|| o.text())
            .flatten()
            .map(|t| display::truncate_text(t, crate::archive::LOGGED_TEXT).to_string()),
    }
}

/// The last expression's `text/plain`, if the cell had one.
pub fn result_text(outputs: &[Output]) -> Option<String> {
    outputs
        .iter()
        .find(|o| o.kind == DisplayKind::Result && o.mime == "text/plain")
        .and_then(|o| o.text())
        .map(|t| display::truncate_text(t, display::MAX_INLINE_TEXT).to_string())
}

/// `--- stdout ---` / `--- stderr ---` sections for whatever the cell wrote.
pub fn output_sections(result: &RunOutput) -> Vec<String> {
    let mut parts = Vec::new();
    if !result.stdout.is_empty() {
        parts.push(format!("--- stdout ---\n{}", result.stdout.render()));
    }
    if !result.stderr.is_empty() {
        parts.push(format!("--- stderr ---\n{}", result.stderr.render()));
    }
    parts
}

/// One section per displayed object, in order: its text, or a line for
/// the image shown below; plus notes.
pub fn display_sections(outputs: &[Output], images_before: usize) -> Vec<String> {
    let mut sections = Vec::new();
    let mut image_no = images_before;
    let last = outputs.iter().map(|o| o.index).max().unwrap_or(0);
    for index in 1..=last {
        let item: Vec<&Output> = outputs.iter().filter(|o| o.index == index).collect();
        let Some(first) = item.first() else { continue };
        let kind = match first.kind {
            DisplayKind::Result => "result",
            DisplayKind::Display => "display",
        };
        let shown = item.iter().find(|o| o.inline);
        let mut s = match shown {
            Some(o) if o.is_image() => {
                image_no += 1;
                let size = match (o.width, o.height) {
                    (Some(w), Some(h)) => format!(" {w}x{h}"),
                    _ => String::new(),
                };
                let what = if o.rendered {
                    "image/svg+xml rendered as image/png".to_string()
                } else {
                    o.mime.clone()
                };
                let mut s = format!(
                    "--- output {index} ({kind}): {what}{size}, image {image_no} below ---"
                );
                if let Some(p) = &o.archive_path {
                    s.push_str(&format!("\nFile: {}", p.display()));
                }
                s
            }
            Some(o) => {
                let text = o.text().unwrap_or("");
                let cut = display::truncate_text(text, display::MAX_INLINE_TEXT);
                let mut s = format!("--- output {index} ({kind}, {}) ---\n{cut}", o.mime);
                if cut.len() < text.len() {
                    s.push_str("\n[... truncated]");
                }
                s
            }
            None => format!("--- output {index} ({kind}): not shown ---"),
        };
        for o in &item {
            if let Some(note) = &o.note {
                s.push_str(&format!("\n[{}: {note}]", o.mime));
            }
        }
        sections.push(s);
    }
    sections
}

/// Image blocks for the outputs shown inline, in order.
pub fn image_blocks(outputs: &[Output]) -> Vec<ContentBlock> {
    outputs
        .iter()
        .filter(|o| o.inline && o.is_image())
        .map(|o| ContentBlock::image(BASE64.encode(o.inline_bytes()), o.mime.clone()))
        .collect()
}

/// Why a notebook's namespace is new.
#[derive(Debug, Clone, Copy)]
pub enum Reset<'a> {
    /// A fresh interpreter replaced its dead worker, for this reason.
    Died(&'a str),
    /// This server created it (start, close, requested restart).
    Fresh(super::Fresh),
}

/// Plain statement that the notebook's namespace is not the one the model
/// last knew about, and why. `since`: the cell that started it, if that
/// was an earlier one (whose call was cancelled, so the model never saw
/// its result); `None` if it is this one. Points at the archived cells
/// (`earlier` of them before this one), if any.
pub fn namespace_notice(
    noun: &str,
    name: &str,
    reset: Reset<'_>,
    since: Option<&str>,
    earlier: u64,
    archive: Option<&Archive>,
) -> String {
    let archived = match archive {
        Some(a) if earlier > 0 => format!(
            " Its {earlier} earlier cell(s), with their code and output, are archived in {} \
             (one JSON object per line; `code` is each cell's source); re-run what you need.",
            a.cell_log_path(name).display()
        ),
        Some(_) => String::new(),
        None => " This instance has no archive, so earlier cells are not kept.".into(),
    };
    let kept = if noun == "board" {
        " The board's last rendered image is kept."
    } else {
        " Its board, if it has one, is kept."
    };
    let why = match reset {
        Reset::Died(reason) => match since {
            None => {
                return format!(
                    "NOTE: {noun} '{name}' was restarted with a fresh Python interpreter \
                     because {reason}. All Python state from earlier calls (variables, \
                     functions, imports) was lost; this call ran in the new \
                     interpreter.{kept}{archived}"
                );
            }
            Some(_) => format!("a fresh Python interpreter replaced its worker because {reason}"),
        },
        Reset::Fresh(super::Fresh::Start) => {
            "scry was restarted since its last cell, and Python state is never restored".into()
        }
        Reset::Fresh(super::Fresh::Closed) => {
            "it was closed (notebook_close) since its last cell".into()
        }
        Reset::Fresh(super::Fresh::Requested) => "a restart was requested (restart: true)".into(),
    };
    match since {
        None => format!(
            "NOTE: {noun} '{name}' has a new, empty Python namespace: {why}. This call ran in \
             the new interpreter.{kept}{archived}"
        ),
        Some(first) => format!(
            "NOTE: {noun} '{name}' has had a new Python namespace since cell {first}, whose \
             result was never returned (its call was cancelled): {why}. Python state from \
             cells before {first} (variables, functions, imports) is gone; whatever {first} \
             and later cells did is kept, so this namespace is not empty.{kept}{archived}"
        ),
    }
}

/// A tool error with one text block.
pub fn error_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text.into())])
}

/// What happened to a cell that didn't succeed.
pub fn failure_summary(noun: &str, name: &str, result: &RunOutput) -> String {
    let title = {
        let mut c = noun.chars();
        match c.next() {
            Some(f) => f.to_uppercase().chain(c).collect::<String>(),
            None => String::new(),
        }
    };
    match &result.outcome {
        Outcome::Ok => unreachable!("failure_summary is only called for failures"),
        Outcome::Error { traceback } => format!("--- error ---\n{traceback}"),
        Outcome::Interrupted { cause, traceback } => {
            let ending = match traceback {
                Some(_) => "The cell stopped with the error below.",
                None => "The cell caught the interrupt and returned normally.",
            };
            let mut s = format!(
                "Execution interrupted: an interrupt was requested because {} (SIGINT, \
                 raising KeyboardInterrupt in the cell). {ending} Any svg() output was \
                 discarded. {title} '{name}' is still alive and keeps its Python state, \
                 including anything the cell changed before and after the interrupt.",
                cause.describe()
            );
            if let Some(tb) = traceback {
                s.push_str(&format!("\n--- error ---\n{tb}"));
            }
            s
        }
        Outcome::Killed {
            cause,
            grace,
            delivered: true,
        } => format!(
            "Execution killed: {}; the cell was sent SIGINT and did not stop within {}s, \
             so its worker process group was killed (SIGKILL). {title} '{name}' lost all of \
             its Python state; the next call starts a fresh interpreter.",
            cause.describe(),
            grace.as_secs_f64()
        ),
        Outcome::Killed {
            cause,
            grace,
            delivered: false,
        } => format!(
            "Execution killed: {} while the cell was still being sent to its worker, which \
             had stopped reading; it was sent SIGINT and still took no more of the cell \
             within {}s, so its worker process group was killed (SIGKILL). The cell never \
             started. {title} '{name}' lost all of its Python state; the next call starts a \
             fresh interpreter.",
            cause.describe(),
            grace.as_secs_f64()
        ),
        Outcome::Crashed { status } => format!(
            "The Python worker for {noun} '{name}' exited unexpectedly ({status}). All of \
             the {noun}'s Python state is lost; the next call starts a fresh interpreter."
        ),
    }
}

/// Every response after a cell ran is built here, so none of them can drop
/// the cell id (always first), the new-namespace notice (right after it),
/// what the cell printed, or what it displayed.
pub struct CellReport<'a> {
    pub cell: &'a str,
    pub notice: Option<String>,
    pub result: &'a RunOutput,
    pub outputs: &'a [Output],
    /// Image blocks that come before the display images (the board's).
    pub images_before: usize,
    /// Notes from the worker and the server.
    pub notices: Vec<String>,
}

impl CellReport<'_> {
    fn notices_section(&self) -> Option<String> {
        if self.notices.is_empty() {
            return None;
        }
        Some(format!(
            "--- notices ---\n{}",
            self.notices
                .iter()
                .map(|n| format!("- {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        ))
    }

    /// Whiteboard layout: id, notice, `lead`, stdout/stderr, displays,
    /// notices, `trailer`.
    pub fn text(&self, lead: Vec<String>, trailer: Vec<String>) -> String {
        let mut parts = vec![format!("Cell: {}", self.cell)];
        parts.extend(self.notice.clone());
        parts.extend(lead);
        parts.extend(output_sections(self.result));
        parts.extend(display_sections(self.outputs, self.images_before));
        parts.extend(self.notices_section());
        parts.extend(trailer);
        parts.join("\n\n")
    }

    /// `blocks` (e.g. the board image), the display images, then one text
    /// block: notice, `lead`, the cell's output, `trailer`.
    pub fn success(
        &self,
        mut blocks: Vec<ContentBlock>,
        lead: Vec<String>,
        trailer: Vec<String>,
    ) -> CallToolResult {
        blocks.extend(image_blocks(self.outputs));
        blocks.push(ContentBlock::text(self.text(lead, trailer)));
        CallToolResult::success(blocks)
    }

    /// The id, the notice, the cell's output, then what went wrong, so the
    /// explanation is never buried. Display images follow the text.
    pub fn failure(&self, summary: String) -> CallToolResult {
        let mut blocks = vec![ContentBlock::text(self.text(vec![], vec![summary]))];
        blocks.extend(image_blocks(self.outputs));
        CallToolResult::error(blocks)
    }

    /// `python` layout: one text block (id, notice, `lead`, stdout/stderr,
    /// displays, `trailer`, notices, then `error` last), then the images in
    /// order (`board` first, if any).
    pub fn python(
        &self,
        lead: Vec<String>,
        trailer: Vec<String>,
        board: Option<ContentBlock>,
        error: Option<&str>,
    ) -> CallToolResult {
        let mut parts = vec![format!("Cell: {}", self.cell)];
        parts.extend(self.notice.clone());
        parts.extend(lead);
        parts.extend(output_sections(self.result));
        parts.extend(display_sections(self.outputs, self.images_before));
        parts.extend(trailer);
        parts.extend(self.notices_section());
        parts.extend(error.map(str::to_string));
        let mut blocks = vec![ContentBlock::text(parts.join("\n\n"))];
        blocks.extend(board);
        blocks.extend(image_blocks(self.outputs));
        if error.is_some() {
            CallToolResult::error(blocks)
        } else {
            CallToolResult::success(blocks)
        }
    }
}
