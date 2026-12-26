//! Framed stdio client for a Blood policy worker (see
//! `protocol/policy-worker-v1.md`).
//!
//! Spawns the worker executable directly (argv only, no shell) through the
//! process supervisor and speaks the same framed JSON envelope as local IPC:
//! 4-byte big-endian length + UTF-8 JSON, max 1 MiB.
//!
//! Requests:
//! - `hello` → `{"worker": "...", "protocol": 1}`
//! - `policy.propose` with `{snapshot, candidates}` → `{"proposals": [...]}`
//! - `shutdown` → worker replies and exits.
//!
//! Failures (spawn error, EOF/crash, timeout, malformed frame, protocol
//! mismatch, malformed proposal schema) are returned as `Err(String)`; the
//! scheduler closes admission (`HOPE_POLICY_UNAVAILABLE`) and applies its
//! bounded retry / explicit fallback policy.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use hope_governor::GovernorSnapshot;
use hope_ipc::frame::{read_frame, write_frame, MAX_FRAME_BYTES};
use hope_ipc::protocol::{Request, Response, ServerMessage, PROTOCOL_VERSION};
use hope_process::{OwnedProcess, SpawnSpec, StdioMode};

use crate::policy::{PolicyCandidate, PolicyProposal};

const STDERR_TAIL_LINES: usize = 40;
const STDERR_LINE_BYTES: usize = 300;

pub struct PolicyWorkerClient {
    child: Mutex<Option<OwnedProcess>>,
    stdin: Mutex<Option<ChildStdin>>,
    rx: Mutex<Receiver<Result<Response, String>>>,
    dead: Arc<Mutex<Option<String>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    timeout: Duration,
    worker_name: String,
    next_id: AtomicU64,
}

fn sanitize_stderr_line(line: &str) -> String {
    let cleaned: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= STDERR_LINE_BYTES {
        trimmed.to_string()
    } else {
        let mut end = STDERR_LINE_BYTES;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        trimmed[..end].to_string()
    }
}

impl PolicyWorkerClient {
    /// Spawns the worker and performs the `hello` handshake.
    pub fn spawn(program: &Path, timeout: Duration) -> Result<PolicyWorkerClient, String> {
        let spec = SpawnSpec::new(program)
            .stdin(StdioMode::Piped)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let mut process = OwnedProcess::spawn(&spec)
            .map_err(|e| format!("cannot spawn policy worker {}: {e}", program.display()))?;
        let stdin = process
            .take_stdin()
            .ok_or_else(|| "policy worker stdin pipe unavailable".to_string())?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| "policy worker stdout pipe unavailable".to_string())?;
        let stderr = process.take_stderr();

