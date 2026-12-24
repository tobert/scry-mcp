//! The hidden `scry-mcp worker` verb: one notebook's Python interpreter.
//!
//! The server spawns one of these per notebook and talks to it over the
//! frames in [`crate::exec::protocol`] on a socketpair passed as fd 0. See
//! [`fds`] for how user code is kept off that channel.
//!
//! Lifecycle: isolate the channel → read `Init` → start Python → send
//! `Ready` → loop { read `Run` → execute on the main thread → flush output
//! → send `Done` } until the server closes the channel.

mod fds;
mod python;
pub(crate) mod signals;

use crate::exec::protocol::{self, FromWorker, KIND_LOG, KIND_MSG, ToWorker};
use pyo3::Python;
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

/// Writes whole frames to the protocol channel. Shared by the main thread
/// and diagnostics from any thread; the lock keeps frames whole.
pub struct FrameWriter(Mutex<UnixStream>);

impl FrameWriter {
    fn send(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let frame = protocol::encode(kind, payload)?;
        let mut out = self.0.lock().unwrap_or_else(|e| e.into_inner());
        out.write_all(&frame)?;
        out.flush()
    }

    fn send_msg(&self, msg: &FromWorker) -> io::Result<()> {
        let json = serde_json::to_vec(msg).map_err(io::Error::other)?;
        self.send(KIND_MSG, &json)
    }
}

/// Entry point for `scry-mcp worker`. Never returns.
pub fn main() -> ! {
    let proto = match fds::isolate_protocol() {
        Ok(s) => s,
        Err(e) => {
            // fd 2 is the server's capture pipe (or a terminal, if a person
            // ran this by hand); either way the message is seen.
            eprintln!("scry worker: {e}");
            std::process::exit(70);
        }
    };
    let input = match proto.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("scry worker: cloning the protocol socket: {e}");
            std::process::exit(70);
        }
    };
    let writer = Arc::new(FrameWriter(Mutex::new(proto)));
    init_diagnostics(writer.clone());

    let code = match serve(input, &writer) {
        Ok(()) => 0,
        Err(message) => {
            tracing::error!("worker failed: {message}");
            // Best effort: the server may already be gone.
            let _ = writer.send_msg(&FromWorker::Fatal { message });
            1
        }
    };
    std::process::exit(code);
}

/// Worker tracing goes to the server as log frames, which it re-emits in
/// its own log under the notebook's name. (Panics use the default hook and
/// land on fd 2, i.e. in the cell's stderr, next to the crash they cause.)
fn init_diagnostics(writer: Arc<FrameWriter>) {
    let make_writer = move || LogWriter(writer.clone());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("scry_mcp=info".parse().expect("static directive")),
        )
        .with_writer(make_writer)
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .try_init();
}

