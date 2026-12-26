//! Background coordinator poller/action worker. Keeps OpenTUI event handlers
//! non-blocking; all coordinator RPCs happen on this thread.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use hope_ipc::Client;
use serde_json::{json, Value};

use crate::data::{fetch_data, format_bytes, jstr, ju64, AppData};

pub enum WorkerCmd {
    Refresh,
    Select(Option<String>),
    Pause(String),
    Resume(String),
    Cancel(String),
    CacheClear,
    Quit,
}

pub enum WorkerMsg {
    Data(AppData),
    Notice(String),
}

pub fn spawn(
    mut client: Client,
    mut hello: Value,
    socket: PathBuf,
    mut selected_id: Option<String>,
    refresh: Duration,
    cmd_rx: Receiver<WorkerCmd>,
    msg_tx: Sender<WorkerMsg>,
) {
    let _ = thread::Builder::new()
        .name("hope-top-worker".to_string())
        .spawn(move || {
            let mut next_refresh = Instant::now() + refresh;
            loop {
                let now = Instant::now();
                if now >= next_refresh {
                    match fetch_data(&mut client, &hello, selected_id.as_deref()) {
                        Ok(data) => {
                            let _ = msg_tx.send(WorkerMsg::Data(data));
                        }
                        Err(err) => {
                            let _ = msg_tx.send(WorkerMsg::Notice(format!("refresh failed: {err}")));
                            if let Ok(mut fresh) = Client::connect_hello(&socket) {
                                if let Ok(h) = fresh.request("hello", json!({
                                    "client": "hope-top",
                                    "protocol_version": 1,
                                    "capabilities": ["stdio-json-frames"]
                                })) {
                                    hello = h;
                                }
                                client = fresh;
                            }
                        }
                    }
                    next_refresh = Instant::now() + refresh;
                    continue;
                }
                let wait = next_refresh
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(200));
                match cmd_rx.recv_timeout(wait) {
                    Ok(WorkerCmd::Quit) => break,
                    Ok(WorkerCmd::Refresh) => next_refresh = Instant::now(),
                    Ok(WorkerCmd::Select(id)) => {
                        selected_id = id;
                        next_refresh = Instant::now();
                    }
                    Ok(cmd) => {
                        if let Some(notice) = run_action(&mut client, &cmd) {
                            let _ = msg_tx.send(WorkerMsg::Notice(notice));
                        }
                        next_refresh = Instant::now();
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
}

fn rpc_error(prefix: &str, err: impl std::fmt::Display) -> String {
    format!("{prefix}: {err}")
}

fn run_action(client: &mut Client, cmd: &WorkerCmd) -> Option<String> {
    match cmd {
        WorkerCmd::Pause(id) => Some(match client.request("session.pause", json!({"session_id": id})) {
            Ok(_) => format!("pause requested for {id}"),
            Err(e) => rpc_error(&format!("pause failed for {id}"), e),
        }),
        WorkerCmd::Resume(id) => Some(match client.request("session.resume", json!({"session_id": id})) {
            Ok(_) => format!("resume requested for {id}"),
            Err(e) => rpc_error(&format!("resume failed for {id}"), e),
        }),
        WorkerCmd::Cancel(id) => Some(match client.request("session.cancel", json!({"session_id": id})) {
            Ok(value) => {
                let cleanup = value.get("cleanup").and_then(|c| c.get("confirmed")).and_then(|v| v.as_bool());
                match cleanup {
                    Some(confirmed) => format!("cancel requested for {id} (cleanup confirmed={confirmed})"),
                    None => format!("cancel requested for {id}"),
                }
            }
            Err(e) => rpc_error(&format!("cancel failed for {id}"), e),
        }),
        WorkerCmd::CacheClear => Some(match client.request("cache.clear", json!({})) {
            Ok(value) => {
                if value.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
                    "cache disabled; nothing cleared".to_string()
                } else if value.get("cleared").and_then(|v| v.as_bool()) == Some(true) {
                    format!(
                        "cache cleared: {} entries, {} freed",
                        ju64(&value, "entries_removed").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
                        format_bytes(ju64(&value, "bytes_freed"))
                    )
                } else {
                    format!("cache clear declined: {}", jstr(&value, "error").unwrap_or("unknown reason"))
                }
            }
            Err(e) => rpc_error("cache clear failed", e),
        }),
        WorkerCmd::Refresh | WorkerCmd::Select(_) | WorkerCmd::Quit => None,
    }
}
