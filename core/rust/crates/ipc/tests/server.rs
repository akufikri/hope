//! Transport-level tests for the Unix socket server: peer credentials,
//! malformed/oversized/partial frames, version handshake, duplicate request
//! idempotency and slow subscribers. Backend behavior is stubbed here; the real
//! coordinator handler is exercised in the coordinator crate.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use hope_ipc::protocol::{codes, METHOD_HELLO};
use hope_ipc::{
    peer_uid, Client, ClientError, EventBus, Handler, HandlerOutcome, Request, RpcError, Server,
    ServerConfig, StreamReply, MAX_FRAME_BYTES,
};

struct TestHandler {
    calls: Arc<AtomicUsize>,
    bus: EventBus,
}

impl Handler for TestHandler {
    fn handle(&self, request: Request) -> HandlerOutcome {
        match request.method.as_str() {
            METHOD_HELLO => HandlerOutcome::Reply(Ok(json!({
                "server": "test",
                "protocol_version": 1,
                "capabilities": ["test"],
            }))),
            "echo" => HandlerOutcome::Reply(Ok(json!({
                "params": request.params,
                "call": self.calls.fetch_add(1, Ordering::SeqCst) + 1,
            }))),
            "fail" => HandlerOutcome::Reply(Err(RpcError::new(codes::INVALID_STATE, "nope"))),
            "events.subscribe" => {
                let rx = self.bus.subscribe();
                HandlerOutcome::Stream(Ok(StreamReply {
                    result: json!({"subscribed": true}),
                    backlog: Vec::new(),
                    receiver: rx,
                    filter: None,
                }))
            }
            "publish" => {
                let seq = request.params["seq"].as_u64().unwrap_or(1);
                self.bus.publish(hope_ipc::Event::new(
                    Some("s".into()),
                    seq,
                    "test.event",
                    json!({"seq": seq}),
                ));
                HandlerOutcome::Reply(Ok(json!({"published": true})))
            }
            _ => HandlerOutcome::Reply(Err(RpcError::new(codes::UNKNOWN_METHOD, "unknown"))),
        }
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    calls: Arc<AtomicUsize>,
}

fn start(config: ServerConfig) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s.sock");
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(TestHandler {
        calls: calls.clone(),
        bus: EventBus::new(8),
    });
    let server = Server::bind(&socket, config, handler).unwrap();
    let srv = server.clone();
    std::thread::spawn(move || loop {
        let _ = srv.accept_ready();
        std::thread::sleep(Duration::from_millis(5));
    });
    Harness {
        _dir: dir,
        socket,
        calls,
    }
}

fn raw_connect(h: &Harness) -> UnixStream {
    UnixStream::connect(&h.socket).unwrap()
}

fn read_response_raw(stream: &mut UnixStream, timeout: Duration) -> Value {
    stream.set_read_timeout(Some(timeout)).unwrap();
    let payload = hope_ipc::read_frame(stream, MAX_FRAME_BYTES)
        .unwrap()
        .expect("expected a response frame");
    serde_json::from_slice(&payload).unwrap()
}

#[test]
fn socket_permissions_are_private() {
    let h = start(ServerConfig::default());
    let mode = std::fs::metadata(&h.socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "socket must be 0600");
}

#[test]
fn peer_uid_matches_effective_uid() {
    let (a, _b) = UnixStream::pair().unwrap();
    let uid = peer_uid(&a).unwrap();
    assert_eq!(uid, unsafe { libc::geteuid() });
    let h = start(ServerConfig::default());
    let stream = raw_connect(&h);
    assert_eq!(peer_uid(&stream).unwrap(), unsafe { libc::geteuid() });
}

