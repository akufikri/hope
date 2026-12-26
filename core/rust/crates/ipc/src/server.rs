//! Unix domain socket server for the local IPC protocol.
//!
//! Transport rules: the socket lives in a private (0700) directory supplied by
//! the caller and is chmodded to 0600 on bind; every accepted connection has
//! its peer credentials checked against the server's effective uid; there is
//! no TCP listener. Malformed/oversized/version-mismatched input is rejected
//! before dispatch.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::frame::{read_frame, write_frame, FrameError, MAX_FRAME_BYTES};
use crate::protocol::{
    self, codes, decode_request, validate_request, Event, Request, Response, RpcError,
    PROTOCOL_VERSION,
};

pub type ActivityHook = Arc<dyn Fn() + Send + Sync>;
pub type EventFilter = Box<dyn Fn(&Event) -> bool + Send + 'static>;

/// A successful reply that turns the connection into an event stream.
pub struct StreamReply {
    /// Included in the normal response frame sent before any event.
    pub result: Value,
    /// Events replayed from the journal before live events.
    pub backlog: Vec<Event>,
    /// Live events from the bus.
    pub receiver: mpsc::Receiver<Event>,
    /// Optional filter applied to live events (backlog is already filtered).
    pub filter: Option<EventFilter>,
}

pub enum HandlerOutcome {
    Reply(Result<Value, RpcError>),
    Stream(Result<StreamReply, RpcError>),
}

impl std::fmt::Debug for StreamReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamReply")
            .field("result", &self.result)
            .field("backlog_len", &self.backlog.len())
            .field("has_filter", &self.filter.is_some())
            .finish()
    }
}

/// Backend request handler. Implementations own validation and state changes.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, request: Request) -> HandlerOutcome;
}

pub struct ServerConfig {
    /// Effective frame limit; clamped to `MAX_FRAME_BYTES`.
    pub max_frame_bytes: usize,
    pub max_connections: usize,
    pub idempotency_capacity: usize,
    /// How long a partially received frame may stall before the connection is
    /// dropped. Idle connections at a frame boundary are not closed by this.
    pub partial_frame_timeout: Duration,
    /// Upper bound for a single socket write (slow subscribers cannot pin a
    /// writer thread forever).
    pub write_timeout: Duration,
    /// Require a successful `hello` before any other method.
    pub handshake_required: bool,
    pub activity_hook: Option<ActivityHook>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            max_frame_bytes: MAX_FRAME_BYTES,
            max_connections: 64,
            idempotency_capacity: 256,
            partial_frame_timeout: Duration::from_secs(5),
            write_timeout: Duration::from_secs(5),
            handshake_required: true,
            activity_hook: None,
        }
    }
}

struct IdempotencyCache {
    capacity: usize,
    map: HashMap<(u32, String), Response>,
    order: VecDeque<(u32, String)>,
}

