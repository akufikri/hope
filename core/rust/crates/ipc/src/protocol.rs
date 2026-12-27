//! Protocol v1 message types.
//!
//! Request:  `{"version":1,"request_id":"...","method":"...","params":{...}}`
//! Response: `{"version":1,"request_id":"...","result":{...}}`
//!           or `{"version":1,"request_id":"...","error":{"code":"...","message":"..."}}`
//! Event:    `{"version":1,"session_id":"..."|null,"sequence":N,"type":"...","payload":{...}}`

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::frame::FrameError;

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_REQUEST_ID_BYTES: usize = 128;
pub const MAX_METHOD_BYTES: usize = 64;

/// Error codes shared across the protocol and the Rust core.
pub mod codes {
    pub const PROTOCOL_MISMATCH: &str = "HOPE_PROTOCOL_MISMATCH";
    pub const PARSE_ERROR: &str = "HOPE_PARSE_ERROR";
    pub const FRAME_TOO_LARGE: &str = "HOPE_FRAME_TOO_LARGE";
    pub const FRAME_INVALID: &str = "HOPE_FRAME_INVALID";
    pub const HANDSHAKE_REQUIRED: &str = "HOPE_HANDSHAKE_REQUIRED";
    pub const REQUEST_INVALID: &str = "HOPE_REQUEST_INVALID";
    pub const UNKNOWN_METHOD: &str = "HOPE_UNKNOWN_METHOD";
    pub const SESSION_NOT_FOUND: &str = "HOPE_SESSION_NOT_FOUND";
    pub const INVALID_STATE: &str = "HOPE_INVALID_STATE";
    pub const WORKSPACE_BUSY: &str = "HOPE_WORKSPACE_BUSY";
    pub const UNSUPPORTED_PROJECT: &str = "HOPE_UNSUPPORTED_PROJECT";
    pub const BUDGET_INSUFFICIENT: &str = "HOPE_BUDGET_INSUFFICIENT";
    pub const PRESSURE_WAIT: &str = "HOPE_PRESSURE_WAIT";
    pub const STALE_SNAPSHOT: &str = "HOPE_STALE_SNAPSHOT";
    pub const CAPACITY_UNKNOWN: &str = "HOPE_CAPACITY_UNKNOWN";
    pub const POLICY_UNAVAILABLE: &str = "HOPE_POLICY_UNAVAILABLE";
    pub const TOOLCHAIN_MISSING: &str = "HOPE_TOOLCHAIN_MISSING";
    pub const BUILD_FAILED: &str = "HOPE_BUILD_FAILED";
    pub const VERIFY_FAILED: &str = "HOPE_VERIFY_FAILED";
    pub const CANCELLED: &str = "HOPE_CANCELLED";
    pub const INTERNAL: &str = "HOPE_INTERNAL";
}

pub const METHOD_HELLO: &str = "hello";
pub const METHOD_SESSION_SUBMIT: &str = "session.submit";
pub const METHOD_SESSION_LIST: &str = "session.list";
pub const METHOD_SESSION_STATUS: &str = "session.status";
pub const METHOD_SESSION_PAUSE: &str = "session.pause";
pub const METHOD_SESSION_RESUME: &str = "session.resume";
pub const METHOD_SESSION_CANCEL: &str = "session.cancel";
pub const METHOD_GOVERNOR_SNAPSHOT: &str = "governor.snapshot";
pub const METHOD_GOVERNOR_SET: &str = "governor.set";
pub const METHOD_TOOLCHAIN_REPORT: &str = "toolchain.report";
pub const METHOD_CACHE_STATS: &str = "cache.stats";
pub const METHOD_CACHE_CLEAR: &str = "cache.clear";
pub const METHOD_REPORT_GET: &str = "report.get";
pub const METHOD_EVENTS_SUBSCRIBE: &str = "events.subscribe";
pub const METHOD_PROJECT_PLAN: &str = "project.plan";
pub const METHOD_ARTIFACT_VERIFY: &str = "artifact.verify";
pub const METHOD_SESSION_SET_PRIORITY: &str = "session.set_priority";
pub const METHOD_EVENTS_PRUNE: &str = "events.prune";
pub const METHOD_RECOVERY_CLEANUP: &str = "recovery.cleanup";
pub const METHOD_CACHE_GC: &str = "cache.gc";
pub const METHOD_GOVERNOR_RESET: &str = "governor.reset";