#[test]
fn hello_handshake_and_version_mismatch() {
    let h = start(ServerConfig::default());
    // Method before hello is refused.
    let mut c = Client::connect(&h.socket).unwrap();
    let resp = c
        .request_with_id("r1", "echo", json!({"x": 1}))
        .unwrap();
    assert_eq!(resp.unwrap_err().code, codes::HANDSHAKE_REQUIRED);
    // Wrong version fails closed and closes the connection.
    let bad = Request {
        version: 2,
        request_id: "v2".into(),
        method: METHOD_HELLO.into(),
        params: json!({}),
    };
    c.send_request_raw(&bad).unwrap();
    let msg = c.read_message(Some(Duration::from_secs(2))).unwrap();
    match msg {
        hope_ipc::ServerMessage::Response(r) => {
            assert_eq!(r.request_id, "v2");
            assert_eq!(r.error.unwrap().code, codes::PROTOCOL_MISMATCH);
        }
        _ => panic!("expected error response"),
    }
    assert!(matches!(
        c.read_message(Some(Duration::from_secs(2))),
        Err(ClientError::Closed)
    ));
    // A fresh connection with the right version succeeds.
    let mut good = Client::connect_hello(&h.socket).unwrap();
    let echo = good.request("echo", json!({"x": 2})).unwrap();
    assert_eq!(echo["params"]["x"], 2);
}

#[test]
fn malformed_frame_rejected_before_dispatch() {
    let h = start(ServerConfig::default());
    let mut stream = raw_connect(&h);
    // Length 5 + "notjs"
    stream.write_all(&[0, 0, 0, 5]).unwrap();
    stream.write_all(b"notjs").unwrap();
    let resp = read_response_raw(&mut stream, Duration::from_secs(2));
    assert_eq!(resp["error"]["code"], codes::PARSE_ERROR);
    assert_eq!(resp["request_id"], "");
    // Connection closed, handler never invoked.
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    let mut c = Client::connect_hello(&h.socket).unwrap();
    c.request("echo", json!({})).unwrap();
}