impl IdempotencyCache {
    fn new(capacity: usize) -> Self {
        IdempotencyCache {
            capacity,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn lookup(&self, uid: u32, request_id: &str) -> Option<Response> {
        self.map.get(&(uid, request_id.to_string())).cloned()
    }

    fn insert(&mut self, uid: u32, request_id: &str, response: Response) {
        if self.capacity == 0 {
            return;
        }
        let key = (uid, request_id.to_string());
        if self.map.contains_key(&key) {
            return;
        }
        while self.order.len() >= self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, response);
    }
}

pub struct Server {
    path: PathBuf,
    listener: UnixListener,
    handler: Arc<dyn Handler>,
    config: ServerConfig,
    effective_max_frame: usize,
    cache: Mutex<IdempotencyCache>,
    connections: Arc<AtomicUsize>,
    bound_uid: libc::uid_t,
}

impl Server {
    /// Binds the socket path and applies 0600 permissions. Fails if the path
    /// already exists; the caller must safely remove a stale socket first.
    pub fn bind(
        path: &Path,
        mut config: ServerConfig,
        handler: Arc<dyn Handler>,
    ) -> io::Result<Arc<Server>> {
        config.max_frame_bytes = config.max_frame_bytes.min(MAX_FRAME_BYTES).max(1);
        let listener = UnixListener::bind(path)?;
        if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(path);
            return Err(e);
        }
        listener.set_nonblocking(true)?;
        let cache = IdempotencyCache::new(config.idempotency_capacity);
        let effective_max_frame = config.max_frame_bytes;
        Ok(Arc::new(Server {
            path: path.to_path_buf(),
            listener,
            handler,
            config,
            effective_max_frame,
            cache: Mutex::new(cache),
            connections: Arc::new(AtomicUsize::new(0)),
            bound_uid: unsafe { libc::geteuid() },
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Accepts all pending connections without blocking. Returns how many
    /// connections were accepted.
    pub fn accept_ready(self: &Arc<Self>) -> io::Result<usize> {
        let mut accepted = 0;
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    accepted += 1;
                    self.spawn_connection(stream);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(accepted),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Hands an accepted stream to a connection thread. Connections are
    /// rejected (closed) when the configured limit is reached or the peer uid
    /// does not match the server's effective uid.
    pub fn spawn_connection(self: &Arc<Self>, stream: UnixStream) {
        let slot = self.connections.try_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |n| {
                if n < self.config.max_connections {
                    Some(n + 1)
                } else {
                    None
                }
            },
        );
        if slot.is_err() {
            return;
        }
        let _ = stream.set_nonblocking(false);
        let server = Arc::clone(self);
        thread::spawn(move || {
            let _guard = ConnGuard(Arc::clone(&server.connections));
            connection_loop(server, stream);
        });
    }

    /// Removes the socket file (best effort).
    pub fn remove_socket(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Reads the effective uid of the peer at the other end of a Unix socket.
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "macos")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let r = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credential check unsupported on this platform",
        ))
    }
}

fn safe_request_id(request_id: &str) -> String {
    if !request_id.is_empty()
        && request_id.len() <= protocol::MAX_REQUEST_ID_BYTES
        && !request_id.chars().any(|c| c.is_control())
    {
        request_id.to_string()
    } else {
        String::new()
    }
}

fn send_message<W: Write, T: Serialize>(writer: &Arc<Mutex<W>>, message: &T) -> bool {
    let Ok(payload) = serde_json::to_vec(message) else {
        return false;
    };
    let Ok(mut guard) = writer.lock() else {
        return false;
    };
    write_frame(&mut *guard, &payload, MAX_FRAME_BYTES).is_ok()
}

fn send_response(write_half: &Arc<Mutex<UnixStream>>, response: &Response) -> bool {
    send_message(write_half, response)
}

fn frame_error_response(err: FrameError) -> Response {
    match err {
        FrameError::TooLarge { length, max } => Response::err(
            String::new(),
            RpcError::new(
                codes::FRAME_TOO_LARGE,
                format!("frame length {length} exceeds limit {max}"),
            ),
        ),
        FrameError::InvalidLength(n) => Response::err(
            String::new(),
            RpcError::new(
                codes::FRAME_INVALID,
                format!("invalid frame length {n}"),
            ),
        ),
        FrameError::Utf8 | FrameError::Json(_) => Response::err(
            String::new(),
            RpcError::new(codes::PARSE_ERROR, "malformed protocol frame"),
        ),
        other => Response::err(
            String::new(),
            RpcError::new(codes::PARSE_ERROR, other.to_string()),
        ),
    }
}

fn connection_loop(server: Arc<Server>, stream: UnixStream) {
    match peer_uid(&stream) {
        Ok(uid) if uid == server.bound_uid => {}
        _ => return,
    }
    let _ = stream.set_read_timeout(Some(server.config.partial_frame_timeout));
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let _ = write_half.set_write_timeout(Some(server.config.write_timeout));
    let shutdown_handle = match write_half.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    if let Some(hook) = &server.config.activity_hook {
        hook();
    }
    let writer = Arc::new(Mutex::new(write_half));
    let mut reader = BufReader::new(stream);
    let mut handshaked = false;
    let max_frame = server.effective_max_frame;

    loop {
        match read_frame(&mut reader, max_frame) {
            Ok(None) => break,
            Ok(Some(payload)) => {
                if let Some(hook) = &server.config.activity_hook {
                    hook();
                }
                let request = match decode_request(&payload) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = send_response(&writer, &frame_error_response(err));
                        break;
                    }
                };
                if request.version != PROTOCOL_VERSION {
                    let resp = Response::err(
                        safe_request_id(&request.request_id),
                        RpcError::new(
                            codes::PROTOCOL_MISMATCH,
                            format!(
                                "client protocol version {} is not supported (server speaks {})",
                                request.version, PROTOCOL_VERSION
                            ),
                        ),
                    );
                    let _ = send_response(&writer, &resp);
                    break;
                }
                if let Err(err) = validate_request(&request) {
                    let resp = Response::err(String::new(), err);
                    if !send_response(&writer, &resp) {
                        break;
                    }
                    continue;
                }
                let method = request.method.clone();
                let request_id = request.request_id.clone();
                if server.config.handshake_required
                    && !handshaked
                    && method != protocol::METHOD_HELLO
                {
                    let resp = Response::err(
                        request_id,
                        RpcError::new(
                            codes::HANDSHAKE_REQUIRED,
                            "send hello before other methods",
                        ),
                    );
                    if !send_response(&writer, &resp) {
                        break;
                    }
                    continue;
                }
                let cacheable = method != protocol::METHOD_HELLO;
                if cacheable {
                    if let Some(cached) =
                        server.cache.lock().unwrap_or_else(|e| e.into_inner()).lookup(
                            server.bound_uid,
                            &request_id,
                        )
                    {
                        if !send_response(&writer, &cached) {
                            break;
                        }
                        continue;
                    }
                }
                match server.handler.handle(request) {
                    HandlerOutcome::Reply(result) => {
                        let resp = match result {
                            Ok(value) => Response::ok(request_id.clone(), value),
                            Err(err) => Response::err(request_id.clone(), err),
                        };
                        if cacheable && resp.result.is_some() {
                            server.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
                                server.bound_uid,
                                &request_id,
                                resp.clone(),
                            );
                        }
                        if method == protocol::METHOD_HELLO && resp.result.is_some() {
                            handshaked = true;
                        }
                        if !send_response(&writer, &resp) {
                            break;
                        }
                    }
                    HandlerOutcome::Stream(Ok(reply)) => {
                        let resp = Response::ok(request_id, reply.result.clone());
                        if !send_response(&writer, &resp) {
                            break;
                        }
                        let writer = Arc::clone(&writer);
                        let shutdown = shutdown_handle.try_clone().ok();
                        thread::spawn(move || stream_events(writer, reply, shutdown));
                    }
                    HandlerOutcome::Stream(Err(err)) => {
                        let resp = Response::err(request_id, err);
                        if !send_response(&writer, &resp) {
                            break;
                        }
                    }
                }
            }
            Err(FrameError::Idle) => continue,
            Err(err @ (FrameError::TooLarge { .. } | FrameError::InvalidLength(_))) => {
                // Rejected from the header alone; the stream is out of sync so
                // report the error and close this connection.
                let _ = send_response(&writer, &frame_error_response(err));
                break;
            }
            Err(FrameError::PartialTimeout) | Err(FrameError::Truncated) => break,
            Err(_) => break,
        }
    }
    let _ = shutdown_handle.shutdown(Shutdown::Both);
}

fn stream_events(
    writer: Arc<Mutex<UnixStream>>,
    reply: StreamReply,
    shutdown: Option<UnixStream>,
) {
    let write_event = |event: &Event| -> bool {
        let Ok(payload) = serde_json::to_vec(event) else {
            return false;
        };
        let Ok(mut guard) = writer.lock() else {
            return false;
        };
        write_frame(&mut *guard, &payload, MAX_FRAME_BYTES).is_ok()
    };
    for event in &reply.backlog {
        if !write_event(event) {
            if let Some(s) = &shutdown {
                let _ = s.shutdown(Shutdown::Both);
            }
            return;
        }
    }
    loop {
        match reply.receiver.recv() {
            Ok(event) => {
                if let Some(filter) = &reply.filter {
                    if !filter(&event) {
                        continue;
                    }
                }
                if !write_event(&event) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if let Some(s) = &shutdown {
        let _ = s.shutdown(Shutdown::Both);
    }
}
