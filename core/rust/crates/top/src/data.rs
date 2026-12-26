//! Coordinator data adapters and pure formatting/status helpers for the TUI.
//! Unknown values remain `None`/`N/A`; the UI never fabricates metrics.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use hope_ipc::{Client, ClientError};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub workspace_id: String,
    pub state: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub spec: Value,
}

impl SessionRow {
    pub fn is_terminal(&self) -> bool {
        matches!(self.state.as_str(), "SUCCEEDED" | "FAILED" | "CANCELLED")
    }

    pub fn workspace_label(&self) -> String {
        let trimmed = self.workspace_id.trim_end_matches('/');
        trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
    }

    pub fn priority(&self) -> String {
        jstr(&self.spec, "priority").unwrap_or("normal").to_string()
    }

    pub fn mode(&self) -> String {
        jstr(&self.spec, "mode").unwrap_or("balanced").to_string()
    }

    pub fn artifact(&self) -> String {
        jstr(&self.spec, "artifact").unwrap_or("apk").to_string()
    }

    pub fn framework(&self) -> String {
        jstr(&self.spec, "framework")
            .or_else(|| jstr(&self.spec, "adapter"))
            .unwrap_or("?")
            .to_string()
    }

    pub fn variant(&self) -> String {
        jstr(&self.spec, "variant").unwrap_or("release").to_string()
    }

    pub fn project_label(&self) -> String {
        let label = self.workspace_label();
        if label.is_empty() {
            "?".to_string()
        } else {
            label
        }
    }

    pub fn short_id(&self) -> String {
        let chars: Vec<char> = self.id.chars().collect();
        if chars.len() <= 12 {
            self.id.clone()
        } else {
            let head: String = chars.iter().take(8).collect();
            let tail: String = chars[chars.len() - 4..].iter().collect();
            format!("{head}…{tail}")
        }
    }

    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        let end = if self.is_terminal() { self.updated_at } else { now_ms };
        end.saturating_sub(self.created_at)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionStatus {
    pub events: Vec<Value>,
    pub logs: Vec<String>,
    pub reservation: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct Derived {
    pub reserved_bytes: Option<u64>,
    pub reserved_cpu_units: Option<u64>,
    pub observed_bytes: Option<u64>,
    pub artifact_result: Option<String>,
    pub artifact_path: Option<String>,
    pub artifact_size: Option<u64>,
    pub error: Option<String>,
    pub cleanup_confirmed: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct AppData {
    pub sessions: Vec<SessionRow>,
    pub statuses: HashMap<String, SessionStatus>,
    pub summary: Value,
    pub hello: Value,
    pub fetched_at_ms: u64,
}

impl Default for AppData {
    fn default() -> Self {
        Self {
            sessions: Vec::new(),
            statuses: HashMap::new(),
            summary: Value::Null,
            hello: Value::Null,
            fetched_at_ms: 0,
        }
    }
}

impl AppData {
    pub fn governor(&self) -> &Value {
        self.summary.get("governor").unwrap_or(&Value::Null)
    }

    pub fn telemetry(&self) -> &Value {
        self.summary.get("telemetry").unwrap_or(&Value::Null)
    }

    pub fn policy(&self) -> &Value {
        self.summary.get("policy").unwrap_or(&Value::Null)
    }

    pub fn cache(&self) -> &Value {
        self.summary.get("cache").unwrap_or(&Value::Null)
    }

    pub fn session(&self, id: &str) -> Option<&SessionRow> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn status(&self, id: &str) -> Option<&SessionStatus> {
        self.statuses.get(id)
    }

}

pub fn jstr<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

pub fn ju64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64())
}

pub fn jf64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

pub fn jbool(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

fn get_ptr<'a>(v: &'a Value, pointer: &str) -> Option<&'a Value> {
    v.pointer(pointer).or_else(|| {
        if pointer.starts_with('/') {
            None
        } else {
            v.get(pointer)
        }
    })
}

pub fn pointer_u64(v: &Value, pointer: &str) -> Option<u64> {
    get_ptr(v, pointer).and_then(|x| x.as_u64())
}

pub fn pointer_f64(v: &Value, pointer: &str) -> Option<f64> {
    get_ptr(v, pointer).and_then(|x| x.as_f64())
}

pub fn pointer_str<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    get_ptr(v, pointer).and_then(|x| x.as_str())
}