struct LogWriter(Arc<FrameWriter>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.send(KIND_LOG, buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_msg(r: &mut impl io::Read) -> Result<Option<ToWorker>, String> {
    match protocol::read_frame_sync(r) {
        Ok(None) => Ok(None),
        Ok(Some((KIND_MSG, body))) => serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| format!("undecodable message from the server: {e}")),
        Ok(Some((kind, _))) => Err(format!("unexpected frame kind {kind} from the server")),
        Err(e) => Err(format!("reading from the server: {e}")),
    }
}

/// Longest traceback a `Done` frame carries; the middle of a longer one is
/// cut, saying so (the exception line is at the end).
const MAX_TRACEBACK: usize = 1024 * 1024;
/// Longest notice a `Done` frame carries.
const MAX_NOTICE: usize = 64 * 1024;
/// Most notice bytes (JSON-encoded, all together) a `Done` frame carries;
/// the rest are dropped, with one notice saying how many.
const MAX_NOTICES_BYTES: usize = 1024 * 1024;

/// `s` cut to about `max` bytes: its head and tail, with a marker saying how
/// much of the middle is gone.
fn cut_middle(s: &mut String, max: usize, what: &str) {
    if s.len() <= max {
        return;
    }
    let floor = |s: &str, mut i: usize| {
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let head = floor(s, max / 2);
    let tail = floor(s, s.len() - max / 2).max(head);
    let cut = tail - head;
    *s = format!(
        "{}\n[... scry cut {cut} bytes from the middle of this {what} ...]\n{}",
        &s[..head],
        &s[tail..]
    );
}

/// Encode a `Done` frame's JSON that fits the protocol limit. Overlong
/// tracebacks and notices are cut in the middle (saying so); display
/// outputs are dropped from the end (saying so) until the rest fits; if the
/// SVG alone is too big, the cell fails saying why. An `Err` here kills the
/// worker, so it is only for results that can't be encoded at all.
fn encode_done(id: u64, mut result: protocol::CellResult) -> Result<Vec<u8>, String> {
    // Room for the frame header, the kind byte and the notices we add.
    const LIMIT: usize = protocol::MAX_FRAME - 64 * 1024;
    let encode = |result: &protocol::CellResult| {
        serde_json::to_vec(&FromWorker::Done {
            id,
            result: result.clone(),
        })
        .map_err(|e| format!("encoding result: {e}"))
    };
    if let Some(e) = result.error.as_mut() {
        cut_middle(&mut e.traceback, MAX_TRACEBACK, "traceback");
    }
    for n in &mut result.notices {
        cut_middle(n, MAX_NOTICE, "notice");
    }
    // All notices together are bounded too, keeping the first ones.
    let mut used = 0;
    let mut keep = 0;
    for n in &result.notices {
        let size = serde_json::to_vec(n)
            .map_err(|e| format!("encoding a notice: {e}"))?
            .len()
            + 1;
        if used + size > MAX_NOTICES_BYTES {
            break;
        }
        used += size;
        keep += 1;
    }
    let total_notices = result.notices.len();
    if keep < total_notices {
        result.notices.truncate(keep);
        result.notices.push(format!(
            "{} of this cell's {total_notices} notice(s) were dropped: together they exceeded \
             {MAX_NOTICES_BYTES} bytes",
            total_notices - keep
        ));
    }
    // Measure each output once: the frame is the rest plus the outputs and
    // the commas between them.
    let outputs = std::mem::take(&mut result.outputs);
    let mut base = encode(&result)?.len();
    if base >= LIMIT {
        // The traceback and notices are bounded above, so the SVG must be
        // what is too big (a cell with an error keeps no SVG). Blame it
        // only if that's so.
        let svg_len = result.svg.as_ref().map_or(0, |s| s.len());
        let without = encode(&protocol::CellResult {
            svg: None,
            ..result.clone()
        })?
        .len();
        if svg_len == 0 || without >= LIMIT {
            return Err(format!(
                "a cell result of {base} bytes is over the protocol limit, and not because of \
                 its SVG ({svg_len} bytes)"
            ));
        }
        let svg = result.svg.take().map_or(0, |s| s.len());
        result.error = Some(protocol::CellError {
            traceback: format!(
                "scry: the cell's svg() content is {svg} bytes; with the rest of the \
                 cell's result that is over the {}-byte protocol limit, so the board \
                 was not updated",
                protocol::MAX_FRAME
            ),
            keyboard_interrupt: false,
        });
        base = encode(&result)?.len();
    }
    let mut total = base;
    let mut keep = 0;
    for item in &outputs {
        let size = serde_json::to_vec(item)
            .map_err(|e| format!("encoding a display output: {e}"))?
            .len()
            + 1;
        if total + size >= LIMIT {
            break;
        }
        total += size;
        keep += 1;
    }
    let dropped = outputs.len() - keep;
    result.outputs = outputs;
    result.outputs.truncate(keep);
    if dropped > 0 {
        result.notices.push(format!(
            "{dropped} display output(s) were dropped: together they exceeded the \
             {}-byte limit for one cell's results",
            protocol::MAX_FRAME
        ));
    }
    let json = encode(&result)?;
    if json.len() >= protocol::MAX_FRAME {
        return Err(format!(
            "a cell result of {} bytes is still over the protocol limit after trimming",
            json.len()
        ));
    }
    Ok(json)
}

fn serve(input: UnixStream, writer: &FrameWriter) -> Result<(), String> {
    let mut input = BufReader::new(input);
    let init = match read_msg(&mut input)? {
        Some(init @ ToWorker::Init { .. }) => init,
        Some(other) => return Err(format!("expected init, got {other:?}")),
        None => return Ok(()), // the server went away before init
    };
    let ToWorker::Init {
        notebook,
        sandbox,
        loadout,
        preload,
        allow,
        prelude,
        guides,
    } = init
    else {
        unreachable!("matched Init above");
    };
    tracing::debug!(notebook, sandbox, loadout, "worker starting Python");

    // On this (the main) thread, so it is Python's main thread too.
    Python::initialize();
    let setup = python::Setup {
        sandbox,
        preload: &preload,
        allow: allow.as_deref(),
        prelude: prelude.as_ref(),
        loadout: &loadout,
        guides: &guides,
    };
    let nb = Python::attach(|py| {
        python::init_interpreter(py).map_err(|e| format!("initializing the interpreter: {e}"))?;
        python::create_notebook(py, &setup)
    })
    .map_err(|e| format!("setting up notebook '{notebook}' (loadout {loadout}): {e}"))?;

    writer
        .send_msg(&FromWorker::Ready {
            pid: std::process::id(),
            python: Python::version_str().to_string(),
        })
        .map_err(|e| format!("sending ready: {e}"))?;

    loop {
        // Detached from Python while waiting, so threads a cell started can run.
        let msg = match read_msg(&mut input)? {
            Some(msg) => msg,
            None => return Ok(()), // the server closed the channel: shut down
        };
        let ToWorker::Run {
            id,
            code,
            globals,
            label,
        } = msg
        else {
            return Err(format!("expected run, got {msg:?}"));
        };
        // run_cell flushes Python's and C's stdio buffers before returning,
        // so all of the cell's output is in the server's pipes before Done.
        let result = Python::attach(|py| python::run_cell(py, &nb, id, &label, &code, &globals));
        let json = encode_done(id, result)?;
        writer
            .send(KIND_MSG, &json)
            .map_err(|e| format!("sending result: {e}"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{DisplayItem, DisplayKind, MimeData};

    fn item(bytes: usize) -> DisplayItem {
        DisplayItem {
            kind: DisplayKind::Display,
            data: vec![MimeData {
                mime: "text/plain".into(),
                text: Some("x".repeat(bytes)),
                bytes: None,
            }],
        }
    }

    fn decode(json: &[u8]) -> protocol::CellResult {
        match serde_json::from_slice(json).unwrap() {
            FromWorker::Done { result, .. } => result,
            other => panic!("not a Done frame: {other:?}"),
        }
    }

    #[test]
    fn a_huge_traceback_is_cut_not_fatal() {
        let result = protocol::CellResult {
            error: Some(protocol::CellError {
                traceback: format!("Traceback\n{}\nValueError: end", "x".repeat(70 << 20)),
                keyboard_interrupt: false,
            }),
            notices: vec!["n".repeat(1 << 20)],
            ..Default::default()
        };
        let json = encode_done(1, result).expect("still encodes");
        assert!(json.len() < protocol::MAX_FRAME);
        let r = decode(&json);
        let tb = r.error.unwrap().traceback;
        assert!(tb.starts_with("Traceback\n"), "head kept");
        assert!(
            tb.ends_with("ValueError: end"),
            "the exception line is kept"
        );
        assert!(tb.contains("scry cut") && tb.len() <= MAX_TRACEBACK + 200);
        assert!(r.notices[0].contains("scry cut") && r.notices[0].len() <= MAX_NOTICE + 200);
    }

    #[test]
    fn outputs_are_dropped_from_the_end_with_a_notice() {
        let result = protocol::CellResult {
            outputs: (0..5).map(|_| item(20 << 20)).collect(),
            ..Default::default()
        };
        let r = decode(&encode_done(1, result).unwrap());
        assert_eq!(r.outputs.len(), 3);
        assert!(
            r.notices[0].starts_with("2 display output(s) were dropped"),
            "{:?}",
            r.notices
        );
    }

    /// Notices alone over the frame limit (each under the per-notice cap):
    /// they are bounded with one summary, the cell's SVG isn't blamed (or
    /// dropped), and the worker lives.
    #[test]
    fn too_many_notices_are_bounded_and_never_blame_the_svg() {
        let result = protocol::CellResult {
            svg: Some("<svg/>".into()),
            notices: (0..1100)
                .map(|i| format!("{i} {}", "n".repeat(MAX_NOTICE - 10)))
                .collect(),
            ..Default::default()
        };
        let json = encode_done(1, result).expect("notices alone must not kill the worker");
        assert!(json.len() < protocol::MAX_FRAME);
        let r = decode(&json);
        assert_eq!(r.svg.as_deref(), Some("<svg/>"), "the SVG is kept");
        assert!(r.error.is_none(), "{:?}", r.error);
        let total: usize = r.notices.iter().map(String::len).sum();
        assert!(total <= MAX_NOTICES_BYTES + 1024, "{total}");
        assert!(r.notices[0].starts_with("0 "), "kept from the start");
        let last = r.notices.last().unwrap();
        assert!(
            last.contains("notice(s) were dropped") && last.contains("1100"),
            "{last}"
        );
    }

    #[test]
    fn an_svg_over_the_limit_fails_the_cell_saying_so() {
        let result = protocol::CellResult {
            svg: Some("s".repeat(protocol::MAX_FRAME)),
            outputs: vec![item(10)],
            ..Default::default()
        };
        let r = decode(&encode_done(1, result).unwrap());
        assert!(r.svg.is_none());
        assert_eq!(
            r.outputs.len(),
            1,
            "outputs that fit without the SVG are kept"
        );
        let tb = r.error.unwrap().traceback;
        assert!(
            tb.contains("svg() content is") && tb.contains("board was not updated"),
            "{tb}"
        );
    }
}