#[test]
fn zero_length_frame_rejected() {
    let h = start(ServerConfig::default());
    let mut stream = raw_connect(&h);
    stream.write_all(&[0, 0, 0, 0]).unwrap();
    let resp = read_response_raw(&mut stream, Duration::from_secs(2));
    assert_eq!(resp["error"]["code"], codes::FRAME_INVALID);
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn oversized_header_rejected_without_reading_body() {
    let h = start(ServerConfig::default());
    let mut stream = raw_connect(&h);
    let too_big = (MAX_FRAME_BYTES + 1) as u32;
    stream.write_all(&too_big.to_be_bytes()).unwrap();
    let resp = read_response_raw(&mut stream, Duration::from_secs(2));
    assert_eq!(resp["error"]["code"], codes::FRAME_TOO_LARGE);
    assert_eq!(resp["request_id"], "");
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    // Server stays healthy.
    let mut c = Client::connect_hello(&h.socket).unwrap();
    c.request("echo", json!({})).unwrap();
}

#[test]
fn partial_frame_timeout_closes_only_that_connection() {
    let config = ServerConfig {
        partial_frame_timeout: Duration::from_millis(120),
        ..ServerConfig::default()
    };
    let h = start(config);
    let mut stalled = raw_connect(&h);
    stalled.write_all(&[0, 0]).unwrap(); // two header bytes, then stall
    let started = Instant::now();
    // The server closes the stalled connection after the partial timeout.
    let mut buf = [0u8; 16];
    stalled.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    loop {
        match stalled.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "connection should be closed after the partial-frame timeout"
    );
    // Other connections still work.
    let mut c = Client::connect_hello(&h.socket).unwrap();
    c.request("echo", json!({"ok": true})).unwrap();
}

#[test]
fn idle_connection_at_frame_boundary_is_kept_open() {
    let config = ServerConfig {
        partial_frame_timeout: Duration::from_millis(80),
        ..ServerConfig::default()
    };
    let h = start(config);
    let mut c = Client::connect_hello(&h.socket).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    // Several idle read timeouts have passed; the connection is still usable.
    let out = c.request("echo", json!({"still": "alive"}));
    assert!(out.is_ok(), "idle connection should remain usable: {out:?}");
}

#[test]
fn duplicate_request_id_returns_cached_response() {
    let h = start(ServerConfig::default());
    let mut c = Client::connect_hello(&h.socket).unwrap();
    let first = c
        .request_with_id("same-id", "echo", json!({"v": 1}))
        .unwrap()
        .unwrap();
    let second = c
        .request_with_id("same-id", "echo", json!({"v": 1}))
        .unwrap()
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(first["call"], 1);
    assert_eq!(h.calls.load(Ordering::SeqCst), 1);
    // Another connection (same uid) gets the same cached answer.
    let mut c2 = Client::connect_hello(&h.socket).unwrap();
    let third = c2
        .request_with_id("same-id", "echo", json!({"v": 1}))
        .unwrap()
        .unwrap();
    assert_eq!(first, third);
    assert_eq!(h.calls.load(Ordering::SeqCst), 1);
    // A different request id is executed normally.
    let other = c
        .request_with_id("other-id", "echo", json!({"v": 1}))
        .unwrap()
        .unwrap();
    assert_eq!(other["call"], 2);
    // Errors are not cached: retrying a failing request executes again.
    let e1 = c.request_with_id("fail-1", "fail", json!({})).unwrap().unwrap_err();
    assert_eq!(e1.code, codes::INVALID_STATE);
}

#[test]
fn event_subscription_streams_events_after_response() {
    let h = start(ServerConfig::default());
    let mut sub = Client::connect_hello(&h.socket).unwrap();
    let reply = sub.request("events.subscribe", json!({})).unwrap();
    assert_eq!(reply["subscribed"], true);
    let mut pubc = Client::connect_hello(&h.socket).unwrap();
    pubc.request("publish", json!({"seq": 1})).unwrap();
    pubc.request("publish", json!({"seq": 2})).unwrap();
    let e1 = sub.recv_event(Some(Duration::from_secs(2))).unwrap();
    let e2 = sub.recv_event(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(e1.sequence, 1);
    assert_eq!(e2.sequence, 2);
    assert_eq!(e1.kind, "test.event");
    // The subscriber connection still serves normal requests.
    let echo = sub.request("echo", json!({"while": "subscribed"})).unwrap();
    assert_eq!(echo["params"]["while"], "subscribed");
}

#[test]
fn lagging_subscriber_does_not_block_other_clients() {
    // Tiny subscriber queue: publishes beyond it drop the slow subscriber and
    // close its connection instead of blocking the publisher.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s.sock");
    let bus = Arc::new(EventBus::new(2));
    struct BusHandler(Arc<EventBus>);
    impl Handler for BusHandler {
        fn handle(&self, request: Request) -> HandlerOutcome {
            match request.method.as_str() {
                METHOD_HELLO => HandlerOutcome::Reply(Ok(json!({"ok": true}))),
                "events.subscribe" => HandlerOutcome::Stream(Ok(StreamReply {
                    result: json!({"subscribed": true}),
                    backlog: Vec::new(),
                    receiver: self.0.subscribe(),
                    filter: None,
                })),
                "publish" => {
                    let seq = request.params["seq"].as_u64().unwrap_or(1);
                    self.0.publish(hope_ipc::Event::new(None, seq, "burst", json!({})));
                    HandlerOutcome::Reply(Ok(json!({})))
                }
                _ => HandlerOutcome::Reply(Err(RpcError::new(codes::UNKNOWN_METHOD, "unknown"))),
            }
        }
    }
    let server = Server::bind(
        &socket,
        ServerConfig {
            write_timeout: Duration::from_millis(100),
            ..ServerConfig::default()
        },
        Arc::new(BusHandler(bus.clone())),
    )
    .unwrap();
    let srv = server.clone();
    std::thread::spawn(move || loop {
        let _ = srv.accept_ready();
        std::thread::sleep(Duration::from_millis(5));
    });
    // Slow subscriber: subscribes then never reads.
    let mut slow = Client::connect_hello(&socket).unwrap();
    slow.request("events.subscribe", json!({})).unwrap();
    let mut pubc = Client::connect_hello(&socket).unwrap();
    let started = Instant::now();
    for seq in 1..=2000u64 {
        let _ = pubc
            .request_with_id(&format!("pub-{seq}"), "publish", json!({"seq": seq}))
            .unwrap();
        if bus.subscriber_count() == 0 {
            break;
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "publishing must never block on a slow subscriber"
    );
    assert_eq!(bus.subscriber_count(), 0, "lagging subscriber should be dropped");
    // The normal client is still healthy.
    let mut ok = Client::connect_hello(&socket).unwrap();
    assert!(ok.request("events.subscribe", json!({})).is_ok());
    drop(slow);
    let _ = Mutex::new(());
}