pub fn pointer_bool(v: &Value, pointer: &str) -> Option<bool> {
    get_ptr(v, pointer).and_then(|x| x.as_bool())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn format_bytes(bytes: Option<u64>) -> String {
    let Some(v) = bytes else { return "N/A".to_string() };
    if v < 1024 {
        format!("{v} B")
    } else if v < 1024 * 1024 {
        format!("{:.1} KiB", v as f64 / 1024.0)
    } else if v < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", v as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", v as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

pub fn format_clock_ms(ms: u64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return "--:--:--".to_string();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

pub fn clip(s: &str, width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if width == 0 {
        return String::new();
    }
    if chars.len() <= width {
        s.to_string()
    } else if width <= 3 {
        chars.into_iter().take(width).collect()
    } else {
        let mut out: String = chars.into_iter().take(width - 3).collect();
        out.push_str("...");
        out
    }
}

pub fn pad(s: &str, width: usize) -> String {
    let mut out = clip(s, width);
    let len = out.chars().count();
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

fn parse_row(v: &Value) -> Option<SessionRow> {
    let spec = v.get("spec").cloned().unwrap_or(Value::Null);
    Some(SessionRow {
        id: jstr(v, "id")?.to_string(),
        workspace_id: jstr(v, "workspace_id").unwrap_or("?").to_string(),
        state: jstr(v, "state").unwrap_or("UNKNOWN").to_string(),
        created_at: ju64(v, "created_at").unwrap_or(0),
        updated_at: ju64(v, "updated_at").unwrap_or(0),
        spec,
    })
}

fn state_sort(s: &SessionRow) -> (u8, u64, String) {
    let rank = if s.is_terminal() { 1 } else { 0 };
    let time = if rank == 0 { s.created_at } else { u64::MAX - s.updated_at };
    (rank, time, s.id.clone())
}

fn parse_status(v: &Value) -> SessionStatus {
    let events = v.get("events").and_then(|e| e.as_array()).cloned().unwrap_or_default();
    let reservation = v.get("reservation").filter(|r| !r.is_null()).cloned();
    let logs_obj = v.get("logs").cloned().unwrap_or(Value::Null);
    let logs = logs_obj
        .get("lines")
        .and_then(|l| l.as_array())
        .map(|lines| lines.iter().filter_map(|l| l.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    SessionStatus {
        events,
        logs,
        reservation,
    }
}

/// Fetch the summary, session list and statuses needed by plain and interactive views.
pub fn fetch_data(
    client: &mut Client,
    hello: &Value,
    selected_id: Option<&str>,
) -> Result<AppData, ClientError> {
    let summary = client.request("report.get", json!({}))?;
    let list = client.request("session.list", json!({"limit": 500}))?;
    let mut sessions: Vec<SessionRow> = list
        .get("sessions")
        .and_then(|s| s.as_array())
        .map(|rows| rows.iter().filter_map(parse_row).collect())
        .unwrap_or_default();
    sessions.sort_by_key(state_sort);

    let mut wanted: HashSet<String> = HashSet::new();
    if let Some(id) = selected_id {
        wanted.insert(id.to_string());
    }
    let mut non_terminal = 0usize;
    for row in &sessions {
        if !row.is_terminal() && non_terminal < 32 {
            wanted.insert(row.id.clone());
            non_terminal += 1;
        }
    }
    if wanted.is_empty() {
        if let Some(first) = sessions.first() {
            wanted.insert(first.id.clone());
        }
    }
    let mut statuses = HashMap::new();
    for id in wanted {
        if let Ok(status) = client.request("session.status", json!({"session_id": id})) {
            statuses.insert(id, parse_status(&status));
        }
    }
    Ok(AppData {
        sessions,
        statuses,
        summary,
        hello: hello.clone(),
        fetched_at_ms: now_ms(),
    })
}

pub fn derive_status(status: Option<&SessionStatus>) -> Derived {
    let mut d = Derived::default();
    let Some(status) = status else { return d };
    if let Some(reservation) = &status.reservation {
        d.reserved_bytes = ju64(reservation, "memory_bytes");
        d.reserved_cpu_units = ju64(reservation, "cpu_units");
    }
    for ev in &status.events {
        let payload = ev.get("payload").unwrap_or(&Value::Null);
        let kind = jstr(ev, "type").unwrap_or("");
        if d.observed_bytes.is_none() {
            if let Some(peak) = ju64(payload, "peak_rss_bytes") {
                d.observed_bytes = Some(peak);
            }
        }
        if kind == "artifact.verification" {
            if let Some(verified) = jbool(payload, "verified") {
                d.artifact_result = Some(if verified { "verified" } else { "failed" }.to_string());
            }
            if let Some(first) = payload.get("artifacts").and_then(|a| a.as_array()).and_then(|a| a.first()) {
                if let Some(path) = jstr(first, "path") {
                    d.artifact_path = Some(path.to_string());
                }
                d.artifact_size = ju64(first, "size");
            }
        }
        if kind == "session.state_changed" {
            if let Some(cleanup) = jbool(payload, "cleanup_confirmed") {
                d.cleanup_confirmed = Some(cleanup);
            }
            if jstr(payload, "to") == Some("FAILED") && d.error.is_none() {
                let code = jstr(payload, "error_code").or_else(|| jstr(payload, "code"));
                let reason = jstr(payload, "reason").or_else(|| jstr(payload, "message"));
                d.error = Some(match (code, reason) {
                    (Some(c), Some(r)) => format!("{c}: {r}"),
                    (Some(c), None) => c.to_string(),
                    (None, Some(r)) => r.to_string(),
                    (None, None) => "failed".to_string(),
                });
            }
        }
    }
    d
}

pub fn queue_reason(data: &AppData, row: &SessionRow) -> Option<String> {
    match row.state.as_str() {
        "PAUSED" => Some("paused by user (no new admission)".into()),
        "QUEUED" => {
            let healthy = jbool(data.policy(), "healthy").unwrap_or(true);
            if !healthy {
                return Some("policy unavailable".into());
            }
            let pressure = jstr(data.governor(), "pressure").unwrap_or("unknown");
            if pressure != "normal" {
                return Some(format!("pressure {pressure}"));
            }
            let adm = data.governor().get("admission");
            let light = adm.and_then(|a| jstr(a, "light")).unwrap_or("?");
            let heavy = adm.and_then(|a| jstr(a, "heavy")).unwrap_or("?");
            if light != "allowed" || heavy != "allowed" {
                return Some(format!("admission light={light} heavy={heavy}"));
            }
            Some("waiting for budget/queue".into())
        }
        "SUBMITTED" | "VALIDATING" => Some("validating project/toolchain".into()),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Success,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub time_ms: Option<u64>,
    pub level: LogLevel,
    pub source: String,
    pub message: String,
    pub session_id: Option<String>,
}

fn event_level(kind: &str, payload: &Value) -> LogLevel {
    if matches!(kind, "session.state_changed")
        && (jstr(payload, "to") == Some("FAILED") || jstr(payload, "to") == Some("CANCELLED"))
    {
        return LogLevel::Error;
    }
    if kind == "artifact.verification" {
        return if jbool(payload, "verified") == Some(true) {
            LogLevel::Success
        } else {
            LogLevel::Error
        };
    }
    if kind == "session.state_changed" && jstr(payload, "to") == Some("SUCCEEDED") {
        return LogLevel::Success;
    }
    if kind.contains("failed") || kind.contains("interrupted") {
        return LogLevel::Error;
    }
    if kind == "governor.pressure_changed" {
        let state = jstr(payload, "state").unwrap_or("normal");
        return if state == "normal" { LogLevel::Info } else { LogLevel::Warn };
    }
    if kind.contains("rejected") || kind.contains("expired") || kind == "artifact.discovery" {
        return LogLevel::Warn;
    }
    LogLevel::Info
}

fn event_message(kind: &str, payload: &Value) -> String {
    match kind {
        "session.created" => "session created".into(),
        "session.state_changed" => {
            let from = jstr(payload, "from").unwrap_or("?");
            let to = jstr(payload, "to").unwrap_or("?");
            let mut msg = format!("state {from} -> {to}");
            if let Some(code) = jstr(payload, "error_code").or_else(|| jstr(payload, "code")) {
                msg.push_str(&format!(" ({code})"));
            }
            if let Some(reason) = jstr(payload, "reason") {
                msg.push_str(&format!(": {reason}"));
            }
            if let Some(cleanup) = jbool(payload, "cleanup_confirmed") {
                msg.push_str(&format!(" cleanup_confirmed={cleanup}"));
            }
            msg
        }
        "reservation.created" => format!(
            "reserved memory {} / cpu {}",
            format_bytes(ju64(payload, "memory_bytes")),
            ju64(payload, "cpu_units").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())
        ),
        "reservation.released" => format!(
            "reservation released{}",
            jstr(payload, "reason").map(|r| format!(": {r}")).unwrap_or_default()
        ),
        "process.started" => format!(
            "process started pid {}",
            ju64(payload, "pid").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())
        ),
        "process.exited" => format!(
            "process exited code {}",
            payload.get("exit_code").and_then(|v| v.as_i64()).map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())
        ),
        "artifact.verification" => {
            if jbool(payload, "verified") == Some(true) {
                let path = pointer_str(payload, "/artifacts/0/path").unwrap_or("?");
                format!("artifact verified: {path}")
            } else {
                format!(
                    "artifact verification failed: {} {}",
                    jstr(payload, "code").unwrap_or("?"),
                    jstr(payload, "message").unwrap_or("")
                )
            }
        }
        "artifact.discovery" => format!(
            "artifact discovery found {} artifact(s)",
            ju64(payload, "found").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())
        ),
        "governor.pressure_changed" => format!(
            "pressure {} -> {}",
            jstr(payload, "previous").unwrap_or("?"),
            jstr(payload, "state").unwrap_or("?")
        ),
        "governor.policy_changed" => format!(
            "policy changed generation {} -> {}",
            ju64(payload, "previous_generation").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
            ju64(payload, "generation").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())
        ),
        "cache.artifact" => format!(
            "cache {} stored={} tampered={} size={}",
            if jbool(payload, "hit") == Some(true) { "hit" } else { "miss" },
            jbool(payload, "stored").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
            jbool(payload, "tampered").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
            format_bytes(ju64(payload, "size_bytes"))
        ),
        "policy.worker_ready" => "policy worker ready".into(),
        "policy.worker_failed" => format!(
            "policy worker failed: {}",
            jstr(payload, "reason").unwrap_or("?")
        ),
        "policy.fallback_activated" => "Rust fallback policy active".into(),
        "policy.proposal_applied" => format!(
            "admission {} for {} via {}",
            jstr(payload, "source").unwrap_or("?"),
            jstr(payload, "session_id").unwrap_or("?"),
            jstr(payload, "reservation_id").unwrap_or("?")
        ),
        "policy.proposal_rejected" => format!(
            "admission rejected {}: {}",
            jstr(payload, "session_id").unwrap_or("?"),
            jstr(payload, "reason").unwrap_or("?")
        ),
        _ => kind.to_string(),
    }
}

/// Combine event records (from the selected/active session statuses) and raw
/// build log lines into bounded, chronologically ordered display entries.
pub fn collect_logs(data: &AppData, selected_id: Option<&str>, limit: usize) -> Vec<LogEntry> {
    let mut entries: Vec<LogEntry> = Vec::new();
    for (session_id, status) in &data.statuses {
        if let Some(selected) = selected_id {
            if session_id != selected && data.session(session_id).map(|s| s.is_terminal()).unwrap_or(true) {
                continue;
            }
        }
        for ev in &status.events {
            let kind = jstr(ev, "type").unwrap_or("event");
            let payload = ev.get("payload").unwrap_or(&Value::Null);
            entries.push(LogEntry {
                time_ms: ju64(ev, "created_at"),
                level: event_level(kind, payload),
                source: jstr(ev, "session_id").unwrap_or("coordinator").to_string(),
                message: event_message(kind, payload),
                session_id: jstr(ev, "session_id").map(|s| s.to_string()),
            });
        }
        if selected_id == Some(session_id.as_str()) {
            for line in &status.logs {
                let lower = line.to_lowercase();
                let level = if lower.contains("error") || lower.contains("failed") || lower.contains("exception") {
                    LogLevel::Error
                } else if lower.contains("warn") {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                };
                entries.push(LogEntry {
                    time_ms: None,
                    level,
                    source: "build".to_string(),
                    message: line.clone(),
                    session_id: Some(session_id.clone()),
                });
            }
        }
    }
    entries.sort_by(|a, b| {
        let ta = a.time_ms.unwrap_or(u64::MAX.saturating_sub(1));
        let tb = b.time_ms.unwrap_or(u64::MAX.saturating_sub(1));
        ta.cmp(&tb)
    });
    if entries.len() > limit {
        entries.split_off(entries.len() - limit)
    } else {
        entries
    }
}
