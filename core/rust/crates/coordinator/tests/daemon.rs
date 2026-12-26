//! Process-level tests: the real `hope-coordinator` binary, per-user
//! singleton startup, concurrent startup, protocol over the Unix socket,
//! malformed/oversized frames, event replay/reconnect, restart recovery,
//! idle shutdown/activity reset, stale socket handling and the client helper.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use hope_ipc::{codes, read_frame, Client, ClientError, Request, ServerMessage, MAX_FRAME_BYTES};

const BIN: &str = env!("CARGO_BIN_EXE_hope-coordinator");
const CLIENT_BIN: &str = env!("CARGO_BIN_EXE_hope-client");

const BASE_ARGS: &[&str] = &[
    "--telemetry-interval-ms",
    "0",
    "--partial-frame-timeout-ms",
    "200",
    "--write-timeout-ms",
    "200",
    "--memory-cap-mb",
    "4096",
    "--safety-reserve-mb",
    "256",
    "--disk-reserve-mb",
    "64",
    "--idle-grace-ms",
    "30000",
];

fn socket_for(home: &Path) -> PathBuf {
    home.join("run").join("coordinator.sock")
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .unwrap()
}

fn fake_toolchain() -> PathBuf {
    repo_root().join("fixtures/fake-toolchain")
}

fn coordinator_command(home: &Path, extra: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    let toolchain = fake_toolchain();
    cmd.arg("--home")
        .arg(home)
        .args(BASE_ARGS)
        .arg("--android-sdk")
        .arg(toolchain.join("fake-sdk"))
        .arg("--jdk-home")
        .arg(toolchain.join("fake-jdk"))
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_child_stderr(child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut text);
    }
    text
}

struct Daemon {
    socket: PathBuf,
    child: Option<Child>,
}

impl Daemon {
    fn spawn(home: &Path, extra: &[&str]) -> Daemon {
        let child = coordinator_command(home, extra)
            .spawn()
            .expect("spawn hope-coordinator");
        Self::from_child(socket_for(home), child)
    }

    fn spawn_with_env(home: &Path, extra: &[&str], envs: &[(&str, &str)]) -> Daemon {
        let mut command = coordinator_command(home, extra);
        for (key, value) in envs {
            command.env(key, value);
        }
        let child = command.spawn().expect("spawn hope-coordinator");
        Self::from_child(socket_for(home), child)
    }

    fn from_child(socket: PathBuf, mut child: Child) -> Daemon {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ready = Client::connect(&socket)
                .ok()
                .and_then(|mut c| c.hello().ok());
            if ready.is_some() {
                return Daemon {
                    socket,
                    child: Some(child),
                };
            }
            if let Ok(Some(status)) = child.try_wait() {
                let stderr = read_child_stderr(&mut child);
                panic!("coordinator exited early with {status}: {stderr}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let stderr = read_child_stderr(&mut child);
                panic!("coordinator did not become ready: {stderr}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the coordinator abruptly (SIGKILL, no shutdown/cleanup) and reaps it.
    fn kill_hard(&mut self) {
        if let Some(child) = self.child.as_mut() {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGKILL);
            }
            let _ = wait_timeout(child, Duration::from_secs(3));
        }
        self.child = None;
    }

    fn start_temp(extra: &[&str]) -> (tempfile::TempDir, Daemon) {
        let home = tempfile::tempdir().unwrap();
        let daemon = Daemon::spawn(home.path(), extra);
        (home, daemon)
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child present").id()
    }

    fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        self.child.as_mut().and_then(|child| wait_timeout(child, timeout))
    }

    fn stop_gracefully(&mut self) -> ExitStatus {
        let Some(child) = self.child.as_mut() else {
            panic!("daemon already stopped");
        };
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        if let Some(status) = wait_timeout(child, Duration::from_secs(5)) {
            self.child = None;
            status
        } else {
            let _ = child.kill();
            let status = child.wait().expect("reap killed coordinator");
            self.child = None;
            panic!("coordinator did not stop on SIGTERM (status {status})");
        }
    }

}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                unsafe {
                    libc::kill(child.id() as i32, libc::SIGTERM);
                }
                if wait_timeout(child, Duration::from_secs(3)).is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

pub fn copy_fixture_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&src).unwrap();
        if meta.is_dir() {
            copy_fixture_dir(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(meta.permissions().mode()))
                .unwrap();
        }
    }
}

