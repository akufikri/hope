//! Blocking Unix socket client for protocol v1. Small helper used by the CLI
//! wrapper and tests; all protocol calls are explicit.

use std::collections::VecDeque;
use std::fmt;
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::frame::{read_frame, write_frame, FrameError, MAX_FRAME_BYTES};
use crate::protocol::{self, Event, Request, RpcError, ServerMessage, PROTOCOL_VERSION};

#[derive(Debug)]
pub enum ClientError {
    Io(std::io::Error),
    Frame(FrameError),
    Protocol(String),
    Timeout,
    Closed,
    Rpc(RpcError),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "io error: {e}"),
            ClientError::Frame(e) => write!(f, "frame error: {e}"),
            ClientError::Protocol(msg) => write!(f, "protocol error: {msg}"),
            ClientError::Timeout => write!(f, "timed out waiting for server"),
            ClientError::Closed => write!(f, "connection closed by server"),
            ClientError::Rpc(e) => write!(f, "{}: {}", e.code, e.message),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        ClientError::Io(e)
    }
}

impl From<FrameError> for ClientError {
    fn from(e: FrameError) -> Self {
        ClientError::Frame(e)
    }
}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    pending_events: VecDeque<Event>,
}

/// Process-wide request id sequence so distinct `Client` instances in the same
/// process never reuse an id (the server keys idempotency by uid + request id).
static NEXT_REQUEST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Client {
    pub fn connect(path: &Path) -> std::io::Result<Client> {
        let stream = UnixStream::connect(path)?;
        let writer = stream.try_clone()?;
        Ok(Client {
            reader: BufReader::new(stream),
            writer,
            pending_events: VecDeque::new(),
        })
    }

    /// Connects and performs the `hello` handshake.
    pub fn connect_hello(path: &Path) -> Result<Client, ClientError> {
        let mut client = Client::connect(path)?;
        client.hello()?;
        Ok(client)
    }

    pub fn next_request_id(&mut self) -> String {
        let seq = NEXT_REQUEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        format!("req-{}-{}", std::process::id(), seq)
    }

    pub fn hello(&mut self) -> Result<Value, ClientError> {
        self.request(
            protocol::METHOD_HELLO,
            json!({
                "client": "hope-ipc-client",
                "protocol_version": PROTOCOL_VERSION,
                "capabilities": ["stdio-json-frames"],
            }),
        )
    }

    /// Sends a request with an auto-generated request id. Returns the result
    /// value on success or `ClientError::Rpc` for a protocol-level error.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let request_id = self.next_request_id();
        match self.request_with_id(&request_id, method, params)? {
            Ok(value) => Ok(value),
            Err(err) => Err(ClientError::Rpc(err)),
        }
    }

    /// Sends a request with an explicit request id. Returns the RPC outcome
    /// separately from transport errors so callers can inspect error codes.
    pub fn request_with_id(
        &mut self,
        request_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Result<Value, RpcError>, ClientError> {
        let request = Request::new(request_id, method, params);
        self.send_request_raw(&request)?;
        loop {
            match self.read_message(None)? {
                ServerMessage::Response(response) => {
                    if response.request_id != request_id {
                        return Err(ClientError::Protocol(format!(
                            "response request_id {:?} does not match {:?}",
                            response.request_id, request_id
                        )));
                    }
                    return match (response.result, response.error) {
                        (Some(value), None) => Ok(Ok(value)),
                        (None, Some(err)) => Ok(Err(err.into())),
                        _ => Err(ClientError::Protocol(
                            "response must carry exactly one of result or error".to_string(),
                        )),
                    };
                }
                ServerMessage::Event(event) => self.pending_events.push_back(event),
            }
        }
    }

    /// Sends a request built by the caller (e.g. to test version mismatch).
    pub fn send_request_raw(&mut self, request: &Request) -> Result<(), ClientError> {
        let payload = serde_json::to_vec(request)
            .map_err(|e| ClientError::Protocol(format!("serialize request: {e}")))?;
        write_frame(&mut self.writer, &payload, MAX_FRAME_BYTES)?;
        Ok(())
    }

    /// Writes arbitrary bytes to the socket (protocol abuse tests).
    pub fn send_bytes(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Reads the next framed server message with an optional timeout.
    pub fn read_message(&mut self, timeout: Option<Duration>) -> Result<ServerMessage, ClientError> {
        if let Some(t) = timeout {
            // On macOS setsockopt(SO_RCVTIMEO) can fail with EINVAL once the
            // peer has closed; ignore it and let the read report EOF/timeout.
            let _ = t;
            self.reader.get_ref().set_read_timeout(Some(t)).ok();
        }
        let result = read_frame(&mut self.reader, MAX_FRAME_BYTES);
        if timeout.is_some() {
            let _ = self.reader.get_ref().set_read_timeout(None);
        }
        match result {
            Ok(Some(payload)) => {
                let value: Value = serde_json::from_slice(&payload)
                    .map_err(|e| ClientError::Protocol(format!("invalid JSON from server: {e}")))?;
                let message = ServerMessage::from_value(value)?;
                Ok(message)
            }
            Ok(None) => Err(ClientError::Closed),
            Err(FrameError::Idle) | Err(FrameError::PartialTimeout) => Err(ClientError::Timeout),
            Err(FrameError::Io(e)) => Err(ClientError::Io(e)),
            Err(e) => Err(ClientError::Frame(e)),
        }
    }

    /// Reads the next event, buffering any events seen while waiting for a
    /// prior response.
    pub fn recv_event(&mut self, timeout: Option<Duration>) -> Result<Event, ClientError> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(event);
        }
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        loop {
            let remaining = match deadline {
                Some(d) => {
                    let now = std::time::Instant::now();
                    if now >= d {
                        return Err(ClientError::Timeout);
                    }
                    Some(d - now)
                }
                None => None,
            };
            match self.read_message(remaining)? {
                ServerMessage::Event(event) => return Ok(event),
                ServerMessage::Response(_) => {
                    // Unsolicited response (no outstanding call); ignore.
                    continue;
                }
            }
        }
    }

    pub fn pending_event_count(&self) -> usize {
        self.pending_events.len()
    }
}
