//! Minimal blocking client helper for the Hope coordinator protocol.
//!
//! Usage:
//!   hope-client [--socket PATH | --home DIR] [--events N] [--timeout-ms MS] <method> [params-json]
//!
//! Performs `hello` first, then sends `<method>` with the given JSON object
//! params. Prints the result JSON (or an error object and exit code 1). For
//! `events.subscribe`, also prints up to `--events N` streamed events.

use std::process::ExitCode;
use std::time::Duration;

use serde_json::{json, Value};

use hope_ipc::{Client, ClientError};

fn usage() -> &'static str {
    "usage: hope-client [--socket PATH | --home DIR] [--events N] [--timeout-ms MS] <method> [params-json]"
}

fn default_socket() -> Option<std::path::PathBuf> {
    if let Some(home) = std::env::var_os("HOPE_HOME") {
        if !home.is_empty() {
            return Some(std::path::PathBuf::from(home).join("run").join("coordinator.sock"));
        }
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        std::path::PathBuf::from(home)
            .join(".hope")
            .join("run")
            .join("coordinator.sock"),
    )
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut socket: Option<std::path::PathBuf> = None;
    let mut events: u64 = 0;
    let mut timeout_ms: u64 = 5_000;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    eprintln!("missing value for --socket\n{}", usage());
                    return ExitCode::from(2);
                };
                socket = Some(std::path::PathBuf::from(value));
            }
            "--home" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    eprintln!("missing value for --home\n{}", usage());
                    return ExitCode::from(2);
                };
                socket = Some(
                    std::path::PathBuf::from(value)
                        .join("run")
                        .join("coordinator.sock"),
                );
            }
            "--events" => {
                i += 1;
                let parsed = args.get(i).and_then(|v| v.parse::<u64>().ok());
                let Some(n) = parsed else {
                    eprintln!("invalid value for --events\n{}", usage());
                    return ExitCode::from(2);
                };
                events = n;
            }
            "--timeout-ms" => {
                i += 1;
                let parsed = args.get(i).and_then(|v| v.parse::<u64>().ok());
                let Some(n) = parsed else {
                    eprintln!("invalid value for --timeout-ms\n{}", usage());
                    return ExitCode::from(2);
                };
                timeout_ms = n;
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            flag if flag.starts_with("--") => {
                eprintln!("unknown option {flag}\n{}", usage());
                return ExitCode::from(2);
            }
            value => positional.push(value.to_string()),
        }
        i += 1;
    }
    let Some(method) = positional.first().cloned() else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
    let params: Value = match positional.get(1) {
        None => json!({}),
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                eprintln!("params must be a JSON object");
                return ExitCode::from(2);
            }
            Err(e) => {
                eprintln!("invalid params JSON: {e}");
                return ExitCode::from(2);
            }
        },
    };
    let Some(socket) = socket.or_else(default_socket) else {
        eprintln!("no socket path: pass --socket PATH or --home DIR (HOME is unset)");
        return ExitCode::from(2);
    };

    let mut client = match Client::connect(&socket) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("hope-client: cannot connect to {}: {e}", socket.display());
            return ExitCode::from(1);
        }
    };
    match client.hello() {
        Ok(info) => {
            if method == "hello" {
                println!("{}", serde_json::to_string_pretty(&info).unwrap_or_default());
                return ExitCode::SUCCESS;
            }
        }
        Err(e) => {
            eprintln!("hope-client: hello failed: {e}");
            return ExitCode::from(1);
        }
    }
    let request_id = client.next_request_id();
    let response = match client.request_with_id(&request_id, &method, params) {
        Ok(response) => response,
        Err(e) => {
            eprintln!("hope-client: request failed: {e}");
            return ExitCode::from(1);
        }
    };
    match response {
        Ok(result) => {
            println!("{}", serde_json::to_string_pretty(&result).unwrap_or_default());
            if method == "events.subscribe" && events > 0 {
                let per_event = Duration::from_millis(timeout_ms.max(1));
                for _ in 0..events {
                    match client.recv_event(Some(per_event)) {
                        Ok(event) => {
                            println!("{}", serde_json::to_string(&event).unwrap_or_default());
                        }
                        Err(ClientError::Timeout) => break,
                        Err(e) => {
                            eprintln!("hope-client: event stream ended: {e}");
                            return ExitCode::from(1);
                        }
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let payload = serde_json::json!({"error": {"code": err.code, "message": err.message, "data": err.data}});
            eprintln!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
            ExitCode::from(1)
        }
    }
}