/// Materializes a writable RN/Expo fixture project copy.
fn workspace(root: &Path, name: &str) -> String {
    let path = root.join(name);
    copy_fixture_dir(&repo_root().join("fixtures/rn-expo-app"), &path);
    std::fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn raw_connect(socket: &Path) -> UnixStream {
    let stream = UnixStream::connect(socket).expect("raw connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
}

fn read_raw_response(stream: &mut UnixStream) -> Value {
    let payload = read_frame(stream, MAX_FRAME_BYTES)
        .expect("frame read")
        .expect("response frame");
    serde_json::from_slice(&payload).expect("json response")
}

#[test]
fn concurrent_startup_yields_one_coordinator_and_clean_failures() {
    let home = tempfile::tempdir().unwrap();
    let socket = socket_for(home.path());
    let mut slots: Vec<Option<Child>> = (0..4)
        .map(|_| Some(coordinator_command(home.path(), &[]).spawn().unwrap()))
        .collect();
    let mut exits: Vec<(Option<i32>, String)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut ready = false;
    loop {
        if !ready {
            if let Ok(mut client) = Client::connect(&socket) {
                if client.hello().is_ok() {
                    ready = true;
                }
            }
        }
        for slot in slots.iter_mut() {
            let exited = match slot.as_mut() {
                Some(child) => child.try_wait().unwrap(),
                None => None,
            };
            if let Some(status) = exited {
                let mut child = slot.take().unwrap();
                let stderr = read_child_stderr(&mut child);
                exits.push((status.code(), stderr));
            }
        }
        let running = slots.iter().filter(|s| s.is_some()).count();
        if ready && running == 1 && exits.len() == 3 {
            break;
        }
        if Instant::now() >= deadline {
            for slot in slots.iter_mut().flatten() {
                let _ = slot.kill();
                let _ = slot.wait();
            }
            panic!(
                "concurrent startup did not converge: ready={ready}, running={running}, exits={exits:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(exits.len(), 3);
    for (code, stderr) in &exits {
        assert_eq!(*code, Some(3), "losers exit 3 with clear error, stderr: {stderr}");
        assert!(
            stderr.contains("HOPE_COORDINATOR_ALREADY_RUNNING"),
            "sterr: {stderr}"
        );
    }
    assert_eq!(
        slots.iter().filter(|s| s.is_some()).count(),
        1,
        "exactly one coordinator survives"
    );

    // Winner serves requests.
    let mut client = Client::connect_hello(&socket).expect("winner serves hello");
    let hello = client.request("hello", json!({})).unwrap();
    assert_eq!(hello["protocol_version"], 1);

    // SIGTERM stops the winner cleanly; socket removed; lock released.
    let mut winner = slots.into_iter().flatten().next().unwrap();
    let winner_pid = winner.id();
    unsafe {
        libc::kill(winner_pid as i32, libc::SIGTERM);
    }
    let status = wait_timeout(&mut winner, Duration::from_secs(5)).expect("winner exits");
    assert_eq!(status.code(), Some(0), "clean SIGTERM shutdown");
    assert!(!socket.exists(), "socket must be removed on shutdown");
    let mut stderr = String::new();
    if let Some(mut pipe) = winner.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        stderr.contains("recovery") || stderr.contains("listening"),
        "startup log present: {stderr}"
    );

    // Lock was released: a new coordinator starts on the same home.
    let _restarted = Daemon::spawn(home.path(), &[]);
}

#[test]
fn second_coordinator_fails_cleanly_with_helpful_error() {
    let home = tempfile::tempdir().unwrap();
    let mut first = Daemon::spawn(home.path(), &[]);
    let first_pid = first.pid();

    let mut second = coordinator_command(home.path(), &[]).spawn().unwrap();
    let status = wait_timeout(&mut second, Duration::from_secs(5)).expect("second exits");
    let stderr = read_child_stderr(&mut second);
    assert_eq!(status.code(), Some(3));
    assert!(stderr.contains("HOPE_COORDINATOR_ALREADY_RUNNING"), "stderr: {stderr}");
    assert!(
        stderr.contains(&first_pid.to_string()),
        "stderr names holder pid {first_pid}: {stderr}"
    );
    assert!(
        stderr.contains("coordinator.sock"),
        "stderr names socket path: {stderr}"
    );

    // First coordinator is unaffected.
    let mut client = Client::connect_hello(&first.socket).unwrap();
    let report = client.request("report.get", json!({})).unwrap();
    assert_eq!(report["coordinator_pid"], first_pid);
    assert!(first.is_running());
    let status = first.stop_gracefully();
    assert_eq!(status.code(), Some(0));
}

fn wait_for_state(
    client: &mut Client,
    session_id: &str,
    wanted: &[&str],
    timeout: Duration,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let status = client
            .request("session.status", json!({"session_id": session_id}))
            .unwrap();
        let state = status["session"]["state"].as_str().unwrap_or("").to_string();
        if wanted.contains(&state.as_str()) {
            return status;
        }
        if Instant::now() >= deadline {
            panic!(
                "session {session_id} did not reach {wanted:?}; last state={state}, events={}",
                status["events"]
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_log(client: &mut Client, session_id: &str, needle: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let status = client
            .request("session.status", json!({"session_id": session_id}))
            .unwrap();
        let has_line = status["logs"]["lines"]
            .as_array()
            .map(|lines| lines.iter().any(|l| l.as_str().unwrap_or("").contains(needle)))
            .unwrap_or(false);
        if has_line {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("log line {needle:?} not found; logs={}", status["logs"]);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn protocol_over_ipc_sessions_dedupe_errors_and_reports() {
    let (home, daemon) = Daemon::start_temp(&[]);
    let socket = socket_for(home.path());
    let ws_root = tempfile::tempdir().unwrap();
    let ws1 = workspace(ws_root.path(), "one");
    let ws2 = workspace(ws_root.path(), "two");
    // ws1 stays running for the cancellation/busy assertions.
    std::fs::write(std::path::Path::new(&ws1).join(".fixture-slow"), b"slow").unwrap();

    let mut c = Client::connect(&socket).unwrap();
    // Method before hello is rejected.
    let early = c
        .request_with_id("pre-hello", "session.list", json!({}))
        .unwrap()
        .unwrap_err();
    assert_eq!(early.code, codes::HANDSHAKE_REQUIRED);

    // Version mismatch fails closed and closes the connection.
    let mut bad = Client::connect(&socket).unwrap();
    bad.send_request_raw(&Request {
        version: 2,
        request_id: "badver".into(),
        method: "hello".into(),
        params: json!({}),
    })
    .unwrap();
    match bad.read_message(Some(Duration::from_secs(2))).unwrap() {
        ServerMessage::Response(response) => {
            assert_eq!(response.request_id, "badver");
            assert_eq!(response.error.unwrap().code, codes::PROTOCOL_MISMATCH);
        }
        other => panic!("unexpected message: {other:?}"),
    }
    assert!(matches!(
        bad.read_message(Some(Duration::from_secs(2))),
        Err(ClientError::Closed)
    ));

    let hello = c.hello().unwrap();
    assert_eq!(hello["protocol_version"], 1);
    assert_eq!(hello["server"], "hope-coordinator");
    assert_eq!(hello["policy"]["engine"], "rust-fallback");
    assert_eq!(hello["policy"]["healthy"], true);
    assert!(hello["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "adapter.rn-expo"));

    // Submit + duplicate request id across connections (idempotency cache).
    let params = json!({"workspace": ws1, "artifact": "apk", "priority": "normal"});
    let first = c
        .request_with_id("req-1", "session.submit", params.clone())
        .unwrap()
        .unwrap();
    assert_eq!(first["session"]["state"], "QUEUED");
    assert_eq!(first["deduplicated"], false);
    let s1 = first["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(first["session"]["workspace_id"], ws1);
    assert_eq!(first["session"]["spec"]["adapter"], "rn-expo");
    assert_eq!(first["session"]["spec"]["task"], "assembleRelease");
    assert_eq!(first["session"]["spec"]["variant"], "release");

    let mut c2 = Client::connect_hello(&socket).unwrap();
    let duplicate = c2
        .request_with_id("req-1", "session.submit", params)
        .unwrap()
        .unwrap();
    assert_eq!(duplicate, first, "duplicate request id returns cached result");
    let list = c.request("session.list", json!({})).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);

    // The Rust fallback admits the build; wait for it to run.
    let running = wait_for_state(&mut c, &s1, &["RUNNING"], Duration::from_secs(10));
    assert_eq!(running["session"]["state"], "RUNNING");
    assert!(running["reservation"].is_object(), "reservation active while running");
    assert_eq!(running["reservation"]["state"], "active");
    let started = wait_for_log(&mut c, &s1, "sleeping fixture build", Duration::from_secs(5));
    let log_lines = started["logs"]["lines"].as_array().unwrap();
    assert!(log_lines
        .iter()
        .any(|l| l.as_str().unwrap_or("").contains("fixture gradlew task=assembleRelease")));

    // Validation errors over IPC while ws1 is busy.
    let busy = c
        .request_with_id(
            "req-2",
            "session.submit",
            json!({"workspace": ws1, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(busy.code, codes::WORKSPACE_BUSY);
    assert_eq!(busy.data.unwrap()["session_id"], s1);
    let invalid_artifact = c
        .request_with_id(
            "req-invalid",
            "session.submit",
            json!({"workspace": ws1, "artifact": "zip"}),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(invalid_artifact.code, codes::REQUEST_INVALID);
    let missing_ws = c
        .request_with_id(
            "req-missing",
            "session.submit",
            json!({"workspace": ws_root.path().join("nope"), "artifact": "apk"}),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(missing_ws.code, codes::UNSUPPORTED_PROJECT);
    // Adapter validation errors surface explicitly.
    let bad_variant = c
        .request_with_id(
            "req-badvariant",
            "session.submit",
            json!({"workspace": ws2, "artifact": "apk", "variant": "staging"}),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(bad_variant.code, codes::UNSUPPORTED_PROJECT);
    assert!(bad_variant.message.contains("unsupported variant"), "{}", bad_variant.message);

    // ws2 queues behind the running unknown-demand build (conservative single
    // unknown-demand policy) and can still be paused/resumed/cancelled.
    let second = c
        .request_with_id(
            "req-3",
            "session.submit",
            json!({"workspace": ws2, "artifact": "aab", "priority": "high"}),
        )
        .unwrap()
        .unwrap();
    let s2 = second["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(second["session"]["state"], "QUEUED");
    std::thread::sleep(Duration::from_millis(250));
    let s2_status = c
        .request("session.status", json!({"session_id": s2}))
        .unwrap();
    assert_eq!(
        s2_status["session"]["state"], "QUEUED",
        "unknown-demand builds run alone; s2 must wait while s1 runs"
    );
    let paused = c.request("session.pause", json!({"session_id": s2})).unwrap();
    assert_eq!(paused["session"]["state"], "PAUSED");
    let resumed = c.request("session.resume", json!({"session_id": s2})).unwrap();
    assert_eq!(resumed["session"]["state"], "QUEUED");
    let cancel_bad = c
        .request_with_id("c-missing", "session.cancel", json!({"session_id": "s-missing"}))
        .unwrap()
        .unwrap_err();
    assert_eq!(cancel_bad.code, codes::SESSION_NOT_FOUND);
    let cancelled_s2 = c.request("session.cancel", json!({"session_id": s2})).unwrap();
    assert_eq!(cancelled_s2["session"]["state"], "CANCELLED");
    assert!(cancelled_s2["cleanup"].is_null());

    // List filters.
    let queued = c.request("session.list", json!({"state": "QUEUED"})).unwrap();
    assert_eq!(queued["sessions"].as_array().unwrap().len(), 0);
    let running_list = c.request("session.list", json!({"state": "RUNNING"})).unwrap();
    assert_eq!(running_list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(running_list["sessions"][0]["id"], s1);

    // Cancel the running build: bounded cleanup terminates the owned process
    // tree, releases the reservation, and reports the cleanup details.
    let cancelled = c.request("session.cancel", json!({"session_id": s1})).unwrap();
    assert_eq!(cancelled["session"]["state"], "CANCELLED");
    assert_eq!(cancelled["cleanup"]["confirmed"], true);
    assert_eq!(cancelled["cleanup"]["processes"][0]["outcome"], "terminated");
    let pid = cancelled["cleanup"]["processes"][0]["pid"].as_i64().unwrap() as i32;
    assert!(hope_process::live_identity(pid).is_none(), "owned build process must be dead");
    let cancel_again = c.request("session.cancel", json!({"session_id": s1})).unwrap();
    assert_eq!(cancel_again["session"]["state"], "CANCELLED");
    // A cancelled running build never produces a verified artifact.
    assert!(!std::path::Path::new(&ws1)
        .join("android/app/build/outputs/apk/release/app-release.apk")
        .exists());

    // governor.snapshot includes real telemetry and computed capacity; the
    // cancelled reservation is fully released.
    let snap = c.request("governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["pressure"], "normal");
    assert_eq!(snap["governor"]["admission"]["light"], "allowed");
    assert_eq!(snap["governor"]["reserved_memory_bytes"], 0);
    assert_eq!(snap["governor"]["active_reservations"], 0);
    let capacity = snap["governor"]["capacity"]["memory_bytes"].as_u64().unwrap();
    assert!(capacity > 0 && capacity <= 4096 * 1024 * 1024 - 256 * 1024 * 1024);
    if cfg!(target_os = "macos") {
        assert_eq!(snap["telemetry"]["capabilities"]["platform"], "macos");
        assert_eq!(snap["telemetry"]["capabilities"]["memory"], true);
        let total = snap["telemetry"]["memory"]["total_bytes"].as_u64().unwrap();
        assert!(total > 0);
    }

    // Reports.
    let summary = c.request("report.get", json!({})).unwrap();
    assert_eq!(summary["kind"], "summary");
    assert_eq!(summary["sessions"]["total"], 2);
    assert_eq!(summary["sessions"]["active"], 0);
    assert_eq!(summary["sessions"]["by_state"]["CANCELLED"], 2);
    assert_eq!(summary["coordinator_pid"].as_u64().unwrap() as u32, daemon.pid());
    let report = c
        .request("report.get", json!({"session_id": s1}))
        .unwrap();
    assert_eq!(report["kind"], "session");
    assert_eq!(report["session"]["state"], "CANCELLED");
    let kinds: Vec<String> = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap_or("").to_string())
        .collect();
    for expected in [
        "session.created",
        "session.state_changed",
        "reservation.created",
        "process.started",
        "process.exited",
        "reservation.released",
    ] {
        assert!(kinds.iter().any(|k| k == expected), "missing event {expected}: {kinds:?}");
    }
    assert!(report["logs"]["lines"].is_array());
}

#[test]
fn malformed_oversized_and_partial_frames_are_rejected_and_server_survives() {
    let (home, _daemon) = Daemon::start_temp(&[]);
    let socket = socket_for(home.path());

    // Malformed JSON frame.
    let mut raw = raw_connect(&socket);
    raw.write_all(&5u32.to_be_bytes()).unwrap();
    raw.write_all(b"notjs").unwrap();
    let resp = read_raw_response(&mut raw);
    assert_eq!(resp["error"]["code"], codes::PARSE_ERROR);
    assert_eq!(resp["request_id"], "");
    drop(raw);

    // Invalid UTF-8 payload.
    let mut raw = raw_connect(&socket);
    raw.write_all(&2u32.to_be_bytes()).unwrap();
    raw.write_all(&[0xff, 0xfe]).unwrap();
    let resp = read_raw_response(&mut raw);
    assert_eq!(resp["error"]["code"], codes::PARSE_ERROR);
    drop(raw);

    // Zero-length frame.
    let mut raw = raw_connect(&socket);
    raw.write_all(&0u32.to_be_bytes()).unwrap();
    let resp = read_raw_response(&mut raw);
    assert_eq!(resp["error"]["code"], codes::FRAME_INVALID);
    drop(raw);

    // Oversized header: rejected from the header alone, no body read.
    let mut raw = raw_connect(&socket);
    raw.write_all(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes())
        .unwrap();
    let resp = read_raw_response(&mut raw);
    assert_eq!(resp["error"]["code"], codes::FRAME_TOO_LARGE);
    assert_eq!(resp["request_id"], "");
    drop(raw);

    // Partial frame: connection is closed after the partial-frame timeout.
    let mut stalled = raw_connect(&socket);
    stalled.write_all(&[0, 0]).unwrap();
    let started = Instant::now();
    let mut byte = [0u8; 1];
    loop {
        match stalled.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100) && elapsed < Duration::from_secs(3),
        "partial frame closed after ~200ms timeout, took {elapsed:?}"
    );
    drop(stalled);

    // No malformed frame reached the handler: zero sessions exist.
    let mut c = Client::connect_hello(&socket).unwrap();
    let list = c.request("session.list", json!({})).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
    let hello = c.request("hello", json!({})).unwrap();
    assert_eq!(hello["protocol_version"], 1);
}

#[test]
fn events_subscribe_replay_reconnect_snapshot_and_filter() {
    // Zero build capacity keeps sessions QUEUED so event sequences are fully
    // deterministic (no execution events interleave).
    let (home, _daemon) = Daemon::start_temp(&["--memory-cap-mb", "0", "--safety-reserve-mb", "0"]);
    let socket = socket_for(home.path());
    let ws_root = tempfile::tempdir().unwrap();
    let ws1 = workspace(ws_root.path(), "one");
    let ws2 = workspace(ws_root.path(), "two");
    let ws3 = workspace(ws_root.path(), "three");

    let mut submitter = Client::connect_hello(&socket).unwrap();
    let mut a = Client::connect_hello(&socket).unwrap();
    let sub0 = a.request("events.subscribe", json!({})).unwrap();
    assert_eq!(sub0["subscribed"], true);
    assert_eq!(sub0["gap"], false);
    assert_eq!(sub0["latest_seq"], 0);
    assert_eq!(sub0["snapshot"]["sessions"].as_array().unwrap().len(), 0);

    // Submit 1 emits sequences 1..3; subscriber A receives them live.
    let r1 = submitter
        .request_with_id(
            "ev-1",
            "session.submit",
            json!({"workspace": ws1, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let s1 = r1["session"]["id"].as_str().unwrap().to_string();
    let mut live = Vec::new();
    for _ in 0..3 {
        live.push(a.recv_event(Some(Duration::from_secs(2))).unwrap());
    }
    assert_eq!(live.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(live.iter().all(|e| e.session_id.as_deref() == Some(s1.as_str())));
    assert_eq!(live[0].kind, "session.created");
    assert_eq!(live[1].kind, "session.state_changed");

    // Reconnect with last_seq: replay backlog then live events without gaps/dups.
    let mut c = Client::connect_hello(&socket).unwrap();
    let sub1 = c
        .request("events.subscribe", json!({"last_seq": 1}))
        .unwrap();
    assert_eq!(sub1["gap"], false);
    assert!(sub1["snapshot"].is_null());
    assert_eq!(sub1["latest_seq"], 3);
    let backlog1 = c.recv_event(Some(Duration::from_secs(2))).unwrap();
    let backlog2 = c.recv_event(Some(Duration::from_secs(2))).unwrap();
    assert_eq!((backlog1.sequence, backlog2.sequence), (2, 3));

    let r2 = submitter
        .request_with_id(
            "ev-2",
            "session.submit",
            json!({"workspace": ws2, "artifact": "aab"}),
        )
        .unwrap()
        .unwrap();
    let s2 = r2["session"]["id"].as_str().unwrap().to_string();
    let mut live_c = Vec::new();
    for _ in 0..3 {
        live_c.push(c.recv_event(Some(Duration::from_secs(2))).unwrap());
    }
    assert_eq!(live_c.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![4, 5, 6]);
    assert!(live_c.iter().all(|e| e.session_id.as_deref() == Some(s2.as_str())));

    // Filtered subscription: replay only s1 events, drop other sessions live.
    let mut d = Client::connect_hello(&socket).unwrap();
    let sub2 = d
        .request("events.subscribe", json!({"last_seq": 0, "session_id": s1}))
        .unwrap();
    assert_eq!(sub2["gap"], false);
    let mut replay = Vec::new();
    for _ in 0..3 {
        replay.push(d.recv_event(Some(Duration::from_secs(2))).unwrap());
    }
    assert_eq!(replay.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(replay.iter().all(|e| e.session_id.as_deref() == Some(s1.as_str())));

    let r3 = submitter
        .request_with_id(
            "ev-3",
            "session.submit",
            json!({"workspace": ws3, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let s3 = r3["session"]["id"].as_str().unwrap().to_string();
    // A different session's events (7..9) are filtered out for D.
    let timeout = d.recv_event(Some(Duration::from_millis(300)));
    assert!(matches!(timeout, Err(ClientError::Timeout)), "filtered events must not arrive: {timeout:?}");
    // Filtered receiver's session still gets its own live event (seq 10).
    submitter
        .request("session.pause", json!({"session_id": s1}))
        .unwrap();
    let scoped = d.recv_event(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(scoped.sequence, 10);
    assert_eq!(scoped.session_id.as_deref(), Some(s1.as_str()));
    assert_eq!(scoped.kind, "session.state_changed");
    assert_eq!(scoped.payload["to"], "PAUSED");

    // Full snapshot reconnect reflects all sessions at seq 10.
    let mut e = Client::connect_hello(&socket).unwrap();
    let sub3 = e.request("events.subscribe", json!({})).unwrap();
    assert_eq!(sub3["gap"], false);
    assert_eq!(sub3["latest_seq"], 10);
    let sessions = sub3["snapshot"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3);
    let ids: Vec<&str> = sessions.iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&s1.as_str()) && ids.contains(&s2.as_str()) && ids.contains(&s3.as_str()));
    assert!(sub3["snapshot"]["governor"]["generation"].is_u64());

    // A client ahead of the journal gets a resync snapshot with gap=true.
    let mut ahead = Client::connect_hello(&socket).unwrap();
    let sub4 = ahead
        .request("events.subscribe", json!({"last_seq": 9999}))
        .unwrap();
    assert_eq!(sub4["gap"], true);
    assert_eq!(sub4["snapshot"]["latest_seq"], 10);
    assert!(sub4["snapshot"].is_object());

    // A filtered subscriber after the fact gets no stray backlog for other sessions.
    let mut late = Client::connect_hello(&socket).unwrap();
    let sub5 = late
        .request("events.subscribe", json!({"last_seq": 6, "session_id": s2}))
        .unwrap();
    assert_eq!(sub5["gap"], false);
    // Session s2 has no events after seq 6.
    assert!(matches!(
        late.recv_event(Some(Duration::from_millis(250))),
        Err(ClientError::Timeout)
    ));
}

#[test]
fn restart_recovery_interrupts_sessions_and_dedupes_submit() {
    let home = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "proj");

    let zero_cap = ["--memory-cap-mb", "0", "--safety-reserve-mb", "0"];
    let mut d1 = Daemon::spawn(home.path(), &zero_cap);
    let socket = d1.socket.clone();
    let mut c = Client::connect_hello(&socket).unwrap();
    let submitted = c
        .request_with_id(
            "durable-1",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let s1 = submitted["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(submitted["session"]["state"], "QUEUED");
    assert_eq!(c.request("report.get", json!({})).unwrap()["sessions"]["active"], 1);
    let status = d1.stop_gracefully();
    assert_eq!(status.code(), Some(0));
    assert!(!socket.exists());

    // Restart on the same home: recovery runs before serving.
    let d2 = Daemon::spawn(home.path(), &zero_cap);
    let mut c2 = Client::connect_hello(&d2.socket).unwrap();
    let status = c2
        .request("session.status", json!({"session_id": s1}))
        .unwrap();
    assert_eq!(status["session"]["state"], "FAILED");
    let events = status["events"].as_array().unwrap();
    let interrupted = events
        .iter()
        .find(|e| e["type"] == "session.interrupted")
        .expect("session.interrupted event");
    assert_eq!(interrupted["payload"]["from"], "QUEUED");
    assert_eq!(interrupted["payload"]["to"], "FAILED");
    assert_eq!(interrupted["payload"]["reason"], "coordinator_restart");
    // No success is ever claimed from interrupted work.
    assert!(events.iter().all(|e| e["payload"]["to"] != "SUCCEEDED"));

    // Durable request-id dedupe: same request id returns the existing session.
    let dup = c2
        .request_with_id(
            "durable-1",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    assert_eq!(dup["deduplicated"], true);
    assert_eq!(dup["session"]["id"], s1);
    assert_eq!(dup["session"]["state"], "FAILED");

    // The interrupted session no longer holds the workspace lock.
    let retry = c2
        .request_with_id(
            "durable-2",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    assert_eq!(retry["deduplicated"], false);
    assert_ne!(retry["session"]["id"], s1);
    assert_eq!(retry["session"]["state"], "QUEUED");

    let summary = c2.request("report.get", json!({})).unwrap();
    assert_eq!(summary["governor"]["reserved_memory_bytes"], 0);
    assert_eq!(summary["sessions"]["active"], 1);
    assert_eq!(summary["sessions"]["by_state"]["FAILED"], 1);
    drop(d2);
}

#[test]
fn idle_shutdown_resets_on_activity_and_releases_lock() {
    let home = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::spawn(home.path(), &["--idle-grace-ms", "1000"]);
    let socket = daemon.socket.clone();

    // Repeated requests keep the coordinator alive past the grace period.
    let started = Instant::now();
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(150));
        let mut client = Client::connect_hello(&socket).expect("ping during grace");
        client.request("session.list", json!({})).unwrap();
    }
    assert!(started.elapsed() > Duration::from_millis(1000));
    assert!(daemon.is_running(), "activity must reset the idle timer");

    // Stop making requests: the coordinator shuts itself down after the grace.
    let status = daemon
        .wait_exit(Duration::from_secs(6))
        .expect("idle shutdown");
    assert_eq!(status.code(), Some(0));
    assert!(!socket.exists(), "socket removed on idle shutdown");

    // Lock is released and a new coordinator can start (also covers stale socket cleanup).
    let mut restarted = Daemon::spawn(home.path(), &[]);
    let mut client = Client::connect_hello(&restarted.socket).unwrap();
    assert_eq!(
        client.request("report.get", json!({})).unwrap()["sessions"]["total"],
        0
    );
    assert_eq!(restarted.stop_gracefully().code(), Some(0));
}

#[test]
fn idle_shutdown_waits_for_active_sessions() {
    let home = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "busy");
    let mut daemon = Daemon::spawn(
        home.path(),
        &[
            "--idle-grace-ms",
            "300",
            "--memory-cap-mb",
            "0",
            "--safety-reserve-mb",
            "0",
        ],
    );
    let socket = daemon.socket.clone();
    let mut client = Client::connect_hello(&socket).unwrap();
    let submitted = client
        .request_with_id(
            "idle-busy",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let sid = submitted["session"]["id"].as_str().unwrap().to_string();

    // Grace is 300ms; a queued session must keep the coordinator alive.
    std::thread::sleep(Duration::from_millis(900));
    assert!(daemon.is_running(), "active session must block idle shutdown");

    let cancelled = client
        .request("session.cancel", json!({"session_id": sid}))
        .unwrap();
    assert_eq!(cancelled["session"]["state"], "CANCELLED");
    let status = daemon
        .wait_exit(Duration::from_secs(5))
        .expect("idle shutdown after last session finished");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn stale_socket_is_replaced_and_non_socket_path_is_refused() {
    // A leftover socket file from a crashed coordinator is removed on start.
    let home = tempfile::tempdir().unwrap();
    let run_dir = home.path().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let socket = run_dir.join("coordinator.sock");
    {
        let listener = UnixListener::bind(&socket).unwrap();
        drop(listener); // leaves the socket file behind
    }
    assert!(socket.exists());
    let mut daemon = Daemon::spawn(home.path(), &[]);
    let mut client = Client::connect_hello(&daemon.socket).unwrap();
    assert_eq!(client.request("hello", json!({})).unwrap()["protocol_version"], 1);
    assert_eq!(daemon.stop_gracefully().code(), Some(0));

    // A regular file at the socket path is never unlinked; startup fails closed.
    let home2 = tempfile::tempdir().unwrap();
    let run2 = home2.path().join("run");
    std::fs::create_dir_all(&run2).unwrap();
    let fake_socket = run2.join("coordinator.sock");
    std::fs::write(&fake_socket, b"do-not-delete").unwrap();
    let mut child = coordinator_command(home2.path(), &[]).spawn().unwrap();
    let status = wait_timeout(&mut child, Duration::from_secs(5)).expect("refuses to start");
    let stderr = read_child_stderr(&mut child);
    assert_eq!(status.code(), Some(1));
    assert!(
        stderr.contains("refusing to replace non-socket path"),
        "stderr: {stderr}"
    );
    assert_eq!(std::fs::read(&fake_socket).unwrap(), b"do-not-delete");
}

#[test]
fn cli_help_version_errors_and_client_helper() {
    let help = Command::new(BIN).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("hope-coordinator"));
    assert!(help_text.contains("--idle-grace-ms"));
    assert!(help_text.contains("EXIT CODES"));

    let version = Command::new(BIN).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("hope-coordinator "));

    let bogus = Command::new(BIN).arg("--not-a-flag").output().unwrap();
    assert_eq!(bogus.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bogus.stderr).contains("unknown argument"));

    let client_help = Command::new(CLIENT_BIN).arg("--help").output().unwrap();
    assert!(client_help.status.success());
    assert!(String::from_utf8_lossy(&client_help.stdout).contains("hope-client"));

    // The client helper talks to a running coordinator.
    let (home, daemon) = Daemon::start_temp(&[]);
    let socket = socket_for(home.path());
    let hello = Command::new(CLIENT_BIN)
        .args(["--socket", socket.to_str().unwrap(), "hello"])
        .output()
        .unwrap();
    assert!(hello.status.success(), "stderr: {}", String::from_utf8_lossy(&hello.stderr));
    let hello_json: Value = serde_json::from_slice(&hello.stdout).unwrap();
    assert_eq!(hello_json["protocol_version"], 1);

    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "client");
    let params = json!({"workspace": ws, "artifact": "apk"}).to_string();
    let submit = Command::new(CLIENT_BIN)
        .args([
            "--socket",
            socket.to_str().unwrap(),
            "session.submit",
            &params,
        ])
        .output()
        .unwrap();
    assert!(
        submit.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&submit.stderr)
    );
    let submitted: Value = serde_json::from_slice(&submit.stdout).unwrap();
    assert_eq!(submitted["session"]["state"], "QUEUED");
    let sid = submitted["session"]["id"].as_str().unwrap().to_string();

    // A protocol error returns exit code 1 with the HOPE_* code on stderr.
    let missing = Command::new(CLIENT_BIN)
        .args([
            "--socket",
            socket.to_str().unwrap(),
            "session.status",
            &json!({"session_id": "nope"}).to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(err["error"]["code"], codes::SESSION_NOT_FOUND);

    let status = Command::new(CLIENT_BIN)
        .args([
            "--socket",
            socket.to_str().unwrap(),
            "session.status",
            &json!({"session_id": sid}).to_string(),
        ])
        .output()
        .unwrap();
    assert!(status.status.success());
    let status_json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_json["session"]["id"], sid);
    drop(daemon);
}

#[test]
fn daemon_default_build_succeeds_and_reports_verified_artifact() {
    let (home, daemon) = Daemon::start_temp(&[]);
    let socket = socket_for(home.path());
    let ws_root = tempfile::tempdir().unwrap();
    let ws_apk = workspace(ws_root.path(), "apk");
    let ws_aab = workspace(ws_root.path(), "aab");
    let mut c = Client::connect_hello(&socket).unwrap();

    let apk = c
        .request_with_id(
            "e2e-apk",
            "session.submit",
            json!({"workspace": ws_apk, "artifact": "apk", "priority": "normal"}),
        )
        .unwrap()
        .unwrap();
    let apk_id = apk["session"]["id"].as_str().unwrap().to_string();
    let status = wait_for_state(&mut c, &apk_id, &["SUCCEEDED", "FAILED"], Duration::from_secs(20));
    assert_eq!(status["session"]["state"], "SUCCEEDED", "status: {status}");
    let events = status["events"].as_array().unwrap();
    let verification = events
        .iter()
        .find(|e| e["type"] == "artifact.verification")
        .expect("artifact.verification event");
    assert_eq!(verification["payload"]["verified"], true);
    assert_eq!(verification["payload"]["artifacts"][0]["verifier"], "apksigner");
    let artifact_path = std::path::PathBuf::from(
        verification["payload"]["artifacts"][0]["path"]
            .as_str()
            .unwrap(),
    );
    assert!(artifact_path.is_file());
    assert!(artifact_path.starts_with(
        std::path::Path::new(&ws_apk).join("android/app/build/outputs/apk/release")
    ));
    assert!(std::fs::read_to_string(&artifact_path)
        .unwrap()
        .starts_with("PK-VALID-APK"));
    assert!(!status["logs"]["lines"].as_array().unwrap().is_empty());
    assert_eq!(status["reservation"], serde_json::Value::Null);

    let aab = c
        .request_with_id(
            "e2e-aab",
            "session.submit",
            json!({"workspace": ws_aab, "artifact": "aab"}),
        )
        .unwrap()
        .unwrap();
    let aab_id = aab["session"]["id"].as_str().unwrap().to_string();
    let status_aab = wait_for_state(&mut c, &aab_id, &["SUCCEEDED", "FAILED"], Duration::from_secs(20));
    assert_eq!(status_aab["session"]["state"], "SUCCEEDED", "status: {status_aab}");
    let verification_aab = status_aab["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "artifact.verification")
        .unwrap();
    assert_eq!(verification_aab["payload"]["artifacts"][0]["verifier"], "jarsigner");
    let aab_path = std::path::PathBuf::from(
        verification_aab["payload"]["artifacts"][0]["path"].as_str().unwrap(),
    );
    assert!(aab_path.is_file());
    assert!(std::fs::read_to_string(&aab_path).unwrap().starts_with("AAB-VERIFIED"));

    // Governor reservations released; summary reports both successes.
    let snap = c.request("governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["reserved_memory_bytes"], 0);
    assert_eq!(snap["governor"]["active_reservations"], 0);
    let summary = c.request("report.get", json!({})).unwrap();
    assert_eq!(summary["sessions"]["by_state"]["SUCCEEDED"], 2);
    assert_eq!(summary["sessions"]["active"], 0);
    let report = c.request("report.get", json!({"session_id": apk_id})).unwrap();
    assert_eq!(report["session"]["state"], "SUCCEEDED");
    assert!(report["logs"]["lines"].as_array().unwrap().len() > 0);
    let _ = daemon;
}

#[test]
fn daemon_build_logs_are_bounded_and_redact_environment_secrets() {
    let home = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "spam");
    std::fs::write(std::path::Path::new(&ws).join(".fixture-spam"), b"spam").unwrap();
    std::fs::write(std::path::Path::new(&ws).join(".fixture-secret"), b"secret").unwrap();
    let secret = "supersecret-token-xyz123";
    let _daemon = Daemon::spawn_with_env(
        home.path(),
        &["--log-max-lines", "80", "--log-max-bytes", "16384"],
        &[("HOPE_TEST_API_TOKEN", secret)],
    );
    let mut c = Client::connect_hello(&socket_for(home.path())).unwrap();
    let submitted = c
        .request_with_id(
            "spam-req",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let sid = submitted["session"]["id"].as_str().unwrap().to_string();
    let status = wait_for_state(&mut c, &sid, &["SUCCEEDED", "FAILED"], Duration::from_secs(20));
    assert_eq!(status["session"]["state"], "SUCCEEDED", "status: {status}");
    let logs = &status["logs"];
    assert_eq!(logs["truncated"], true, "log buffer must be bounded/truncated");
    assert!(logs["total_lines"].as_u64().unwrap() >= 1000);
    let lines: Vec<&str> = logs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap_or(""))
        .collect();
    assert!(lines.len() <= 80, "lines={}", lines.len());
    assert!(logs["bytes"].as_u64().unwrap() <= 16384);
    assert!(
        lines.iter().any(|l| l.contains("leak-check") && l.contains("[REDACTED]")),
        "redaction line missing; tail={:?}",
        &lines[lines.len().saturating_sub(8)..]
    );
    assert!(
        lines.iter().all(|l| !l.contains(secret)),
        "secret value leaked into logs"
    );
}

#[test]
fn policy_worker_cli_flags_and_explicit_fallback_end_to_end() {
    // Worker present and healthy: its proposals drive admission.
    let home = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "worker");
    let valid_worker = repo_root().join("fixtures/policy-workers/valid_worker.py");
    let mut d1 = Daemon::spawn(
        home.path(),
        &["--policy-worker", valid_worker.to_str().unwrap()],
    );
    let mut c = Client::connect_hello(&d1.socket).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let hello = c.request("hello", json!({})).unwrap();
        if hello["policy"]["engine"] == "fixture-policy" && hello["policy"]["healthy"] == true {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not become healthy: {hello}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let submitted = c
        .request_with_id(
            "worker-e2e",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let sid = submitted["session"]["id"].as_str().unwrap().to_string();
    let status = wait_for_state(&mut c, &sid, &["SUCCEEDED", "FAILED"], Duration::from_secs(20));
    assert_eq!(status["session"]["state"], "SUCCEEDED", "status: {status}");
    let summary = c.request("report.get", json!({})).unwrap();
    assert_eq!(summary["policy"]["engine"], "fixture-policy");
    assert_eq!(summary["policy"]["healthy"], true);
    assert_eq!(d1.stop_gracefully().code(), Some(0));

    // Worker crashes: explicit fallback flag switches to rust-fallback.
    let home2 = tempfile::tempdir().unwrap();
    let ws_root2 = tempfile::tempdir().unwrap();
    let ws2 = workspace(ws_root2.path(), "fallback");
    let crash_worker = repo_root().join("fixtures/policy-workers/crash_worker.py");
    let d2 = Daemon::spawn(
        home2.path(),
        &[
            "--policy-worker",
            crash_worker.to_str().unwrap(),
            "--policy-fallback-on-worker-failure",
            "--policy-max-retries",
            "1",
        ],
    );
    let mut c2 = Client::connect_hello(&d2.socket).unwrap();
    let submitted2 = c2
        .request_with_id(
            "fallback-e2e",
            "session.submit",
            json!({"workspace": ws2, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let sid2 = submitted2["session"]["id"].as_str().unwrap().to_string();
    let status2 = wait_for_state(&mut c2, &sid2, &["SUCCEEDED", "FAILED"], Duration::from_secs(20));
    assert_eq!(status2["session"]["state"], "SUCCEEDED", "status: {status2}");
    let hello2 = c2.request("hello", json!({})).unwrap();
    assert_eq!(hello2["policy"]["engine"], "rust-fallback");
    assert_eq!(hello2["policy"]["healthy"], true);
}

#[test]
fn sigterm_during_running_build_cancels_process_tree() {
    let home = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "slow-term");
    std::fs::write(std::path::Path::new(&ws).join(".fixture-slow"), b"slow").unwrap();
    let mut daemon = Daemon::spawn(home.path(), &[]);
    let mut c = Client::connect_hello(&daemon.socket).unwrap();
    let submitted = c
        .request_with_id(
            "term-req",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let sid = submitted["session"]["id"].as_str().unwrap().to_string();
    let _ = wait_for_state(&mut c, &sid, &["RUNNING"], Duration::from_secs(10));
    let _ = wait_for_log(&mut c, &sid, "sleeping fixture build", Duration::from_secs(5));
    let status = c.request("session.status", json!({"session_id": sid})).unwrap();
    let pid = status["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "process.started")
        .and_then(|e| e["payload"]["pid"].as_i64())
        .expect("process.started pid") as i32;
    assert!(hope_process::live_identity(pid).is_some());
    let exit = daemon.stop_gracefully();
    assert_eq!(exit.code(), Some(0));
    assert!(
        hope_process::live_identity(pid).is_none(),
        "coordinator shutdown must cancel owned build processes"
    );
    assert!(!daemon.socket.exists());
}

#[test]
fn crash_recovery_terminates_running_build_and_marks_interrupted() {
    let home = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let ws = workspace(ws_root.path(), "slow-crash");
    std::fs::write(std::path::Path::new(&ws).join(".fixture-slow"), b"slow").unwrap();
    let mut d1 = Daemon::spawn(home.path(), &[]);
    let mut c = Client::connect_hello(&d1.socket).unwrap();
    let submitted = c
        .request_with_id(
            "crash-req",
            "session.submit",
            json!({"workspace": ws, "artifact": "apk"}),
        )
        .unwrap()
        .unwrap();
    let sid = submitted["session"]["id"].as_str().unwrap().to_string();
    let _ = wait_for_state(&mut c, &sid, &["RUNNING"], Duration::from_secs(10));
    let status = wait_for_log(&mut c, &sid, "sleeping fixture build", Duration::from_secs(5));
    let pid = status["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "process.started")
        .and_then(|e| e["payload"]["pid"].as_i64())
        .expect("process.started pid") as i32;
    assert!(hope_process::live_identity(pid).is_some());

    // Abrupt coordinator death (SIGKILL): no graceful cleanup runs.
    d1.kill_hard();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        hope_process::live_identity(pid).is_some(),
        "owned build process is orphaned while the coordinator is dead"
    );
    drop(d1);

    // Restart on the same home: recovery reconciles the OS identity, kills the
    // verified owned process tree, releases the reservation and marks the
    // session FAILED (never SUCCEEDED).
    let d2 = Daemon::spawn(home.path(), &[]);
    let mut c2 = Client::connect_hello(&d2.socket).unwrap();
    let status = c2
        .request("session.status", json!({"session_id": sid}))
        .unwrap();
    assert_eq!(status["session"]["state"], "FAILED");
    let events = status["events"].as_array().unwrap();
    let interrupted = events
        .iter()
        .find(|e| e["type"] == "session.interrupted")
        .expect("session.interrupted event");
    assert_eq!(interrupted["payload"]["reason"], "coordinator_restart");
    assert_eq!(interrupted["payload"]["to"], "FAILED");
    let reconciliation = events
        .iter()
        .find(|e| e["type"] == "process.reconciliation")
        .expect("process.reconciliation event");
    assert_eq!(reconciliation["payload"]["outcome"], "terminated");
    assert_eq!(reconciliation["payload"]["confirmed"], true);
    assert_eq!(reconciliation["payload"]["pid"], pid);
    assert!(
        hope_process::live_identity(pid).is_none(),
        "recovery must terminate the verified owned process tree"
    );
    assert!(events
        .iter()
        .all(|e| e["payload"]["to"] != "SUCCEEDED"));
    let snap = c2.request("governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["reserved_memory_bytes"], 0);
    assert_eq!(snap["governor"]["active_reservations"], 0);
    let summary = c2.request("report.get", json!({})).unwrap();
    assert_eq!(summary["sessions"]["by_state"]["FAILED"], 1);
    assert_eq!(summary["sessions"]["active"], 0);
}
