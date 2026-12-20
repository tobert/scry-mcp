//! The wire protocol between the server and its worker processes.
//!
//! Every frame is `[len: u32 big-endian][kind: u8][payload]`, where `len`
//! counts the kind byte plus the payload. `kind` says what the payload is:
//!
//! - [`KIND_MSG`]: a JSON-encoded [`ToWorker`] or [`FromWorker`] message.
//! - [`KIND_LOG`]: a worker diagnostic line (its tracing output), which the
//!   server re-emits in its own log.
//!
//! The channel is a Unix socketpair the worker receives as fd 0 and moves to
//! a private close-on-exec descriptor before Python starts (see
//! `crate::worker`). Cell output never travels here: the worker's fds 1 and
//! 2 are pipes the server reads directly, so user code writing to fds 0/1/2
//! can't touch the protocol, and output written just before a crash is kept.
//!
//! Frames are capped at [`MAX_FRAME`] in both directions. A peer that sends
//! a bigger (or empty) frame is broken; the reader fails rather than
//! guessing where the next frame starts.

use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Largest frame either side accepts: 64 MiB. Big enough for any SVG a cell
/// should produce; small enough that a corrupt length can't make the reader
/// allocate gigabytes.
pub const MAX_FRAME: usize = 64 << 20;

pub const KIND_MSG: u8 = 0;
pub const KIND_LOG: u8 = 1;

/// Server → worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    /// First message on a fresh worker. The worker answers [`FromWorker::Ready`]
    /// (or [`FromWorker::Fatal`] and exits).
    Init { notebook: String, sandbox: bool },
    /// Execute `code` in the notebook namespace after setting `globals`.
    Run {
        id: u64,
        code: String,
        globals: serde_json::Map<String, serde_json::Value>,
    },
}

/// Worker → server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWorker {
    Ready {
        pid: u32,
        python: String,
    },
    /// A cell finished. Its stdout/stderr were flushed into the output
    /// pipes before this was sent.
    Done {
        id: u64,
        result: CellResult,
    },
    /// The worker can't continue; it exits after sending this.
    Fatal {
        message: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CellResult {
    /// The SVG passed to `svg()`, if the cell called it and succeeded.
    pub svg: Option<String>,
    pub error: Option<CellError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellError {
    /// Traceback and `ExcType: message`, formatted like the interpreter does.
    pub traceback: String,
    /// The exception was a `KeyboardInterrupt` (what SIGINT raises).
    pub keyboard_interrupt: bool,
}

/// Encode one frame. Errors if the frame would exceed [`MAX_FRAME`].
pub fn encode(kind: u8, payload: &[u8]) -> io::Result<Vec<u8>> {
    let len = payload.len() + 1;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame of {len} bytes exceeds the {MAX_FRAME}-byte limit"),
        ));
    }
    let mut buf = Vec::with_capacity(4 + len);
    buf.extend_from_slice(&(len as u32).to_be_bytes());
    buf.push(kind);
    buf.extend_from_slice(payload);
    Ok(buf)
}

/// Encode a JSON message frame.
pub fn encode_msg<T: Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(msg).map_err(io::Error::other)?;
    encode(KIND_MSG, &json)
}

fn check_len(len: u32) -> io::Result<usize> {
    let len = len as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {len} (must be 1..={MAX_FRAME})"),
        ));
    }
    Ok(len)
}

fn split(mut body: Vec<u8>) -> (u8, Vec<u8>) {
    let kind = body[0];
    body.remove(0);
    (kind, body)
}

/// Read one frame. `Ok(None)` means a clean EOF at a frame boundary; EOF
/// inside a frame is an error.
pub fn read_frame_sync(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = check_len(u32::from_be_bytes(header))?;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(split(body)))
}

/// Async twin of [`read_frame_sync`]. Not cancel-safe: call it from a task
/// that owns the reader, never inside a `select!` branch.
pub async fn read_frame(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut header[got..]).await? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    let len = check_len(u32::from_be_bytes(header))?;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some(split(body)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_sync_and_async() {
        let mut wire = encode(KIND_LOG, b"hello").unwrap();
        wire.extend(
            encode_msg(&ToWorker::Init {
                notebook: "n".into(),
                sandbox: true,
            })
            .unwrap(),
        );
        let mut r = Cursor::new(wire.clone());
        assert_eq!(
            read_frame_sync(&mut r).unwrap(),
            Some((KIND_LOG, b"hello".to_vec()))
        );
        let (kind, body) = read_frame_sync(&mut r).unwrap().unwrap();
        assert_eq!(kind, KIND_MSG);
        let msg: ToWorker = serde_json::from_slice(&body).unwrap();
        assert!(matches!(msg, ToWorker::Init { sandbox: true, .. }));
        assert_eq!(read_frame_sync(&mut r).unwrap(), None, "clean EOF");

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut r = Cursor::new(wire);
            assert_eq!(
                read_frame(&mut r).await.unwrap(),
                Some((KIND_LOG, b"hello".to_vec()))
            );
            assert_eq!(read_frame(&mut r).await.unwrap().unwrap().0, KIND_MSG);
            assert_eq!(read_frame(&mut r).await.unwrap(), None);
        });
    }

    #[test]
    fn empty_payload_is_one_byte_frame() {
        let wire = encode(KIND_LOG, b"").unwrap();
        assert_eq!(wire, [0, 0, 0, 1, KIND_LOG]);
        assert_eq!(
            read_frame_sync(&mut Cursor::new(wire)).unwrap(),
            Some((KIND_LOG, vec![]))
        );
    }

    #[test]
    fn oversized_and_zero_lengths_are_rejected() {
        let too_big = ((MAX_FRAME + 1) as u32).to_be_bytes();
        let err = read_frame_sync(&mut Cursor::new(too_big.to_vec())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = read_frame_sync(&mut Cursor::new(vec![0, 0, 0, 0])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(encode(KIND_MSG, &vec![0u8; MAX_FRAME]).is_err());
    }

    #[test]
    fn eof_inside_a_frame_is_an_error() {
        let mut wire = encode(KIND_LOG, b"truncated").unwrap();
        wire.truncate(7);
        let err = read_frame_sync(&mut Cursor::new(wire)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let err = read_frame_sync(&mut Cursor::new(vec![0, 0])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
