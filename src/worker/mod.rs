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

fn serve(input: UnixStream, writer: &FrameWriter) -> Result<(), String> {
    let mut input = BufReader::new(input);
    let (notebook, sandbox) = match read_msg(&mut input)? {
        Some(ToWorker::Init { notebook, sandbox }) => (notebook, sandbox),
        Some(other) => return Err(format!("expected init, got {other:?}")),
        None => return Ok(()), // the server went away before init
    };
    tracing::debug!(notebook, sandbox, "worker starting Python");

    // On this (the main) thread, so it is Python's main thread too.
    Python::initialize();
    let nb = Python::attach(|py| {
        python::init_interpreter(py)?;
        python::create_notebook(py, sandbox)
    })
    .map_err(|e| format!("initializing notebook '{notebook}': {e}"))?;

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
        let ToWorker::Run { id, code, globals } = msg else {
            return Err(format!("expected run, got {msg:?}"));
        };
        // run_cell flushes Python's and C's stdio buffers before returning,
        // so all of the cell's output is in the server's pipes before Done.
        let result = Python::attach(|py| python::run_cell(py, &nb, id, &code, &globals));

        let mut json = serde_json::to_vec(&FromWorker::Done { id, result })
            .map_err(|e| format!("encoding result: {e}"))?;
        if json.len() >= protocol::MAX_FRAME {
            // Never send a frame the server will reject; say why instead.
            let error = protocol::CellError {
                traceback: format!(
                    "scry: the cell's result is {} bytes, over the {}-byte protocol limit \
                     (is the SVG enormous?)",
                    json.len(),
                    protocol::MAX_FRAME
                ),
                keyboard_interrupt: false,
            };
            let result = protocol::CellResult {
                svg: None,
                error: Some(error),
            };
            json = serde_json::to_vec(&FromWorker::Done { id, result })
                .map_err(|e| format!("encoding result: {e}"))?;
        }
        writer
            .send(KIND_MSG, &json)
            .map_err(|e| format!("sending result: {e}"))?;
    }
}
