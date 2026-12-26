//! Length-prefixed JSON framing for the local IPC protocol.
//!
//! Wire format: a 4-byte big-endian unsigned length followed by that many
//! bytes of UTF-8 JSON. Frames are capped at [`MAX_FRAME_BYTES`] (1 MiB) and a
//! zero-length frame is invalid. Oversized headers are rejected from the
//! header alone, before any payload is read or allocated.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};

use serde::de::DeserializeOwned;
use serde::Serialize;

/// Hard protocol limit for one frame (4-byte header excluded).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub enum FrameError {
    Io(io::Error),
    /// No frame was started before the read timeout elapsed.
    Idle,
    /// A frame was started but the peer stalled before completing it.
    PartialTimeout,
    /// The peer closed the stream in the middle of a frame.
    Truncated,
    /// The 4-byte header announced a zero-length or otherwise invalid frame.
    InvalidLength(usize),
    /// The announced length exceeds the configured maximum.
    TooLarge { length: usize, max: usize },
    /// The payload was not valid UTF-8.
    Utf8,
    /// The payload was not valid JSON for the expected type.
    Json(String),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Io(e) => write!(f, "io error: {e}"),
            FrameError::Idle => write!(f, "no frame data before timeout"),
            FrameError::PartialTimeout => write!(f, "timed out mid-frame"),
            FrameError::Truncated => write!(f, "stream closed mid-frame"),
            FrameError::InvalidLength(n) => write!(f, "invalid frame length {n}"),
            FrameError::TooLarge { length, max } => {
                write!(f, "frame length {length} exceeds limit {max}")
            }
            FrameError::Utf8 => write!(f, "frame payload is not valid UTF-8"),
            FrameError::Json(msg) => write!(f, "invalid JSON frame: {msg}"),
        }
    }
}

impl std::error::Error for FrameError {}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Reads one frame payload. Returns `Ok(None)` on clean EOF at a frame
/// boundary. On a read timeout at a frame boundary returns `Err(Idle)` so the
/// caller can keep waiting; a timeout part-way through a frame returns
/// `Err(PartialTimeout)`.
pub fn read_frame<R: Read>(reader: &mut R, max_len: usize) -> Result<Option<Vec<u8>>, FrameError> {
    let mut len_buf = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match reader.read(&mut len_buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(FrameError::Truncated);
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => {
                return Err(if filled == 0 {
                    FrameError::Idle
                } else {
                    FrameError::PartialTimeout
                });
            }
            Err(e) => return Err(FrameError::Io(e)),
        }
    }

    let length = u32::from_be_bytes(len_buf) as usize;
    if length == 0 {
        return Err(FrameError::InvalidLength(0));
    }
    if length > max_len {
        return Err(FrameError::TooLarge {
            length,
            max: max_len,
        });
    }

    let mut payload = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        match reader.read(&mut payload[got..]) {
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => return Err(FrameError::PartialTimeout),
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    Ok(Some(payload))
}

/// Writes one length-prefixed frame and flushes the writer.
pub fn write_frame<W: Write>(
    writer: &mut W,
    payload: &[u8],
    max_len: usize,
) -> Result<(), FrameError> {
    if payload.is_empty() {
        return Err(FrameError::InvalidLength(0));
    }
    if payload.len() > max_len {
        return Err(FrameError::TooLarge {
            length: payload.len(),
            max: max_len,
        });
    }
    let header = (payload.len() as u32).to_be_bytes();
    writer
        .write_all(&header)
        .and_then(|_| writer.write_all(payload))
        .and_then(|_| writer.flush())
        .map_err(FrameError::Io)
}

/// Serializes a value as JSON and writes it as a frame.
pub fn write_json_frame<W: Write, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_len: usize,
) -> Result<(), FrameError> {
    let payload = serde_json::to_vec(value).map_err(|e| FrameError::Json(e.to_string()))?;
    write_frame(writer, &payload, max_len)
}

/// Reads one frame and decodes it as JSON into `T`.
pub fn read_json_frame<R: Read, T: DeserializeOwned>(
    reader: &mut R,
    max_len: usize,
) -> Result<Option<T>, FrameError> {
    let Some(payload) = read_frame(reader, max_len)? else {
        return Ok(None);
    };
    if std::str::from_utf8(&payload).is_err() {
        return Err(FrameError::Utf8);
    }
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|e| FrameError::Json(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn roundtrip_within_limit() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"{\"a\":1}", 64).unwrap();
        assert_eq!(buf, framed(b"{\"a\":1}"));
        let mut cursor = Cursor::new(buf);
        let payload = read_frame(&mut cursor, 64).unwrap().unwrap();
        assert_eq!(payload, b"{\"a\":1}");
        assert!(read_frame(&mut cursor, 64).unwrap().is_none());
    }

    #[test]
    fn rejects_oversized_length_from_header_alone() {
        let mut cursor = Cursor::new(((MAX_FRAME_BYTES + 1) as u32).to_be_bytes().to_vec());
        let err = read_frame(&mut cursor, MAX_FRAME_BYTES).unwrap_err();
        match err {
            FrameError::TooLarge { length, max } => {
                assert_eq!(length, MAX_FRAME_BYTES + 1);
                assert_eq!(max, MAX_FRAME_BYTES);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // Nothing beyond the 4-byte header was consumed.
        assert_eq!(cursor.position(), 4);
    }

    #[test]
    fn rejects_zero_length_frame() {
        let mut cursor = Cursor::new(vec![0u8; 4]);
        match read_frame(&mut cursor, 64) {
            Err(FrameError::InvalidLength(0)) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn eof_at_boundary_is_none_and_mid_frame_is_truncated() {
        let mut empty = Cursor::new(Vec::new());
        assert!(read_frame(&mut empty, 64).unwrap().is_none());

        let mut partial_header = Cursor::new(vec![0u8, 0u8]);
        assert!(matches!(
            read_frame(&mut partial_header, 64),
            Err(FrameError::Truncated)
        ));

        let mut partial_body = Cursor::new(framed(b"hello")[..7].to_vec());
        assert!(matches!(
            read_frame(&mut partial_body, 64),
            Err(FrameError::Truncated)
        ));
    }

    #[test]
    fn json_decode_rejects_bad_utf8_and_bad_json() {
        let bad_utf8 = framed(&[0xff, 0xfe, 0xfd]);
        let mut cursor = Cursor::new(bad_utf8);
        assert!(matches!(
            read_json_frame::<_, serde_json::Value>(&mut cursor, 64),
            Err(FrameError::Utf8)
        ));

        let mut cursor = Cursor::new(framed(b"not-json"));
        assert!(matches!(
            read_json_frame::<_, serde_json::Value>(&mut cursor, 64),
            Err(FrameError::Json(_))
        ));
    }

    #[test]
    fn write_rejects_oversized_payload() {
        let mut buf = Vec::new();
        let err = write_frame(&mut buf, &[b'x'; 8], 4).unwrap_err();
        assert!(matches!(err, FrameError::TooLarge { length: 8, max: 4 }));
        assert!(buf.is_empty());
    }
}
