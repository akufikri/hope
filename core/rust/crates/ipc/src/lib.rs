//! Hope local IPC protocol v1: framing, message types, Unix socket server and
//! blocking client.
//!
//! See `docs/IPC-PROTOCOL.md` and `docs/SECURITY.md` for the invariants this
//! crate implements:
//! - Unix domain socket in a private directory, socket mode 0600, peer
//!   credential check against the server's effective uid, no TCP listener.
//! - 4-byte big-endian length + UTF-8 JSON, max 1 MiB, oversized/malformed
//!   frames rejected before dispatch.
//! - Version handshake (`hello`) with fail-closed behavior on mismatch.
//! - Request idempotency keyed by (peer uid, request id) with a bounded cache.
//! - Bounded event fan-out; slow subscribers are dropped, never awaited.

pub mod bus;
pub mod client;
pub mod frame;
pub mod protocol;
pub mod server;

pub use bus::EventBus;
pub use client::{Client, ClientError};
pub use frame::{
    read_frame, read_json_frame, write_frame, write_json_frame, FrameError, MAX_FRAME_BYTES,
};
pub use protocol::{
    codes, is_streaming_method, Event, Request, Response, RpcError, ServerMessage,
    PROTOCOL_VERSION,
};
pub use server::{
    peer_uid, ActivityHook, EventFilter, Handler, HandlerOutcome, Server, ServerConfig, StreamReply,
};