        let dead: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<Result<Response, String>>();
        let reader_dead = Arc::clone(&dead);
        std::thread::Builder::new()
            .name("hope-policy-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_frame(&mut reader, MAX_FRAME_BYTES) {
                        Ok(Some(payload)) => {
                            let parsed = serde_json::from_slice::<Value>(&payload)
                                .ok()
                                .and_then(|v| ServerMessage::from_value(v).ok());
                            match parsed {
                                Some(ServerMessage::Response(response)) => {
                                    if tx.send(Ok(response)).is_err() {
                                        break;
                                    }
                                }
                                Some(ServerMessage::Event(_)) => {
                                    let msg = "policy worker sent an event frame (protocol violation)".to_string();
                                    *reader_dead.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                                    let _ = tx.send(Err(msg));
                                    break;
                                }
                                None => {
                                    let msg = "policy worker sent a malformed protocol frame".to_string();
                                    *reader_dead.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                                    let _ = tx.send(Err(msg));
                                    break;
                                }
                            }
                        }
                        Ok(None) => {
                            let msg = "policy worker closed stdout (exited)".to_string();
                            *reader_dead.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                            let _ = tx.send(Err(msg));
                            break;
                        }
                        Err(err) => {
                            let msg = format!("policy worker stream error: {err}");
                            *reader_dead.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                            let _ = tx.send(Err(msg));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("cannot start policy worker reader thread: {e}"))?;

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stderr) = stderr {
            let tail = Arc::clone(&stderr_tail);
            std::thread::Builder::new()
                .name("hope-policy-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines() {
                        let Ok(line) = line else { break };
                        let mut guard = tail.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push_back(sanitize_stderr_line(&line));
                        while guard.len() > STDERR_TAIL_LINES {
                            guard.pop_front();
                        }
                    }
                })
                .ok();
        }

        let mut client = PolicyWorkerClient {
            child: Mutex::new(Some(process)),
            stdin: Mutex::new(Some(stdin)),
            rx: Mutex::new(rx),
            dead,
            stderr_tail,
            timeout,
            worker_name: String::new(),
            next_id: AtomicU64::new(0),
        };

        let hello = client.request("hello", json!({}))?;
        let worker = hello
            .get("worker")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "policy worker hello result missing non-empty \"worker\" string".to_string())?;
        let protocol = hello
            .get("protocol")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "policy worker hello result missing numeric \"protocol\"".to_string())?;
        if protocol != PROTOCOL_VERSION as u64 {
            let msg = format!(
                "policy worker protocol version mismatch: worker speaks {protocol}, coordinator expects {}",
                PROTOCOL_VERSION
            );
            client.abort();
            return Err(msg);
        }
        client.worker_name = worker.to_string();
        Ok(client)
    }

    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }

    /// Last lines written by the worker to stderr (bounded, sanitized).
    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn is_dead(&self) -> Option<String> {
        self.dead
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn mark_dead(&self, reason: String) {
        let mut guard = self.dead.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(reason);
        }
    }

    /// Stops the worker process (bounded graceful then kill).
    pub fn abort(&mut self) {
        self.mark_dead("policy worker aborted".to_string());
        *self.stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut process) = child {
            if process.try_wait().ok().flatten().is_none() {
                let _ = process.cancel_with(Duration::from_millis(100), Duration::from_millis(400));
            }
        }
    }

    /// Sends `shutdown`, waits briefly for a clean exit, then aborts.
    pub fn shutdown(mut self) {
        let _ = self.write_request_frame("shutdown", json!({}));
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let exited = {
                let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(process) => matches!(process.try_wait(), Ok(Some(_))),
                    None => true,
                }
            };
            if exited || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.abort();
    }

    fn write_request_frame(&mut self, method: &str, params: Value) -> Result<String, String> {
        if let Some(reason) = self.is_dead() {
            return Err(reason);
        }
        let id = format!(
            "pw-{}",
            self.next_id.fetch_add(1, Ordering::SeqCst) + 1
        );
        let request = Request {
            version: PROTOCOL_VERSION,
            request_id: id.clone(),
            method: method.to_string(),
            params,
        };
        let payload = serde_json::to_vec(&request)
            .map_err(|e| format!("cannot serialize policy worker request: {e}"))?;
        if payload.len() > MAX_FRAME_BYTES {
            return Err(format!(
                "policy worker request frame {} bytes exceeds limit {MAX_FRAME_BYTES}",
                payload.len()
            ));
        }
        {
            let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
            let Some(stdin) = guard.as_mut() else {
                return Err("policy worker stdin is closed".to_string());
            };
            if let Err(err) = write_frame(stdin, &payload, MAX_FRAME_BYTES) {
                let msg = format!("cannot write to policy worker: {err}");
                drop(guard);
                self.mark_dead(msg.clone());
                self.abort();
                return Err(msg);
            }
        }
        Ok(id)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.write_request_frame(method, params)?;
        let response = {
            let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
            match rx.recv_timeout(self.timeout) {
                Ok(Ok(response)) => response,
                Ok(Err(msg)) => {
                    drop(rx);
                    self.abort();
                    return Err(msg);
                }
                Err(RecvTimeoutError::Timeout) => {
                    drop(rx);
                    let msg = format!(
                        "policy worker timed out after {:?} waiting for {method}",
                        self.timeout
                    );
                    self.mark_dead(msg.clone());
                    self.abort();
                    return Err(msg);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    drop(rx);
                    let msg = "policy worker response channel closed".to_string();
                    self.mark_dead(msg.clone());
                    self.abort();
                    return Err(msg);
                }
            }
        };
        if response.request_id != id {
            let msg = format!(
                "policy worker response request_id {:?} does not match request {:?}",
                response.request_id, id
            );
            self.mark_dead(msg.clone());
            self.abort();
            return Err(msg);
        }
        match (response.result, response.error) {
            (Some(value), None) => Ok(value),
            (None, Some(err)) => {
                let stderr = self.stderr_tail();
                let suffix = if stderr.is_empty() {
                    String::new()
                } else {
                    format!(" (stderr: {})", stderr.join(" | "))
                };
                Err(format!(
                    "policy worker returned {}: {}{}",
                    err.code, err.message, suffix
                ))
            }
            _ => {
                let msg = "policy worker response carried neither valid result nor error"
                    .to_string();
                self.mark_dead(msg.clone());
                self.abort();
                Err(msg)
            }
        }
    }

    /// Sends `policy.propose` and parses the returned proposals. A malformed
    /// response schema is a worker failure (`Err`); semantic validation of the
    /// proposals (bounds, generation) is done by `validate_proposals`.
    pub fn propose(
        &mut self,
        snapshot: &GovernorSnapshot,
        candidates: &[PolicyCandidate],
    ) -> Result<Vec<PolicyProposal>, String> {
        let snapshot_value = serde_json::to_value(snapshot)
            .map_err(|e| format!("cannot serialize governor snapshot: {e}"))?;
        let wire_candidates: Vec<serde_json::Value> =
            candidates.iter().map(PolicyCandidate::wire_value).collect();
        let params = json!({
            "snapshot": snapshot_value,
            "candidates": wire_candidates,
        });
        let result = self.request("policy.propose", params)?;
        let proposal_values = result
            .get("proposals")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "policy worker response missing \"proposals\" array".to_string())?;
        let mut proposals = Vec::with_capacity(proposal_values.len());
        for (index, value) in proposal_values.iter().enumerate() {
            let proposal: PolicyProposal = serde_json::from_value(value.clone())
                .map_err(|e| format!("invalid proposal[{index}] from policy worker: {e}"))?;
            proposals.push(proposal);
        }
        Ok(proposals)
    }
}