/// Public request methods handled by the coordinator.
pub const REQUEST_METHODS: &[&str] = &[
    METHOD_HELLO,
    METHOD_SESSION_SUBMIT,
    METHOD_SESSION_LIST,
    METHOD_SESSION_STATUS,
    METHOD_SESSION_PAUSE,
    METHOD_SESSION_RESUME,
    METHOD_SESSION_CANCEL,
    METHOD_GOVERNOR_SNAPSHOT,
    METHOD_GOVERNOR_SET,
    METHOD_TOOLCHAIN_REPORT,
    METHOD_CACHE_STATS,
    METHOD_CACHE_CLEAR,
    METHOD_REPORT_GET,
    METHOD_EVENTS_SUBSCRIBE,
    METHOD_PROJECT_PLAN,
    METHOD_ARTIFACT_VERIFY,
    METHOD_SESSION_SET_PRIORITY,
    METHOD_EVENTS_PRUNE,
    METHOD_RECOVERY_CLEANUP,
    METHOD_CACHE_GC,
    METHOD_GOVERNOR_RESET,
];

/// Methods that turn a connection into an event stream after the reply.
pub fn is_streaming_method(method: &str) -> bool {
    method == METHOD_EVENTS_SUBSCRIBE
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub version: u16,
    pub request_id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    pub fn new(request_id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Request {
            version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Server-side error convertible into a protocol error payload.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        RpcError {
            code: code.to_string(),
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

impl From<ErrorPayload> for RpcError {
    fn from(payload: ErrorPayload) -> Self {
        RpcError {
            code: payload.code,
            message: payload.message,
            data: payload.data,
        }
    }
}

impl From<RpcError> for ErrorPayload {
    fn from(err: RpcError) -> Self {
        ErrorPayload {
            code: err.code,
            message: err.message,
            data: err.data,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub version: u16,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
}

impl Response {
    pub fn ok(request_id: impl Into<String>, result: Value) -> Self {
        Response {
            version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            result: Some(result),
            error: None,
        }
    }

    pub fn err(request_id: impl Into<String>, error: RpcError) -> Self {
        Response {
            version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            result: None,
            error: Some(error.into()),
        }
    }

    /// A response carries exactly one of `result` or `error`.
    pub fn is_well_formed(&self) -> bool {
        self.result.is_some() != self.error.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub version: u16,
    #[serde(default)]
    pub session_id: Option<String>,
    pub sequence: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: Value,
}

impl Event {
    pub fn new(session_id: Option<String>, sequence: u64, kind: impl Into<String>, payload: Value) -> Self {
        Event {
            version: PROTOCOL_VERSION,
            session_id,
            sequence,
            kind: kind.into(),
            payload,
        }
    }
}

/// Anything a server writes to a client.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    Response(Response),
    Event(Event),
}

impl ServerMessage {
    pub fn from_value(value: Value) -> Result<Self, FrameError> {
        let obj = value.as_object().ok_or_else(|| {
            FrameError::Json("message must be a JSON object".to_string())
        })?;
        if obj.contains_key("request_id") {
            let response: Response = serde_json::from_value(value)
                .map_err(|e| FrameError::Json(e.to_string()))?;
            if response.version != PROTOCOL_VERSION {
                return Err(FrameError::Json(format!(
                    "unsupported response version {}",
                    response.version
                )));
            }
            if !response.is_well_formed() {
                return Err(FrameError::Json(
                    "response must contain exactly one of result or error".to_string(),
                ));
            }
            Ok(ServerMessage::Response(response))
        } else if obj.contains_key("sequence") && obj.contains_key("type") {
            let event: Event =
                serde_json::from_value(value).map_err(|e| FrameError::Json(e.to_string()))?;
            if event.version != PROTOCOL_VERSION {
                return Err(FrameError::Json(format!(
                    "unsupported event version {}",
                    event.version
                )));
            }
            Ok(ServerMessage::Event(event))
        } else {
            Err(FrameError::Json(
                "message is neither a response nor an event".to_string(),
            ))
        }
    }
}

/// Validates request envelope fields (not the version, which the server checks
/// separately so it can report a protocol mismatch).
pub fn validate_request(request: &Request) -> Result<(), RpcError> {
    if request.request_id.is_empty() {
        return Err(RpcError::new(
            codes::REQUEST_INVALID,
            "request_id must not be empty",
        ));
    }
    if request.request_id.len() > MAX_REQUEST_ID_BYTES {
        return Err(RpcError::new(
            codes::REQUEST_INVALID,
            format!("request_id exceeds {MAX_REQUEST_ID_BYTES} bytes"),
        ));
    }
    if request.request_id.chars().any(|c| c.is_control()) {
        return Err(RpcError::new(
            codes::REQUEST_INVALID,
            "request_id must not contain control characters",
        ));
    }
    if request.method.is_empty() || request.method.len() > MAX_METHOD_BYTES {
        return Err(RpcError::new(
            codes::REQUEST_INVALID,
            "method must be 1..=64 bytes",
        ));
    }
    if !request.params.is_null() && !request.params.is_object() {
        return Err(RpcError::new(
            codes::REQUEST_INVALID,
            "params must be a JSON object",
        ));
    }
    Ok(())
}

/// Decodes a request frame payload.
pub fn decode_request(payload: &[u8]) -> Result<Request, FrameError> {
    if std::str::from_utf8(payload).is_err() {
        return Err(FrameError::Utf8);
    }
    serde_json::from_slice::<Request>(payload).map_err(|e| FrameError::Json(e.to_string()))
}

/// Convenience constructor for an error response.
pub fn error_response(request_id: impl Into<String>, code: &str, message: impl Into<String>) -> Response {
    Response::err(request_id, RpcError::new(code, message))
}

/// Empty JSON object, used as default params.
pub fn empty_params() -> Value {
    json!({})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        let req = Request::new("r-1", METHOD_SESSION_SUBMIT, json!({"workspace": "/tmp/x"}));
        let text = serde_json::to_string(&req).unwrap();
        assert!(text.contains("\"method\":\"session.submit\""));
        let back: Request = serde_json::from_str(&text).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn response_rejects_both_result_and_error() {
        let bad = json!({
            "version": 1,
            "request_id": "r",
            "result": {},
            "error": {"code": "X", "message": "y"}
        });
        assert!(ServerMessage::from_value(bad).is_err());
        let neither = json!({"version": 1, "request_id": "r"});
        assert!(ServerMessage::from_value(neither).is_err());
    }

    #[test]
    fn server_message_distinguishes_response_and_event() {
        let ok = ServerMessage::from_value(json!({
            "version": 1, "request_id": "r", "result": {"a": 1}
        }))
        .unwrap();
        assert!(matches!(ok, ServerMessage::Response(_)));
        let ev = ServerMessage::from_value(json!({
            "version": 1, "session_id": null, "sequence": 7,
            "type": "governor.pressure_changed", "payload": {"state": "normal"}
        }))
        .unwrap();
        match ev {
            ServerMessage::Event(e) => {
                assert_eq!(e.sequence, 7);
                assert_eq!(e.kind, "governor.pressure_changed");
                assert!(e.session_id.is_none());
            }
            _ => panic!("expected event"),
        }
    }

    #[test]
    fn validate_request_limits() {
        let mut req = Request::new("ok", METHOD_HELLO, json!({}));
        assert!(validate_request(&req).is_ok());
        req.request_id = String::new();
        assert_eq!(validate_request(&req).unwrap_err().code, codes::REQUEST_INVALID);
        req.request_id = "x".repeat(MAX_REQUEST_ID_BYTES + 1);
        assert_eq!(validate_request(&req).unwrap_err().code, codes::REQUEST_INVALID);
        req.request_id = "ok".into();
        req.params = json!([1, 2, 3]);
        assert_eq!(validate_request(&req).unwrap_err().code, codes::REQUEST_INVALID);
    }
}
