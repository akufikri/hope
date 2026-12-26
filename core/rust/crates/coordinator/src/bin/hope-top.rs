//! `hope top`: optional interactive terminal dashboard (docs/TUI-DESIGN-SYSTEM.md).
//!
//! Read-only against the coordinator except an explicit, confirmed
//! `session.cancel` for the selected session. Text labels always carry state;
//! color is optional (`NO_COLOR` / `--no-color`); unknown metrics print `N/A`,
//! never zero. Refresh is bounded and key polling uses `poll(2)` (no busy spin).

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use hope_ipc::{Client, ClientError};

const EXIT_USAGE: u8 = 2;
const EXIT_ENV: u8 = 3;
const EXIT_COORDINATOR: u8 = 7;
const DEFAULT_REFRESH_MS: u64 = 1000;

#[derive(Debug, Clone)]
struct Args {
    socket: Option<PathBuf>,
    home: Option<PathBuf>,
    refresh_ms: u64,
    once: bool,
    no_color: bool,
}

fn usage() -> &'static str {
    "usage: hope-top [--socket PATH | --home DIR] [--refresh-ms N] [--once] [--no-color]\n\
     keys: up/down or j/k select, c cancel (confirm y/n), r refresh, q quit"
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut out = Args {
        socket: None,
        home: None,
        refresh_ms: DEFAULT_REFRESH_MS,
        once: false,
        no_color: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                i += 1;
                let v = args.get(i).ok_or("missing value for --socket")?;
                if v.is_empty() { return Err("empty --socket".into()); }
                out.socket = Some(PathBuf::from(v));
            }
            "--home" => {
                i += 1;
                let v = args.get(i).ok_or("missing value for --home")?;
                if v.is_empty() { return Err("empty --home".into()); }
                out.home = Some(PathBuf::from(v));
            }
            "--refresh-ms" => {
                i += 1;
                let v = args.get(i).ok_or("missing value for --refresh-ms")?;
                let n: u64 = v.parse().map_err(|_| "--refresh-ms must be an integer 100..=10000")?;
                if !(100..=10_000).contains(&n) {
                    return Err("--refresh-ms must be 100..=10000".into());
                }
                out.refresh_ms = n;
            }
            "--once" => out.once = true,
            "--no-color" => out.no_color = true,
            "-h" | "--help" => return Err("help".into()),
            other if other.starts_with("--") => return Err(format!("unknown option {other}")),
            other => return Err(format!("unexpected argument {other}")),
        }
        i += 1;
    }
    Ok(out)
}

fn resolve_socket(args: &Args) -> Option<PathBuf> {
    if let Some(s) = &args.socket {
        return Some(s.clone());
    }
    if let Some(h) = &args.home {
        return Some(h.join("run/coordinator.sock"));
    }
    if let Ok(home) = std::env::var("HOPE_HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join("run/coordinator.sock"));
        }
    }
    let home = std::env::var("HOME").ok()?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".hope/run/coordinator.sock"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn format_bytes(bytes: Option<u64>) -> String {
    let Some(v) = bytes else { return "N/A".to_string(); };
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

fn jstr<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn ju64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64())
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "SUCCEEDED" | "FAILED" | "CANCELLED")
}

#[derive(Debug, Clone)]
struct SessionRow {
    id: String,
    workspace: String,
    state: String,
    priority: String,
    mode: String,
    artifact: String,
    created_at: u64,
    updated_at: u64,
}

#[derive(Debug, Clone, Default)]
struct Derived {
    reserved_bytes: Option<u64>,
    observed_bytes: Option<u64>,
    artifact_result: Option<String>,
    artifact_path: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct Data {
    sessions: Vec<SessionRow>,
    derived: HashMap<String, Derived>,
    governor: Value,
    telemetry: Value,
    policy: Value,
    updated_at_ms: u64,
}

fn parse_row(v: &Value) -> Option<SessionRow> {
    let spec = v.get("spec").cloned().unwrap_or(Value::Null);
    Some(SessionRow {
        id: jstr(v, "id")?.to_string(),
        workspace: jstr(v, "workspace_id").unwrap_or("?").to_string(),
        state: jstr(v, "state").unwrap_or("UNKNOWN").to_string(),
        priority: jstr(&spec, "priority").unwrap_or("normal").to_string(),
        mode: jstr(&spec, "mode").unwrap_or("balanced").to_string(),
        artifact: jstr(&spec, "artifact").unwrap_or("apk").to_string(),
        created_at: ju64(v, "created_at").unwrap_or(0),
        updated_at: ju64(v, "updated_at").unwrap_or(0),
    })
}

fn state_sort(s: &SessionRow) -> (u8, u64, String) {
    let rank = if is_terminal(&s.state) { 1 } else { 0 };
    let time = if rank == 0 { s.created_at } else { u64::MAX - s.updated_at };
    (rank, time, s.id.clone())
}

fn derive_status(status: &Value) -> Derived {
    let mut d = Derived::default();
    if let Some(res) = status.get("reservation").and_then(|r| r.get("memory_bytes")).and_then(|v| v.as_u64()) {
        d.reserved_bytes = Some(res);
    }
    if let Some(events) = status.get("events").and_then(|e| e.as_array()) {
        for ev in events.iter().rev() {
            let kind = jstr(ev, "type").unwrap_or("");
            let payload = ev.get("payload").unwrap_or(&Value::Null);
            if d.observed_bytes.is_none() {
                if let Some(peak) = ju64(payload, "peak_rss_bytes") {
                    d.observed_bytes = Some(peak);
                }
            }
            if d.artifact_result.is_none() && kind == "artifact.verification" {
                if let Some(verified) = payload.get("verified").and_then(|v| v.as_bool()) {
                    d.artifact_result = Some(if verified { "verified".into() } else { "failed".into() });
                }
                if d.artifact_path.is_none() {
                    d.artifact_path = payload
                        .get("artifacts")
                        .and_then(|a| a.as_array())
                        .and_then(|a| a.first())
                        .and_then(|a| jstr(a, "path"))
                        .map(|s| s.to_string());
                }
            }
            if d.error.is_none() && kind == "session.state_changed" && jstr(payload, "to") == Some("FAILED") {
                let code = jstr(payload, "code").or_else(|| jstr(payload, "error_code"));
                let reason = jstr(payload, "reason");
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

fn queue_reason(state: &str, data: &Data) -> Option<String> {
    match state {
        "PAUSED" => Some("paused by user (no new admission)".into()),
        "QUEUED" => {
            let healthy = data.policy.get("healthy").and_then(|v| v.as_bool()).unwrap_or(true);
            if !healthy {
                return Some("policy unavailable".into());
            }
            let pressure = data.governor.get("pressure").and_then(|v| v.as_str()).unwrap_or("unknown");
            if pressure != "normal" {
                return Some(format!("pressure {pressure}"));
            }
            let adm = data.governor.get("admission");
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

fn fetch_data(client: &mut Client, selected_id: Option<&str>) -> Result<Data, ClientError> {
    let list = client.request("session.list", json!({"limit": 500}))?;
    let mut sessions: Vec<SessionRow> = list
        .get("sessions")
        .and_then(|s| s.as_array())
        .map(|rows| rows.iter().filter_map(parse_row).collect())
        .unwrap_or_default();
    sessions.sort_by_key(state_sort);
    let gov = client.request("governor.snapshot", json!({}))?;
    let governor = gov.get("governor").cloned().unwrap_or(Value::Null);
    let telemetry = gov.get("telemetry").cloned().unwrap_or(Value::Null);
    let policy = gov.get("policy").cloned().unwrap_or(Value::Null);
    let mut data = Data {
        sessions,
        derived: HashMap::new(),
        governor,
        telemetry,
        policy,
        updated_at_ms: now_ms(),
    };
    for row in &data.sessions {
        if !is_terminal(&row.state) || selected_id == Some(row.id.as_str()) {
            if let Ok(status) = client.request("session.status", json!({"session_id": row.id})) {
                data.derived.insert(row.id.clone(), derive_status(&status));
            }
        }
    }
    Ok(data)
}

fn clip(s: &str, width: usize) -> String {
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

fn pad(s: &str, width: usize) -> String {
    let mut out = clip(s, width);
    let len = out.chars().count();
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

fn paint(line: &str, code: &str, color: bool) -> String {
    if color && !code.is_empty() {
        format!("\x1b[{code}m{line}\x1b[0m")
    } else {
        line.to_string()
    }
}

fn state_color(state: &str, selected: bool) -> &'static str {
    if selected {
        return "1;7";
    }
    match state {
        "RUNNING" | "VERIFYING" | "RESERVED" => "33",
        "SUCCEEDED" => "32",
        "FAILED" => "31",
        "CANCELLED" => "35",
        "QUEUED" | "PAUSED" => "36",
        _ => "2",
    }
}

fn workspace_label(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_string()
}

fn elapsed(row: &SessionRow, now: u64) -> u64 {
    let end = if is_terminal(&row.state) { row.updated_at } else { now };
    end.saturating_sub(row.created_at)
}

fn header_lines(data: &Data, width: usize) -> Vec<String> {
    let pressure = data.governor.get("pressure").and_then(|v| v.as_str()).unwrap_or("N/A");
    let cap = data
        .governor
        .pointer("/capacity/memory_bytes")
        .and_then(|v| v.as_u64());
    let reserved = data.governor.get("reserved_memory_bytes").and_then(|v| v.as_u64());
    let active = data.sessions.iter().filter(|s| !is_terminal(&s.state)).count();
    let engine = data.policy.get("engine").and_then(|v| v.as_str()).unwrap_or("N/A");
    let healthy = data.policy.get("healthy").and_then(|v| v.as_bool());
    let healthy_txt = match healthy { Some(true) => "healthy", Some(false) => "unhealthy", None => "N/A" };
    let load = data.telemetry.pointer("/cpu/load_average_1m").and_then(|v| v.as_f64());
    let cores = data.telemetry.pointer("/cpu/logical_cores").and_then(|v| v.as_u64());
    let load_txt = match (load, cores) {
        (Some(l), Some(c)) => format!("{l:.2}/{c}"),
        (Some(l), None) => format!("{l:.2}"),
        _ => "N/A".into(),
    };
    vec![
        clip(&format!(
            "Hope top | pressure {} | sessions {}/{} | policy {} {} | cpu load {}",
            pressure, active, data.sessions.len(), engine, healthy_txt, load_txt
        ), width),
        clip(&format!(
            "resources reserved {} / capacity {} | refresh keys: q quit, c cancel, r refresh | {}",
            format_bytes(reserved), format_bytes(cap), format_duration(elapsed_since(data.updated_at_ms))
        ), width),
    ]
}

fn elapsed_since(t: u64) -> u64 {
    now_ms().saturating_sub(t)
}

fn row_line(row: &SessionRow, derived: Option<&Derived>, now: u64, selected: bool, width: usize) -> String {
    let marker = if selected { ">" } else { " " };
    let reserved = derived.and_then(|d| d.reserved_bytes);
    let observed = derived.and_then(|d| d.observed_bytes);
    let art = derived.and_then(|d| d.artifact_result.as_deref()).unwrap_or("N/A");
    let id = clip(&row.id, 14);
    let line = if width >= 82 {
        format!(
            "{} {} {} {} {} {} {} {} {} {}",
            marker,
            pad(&id, 14),
            pad(&row.state, 10),
            pad(&format!("{}/{}", row.priority, row.mode), 14),
            pad(&format_bytes(reserved), 10),
            pad(&format_bytes(observed), 10),
            pad(&format_duration(elapsed(row, now)), 8),
            pad(art, 8),
            row.artifact,
            clip(&workspace_label(&row.workspace), width.saturating_sub(90)),
        )
    } else if width >= 48 {
        format!(
            "{} {} {} {} {} {} {} {} {}",
            marker,
            pad(&id, 12),
            pad(&row.state, 10),
            row.priority,
            format_bytes(reserved),
            format_bytes(observed),
            format_duration(elapsed(row, now)),
            art,
            workspace_label(&row.workspace),
        )
    } else {
        format!("{} {} {} {}", marker, clip(&row.id, 10), row.state, format_duration(elapsed(row, now)))
    };
    clip(&line, width)
}

fn detail_lines(data: &Data, selected: usize, width: usize) -> Vec<String> {
    let Some(row) = data.sessions.get(selected) else { return vec![]; };
    let d = data.derived.get(&row.id);
    let reserved = d.and_then(|d| d.reserved_bytes);
    let observed = d.and_then(|d| d.observed_bytes);
    let art = d.and_then(|d| d.artifact_result.as_deref()).unwrap_or("N/A");
    let art_path = d.and_then(|d| d.artifact_path.as_deref()).unwrap_or("N/A");
    let err = d.and_then(|d| d.error.as_deref()).unwrap_or("N/A");
    let reason = queue_reason(&row.state, data).unwrap_or_else(|| "-".into());
    vec![
        clip(&format!("selected: {} ({}) workspace {}", row.id, row.state, row.workspace), width),
        clip(&format!("queue reason: {} | est/reserved mem {} | observed peak mem {}", reason, format_bytes(reserved), format_bytes(observed)), width),
        clip(&format!("artifact: {} path {} | error {}", art, art_path, err), width),
    ]
}

fn render_plain(data: &Data, selected: usize, width: usize) -> Vec<String> {
    let now = now_ms();
    let mut lines = header_lines(data, width);
    lines.push(clip("  ID             STATE      PRI/MODE       EST/RES   OBS       ELAPSED  ART      WORKSPACE", width));
    if data.sessions.is_empty() {
        lines.push("No sessions.".into());
    } else {
        for (idx, row) in data.sessions.iter().enumerate() {
            lines.push(row_line(row, data.derived.get(&row.id), now, idx == selected, width));
        }
        lines.extend(detail_lines(data, selected, width));
    }
    lines
}

fn render_screen(
    data: &Data,
    selected: usize,
    width: usize,
    height: usize,
    color: bool,
    confirm: Option<&str>,
) -> Vec<String> {
    let now = now_ms();
    let mut lines = header_lines(data, width);
    if data.sessions.is_empty() {
        lines.push(clip("No sessions.", width));
        lines.push(clip("q quit | r refresh", width));
        return lines;
    }
    let footer = match confirm {
        Some(id) => format!("Cancel session {}? [y/N] (n/ESC keep)", id),
        None => "q quit | up/down or j/k select | c cancel | r refresh".to_string(),
    };
    let details = detail_lines(data, selected, width);
    let fixed = lines.len() + 1 + details.len() + 1;
    let visible_rows = height.saturating_sub(fixed).max(1);
    let offset = if selected >= visible_rows {
        selected + 1 - visible_rows
    } else {
        0
    };
    lines.push(clip("  ID             STATE      PRI/MODE       EST/RES   OBS       ELAPSED  ART      WORKSPACE", width));
    for idx in offset..data.sessions.len().min(offset + visible_rows) {
        let row = &data.sessions[idx];
        let plain = row_line(row, data.derived.get(&row.id), now, idx == selected, width);
        lines.push(paint(&plain, state_color(&row.state, idx == selected), color));
    }
    lines.extend(details.into_iter().map(|l| clip(&l, width)));
    lines.push(if confirm.is_some() {
        paint(&clip(&footer, width), "1;33", color)
    } else {
        clip(&footer, width)
    });
    lines.truncate(height.max(1));
    lines
}

struct RawMode {
    saved: libc::termios,
    active: bool,
}

impl RawMode {
    fn enter() -> io::Result<Self> {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut saved) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSAFLUSH, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            let _ = std::io::stdout().write_all(b"\x1b[?25l");
            Ok(RawMode { saved, active: true })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = libc::tcsetattr(0, libc::TCSAFLUSH, &self.saved);
            }
            let _ = std::io::stdout().write_all(b"\x1b[?25h\r\n");
        }
    }
}

fn tty_size() -> (usize, usize) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            (ws.ws_col as usize, ws.ws_row as usize)
        } else {
            (80, 24)
        }
    }
}

fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    Quit,
    Cancel,
    Refresh,
    Yes,
    No,
    Esc,
    Other,
}

fn read_byte() -> Option<u8> {
    let mut b = 0u8;
    let n = unsafe { libc::read(0, &mut b as *mut u8 as *mut libc::c_void, 1) };
    if n == 1 { Some(b) } else { None }
}

fn poll_input(timeout_ms: i64) -> bool {
    let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms.clamp(-1, i32::MAX as i64) as i32) };
    rc > 0 && (pfd.revents & libc::POLLIN) != 0
}

fn read_key(timeout_ms: i64) -> Option<Key> {
    if !poll_input(timeout_ms) {
        return None;
    }
    let b = read_byte()?;
    Some(match b {
        b'q' => Key::Quit,
        b'k' => Key::Up,
        b'j' => Key::Down,
        b'c' => Key::Cancel,
        b'r' => Key::Refresh,
        b'y' | b'Y' => Key::Yes,
        b'n' | b'N' => Key::No,
        0x1b => {
            if !poll_input(25) {
                return Some(Key::Esc);
            }
            let second = read_byte();
            if second == Some(b'[') || second == Some(b'O') {
                if poll_input(25) {
                    match read_byte() {
                        Some(b'A') => Key::Up,
                        Some(b'B') => Key::Down,
                        _ => Key::Other,
                    }
                } else {
                    Key::Esc
                }
            } else {
                Key::Esc
            }
        }
        _ => Key::Other,
    })
}

fn draw(lines: &[String]) -> io::Result<()> {
    let mut out = String::from("\x1b[H\x1b[2J");
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
        }
        out.push_str(line);
    }
    let mut stdout = io::stdout();
    stdout.write_all(out.as_bytes())?;
    stdout.flush()
}

fn print_once(data: &Data) -> io::Result<()> {
    let mut lines = render_plain(data, 0, 120);
    lines.push("keys (interactive TTY): q quit | up/down select | c cancel with y/n confirmation | r refresh".into());
    let mut stdout = io::stdout();
    for line in lines {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()
}

fn color_enabled(args: &Args) -> bool {
    if args.no_color {
        return false;
    }
    if std::env::var_os("NO_COLOR").map(|v| !v.is_empty()).unwrap_or(false) {
        return false;
    }
    if std::env::var_os("TERM").map(|v| v == "dumb").unwrap_or(false) {
        return false;
    }
    true
}

fn run(args: Args) -> Result<u8, (u8, String)> {
    let Some(socket) = resolve_socket(&args) else {
        return Err((EXIT_ENV, "cannot resolve coordinator socket: set --socket, --home, HOPE_HOME or HOME".into()));
    };
    let mut client = Client::connect(&socket).map_err(|e| (EXIT_ENV, format!("cannot connect to coordinator at {}: {e}", socket.display())))?;
    client
        .hello()
        .map_err(|e| (EXIT_COORDINATOR, format!("coordinator hello failed: {e}")))?;

    if args.once || !is_tty(0) || !is_tty(1) {
        let data = fetch_data(&mut client, None).map_err(|e| (EXIT_COORDINATOR, format!("dashboard refresh failed: {e}")))?;
        print_once(&data).map_err(|e| (EXIT_COORDINATOR, format!("cannot write stdout: {e}")))?;
        return Ok(0);
    }

    let _raw = RawMode::enter().map_err(|e| (EXIT_ENV, format!("cannot enter terminal raw mode: {e}")))?;
    let color = color_enabled(&args);
    let mut selected_id: Option<String> = None;
    let mut confirm: Option<String> = None;
    let mut notice: Option<String> = None;
    let interval = Duration::from_millis(args.refresh_ms);

    loop {
        let data = fetch_data(&mut client, selected_id.as_deref())
            .map_err(|e| (EXIT_COORDINATOR, format!("dashboard refresh failed: {e}")))?;
        if selected_id.as_deref().map(|id| data.sessions.iter().any(|s| s.id == id)).unwrap_or(false) == false {
            selected_id = data.sessions.first().map(|s| s.id.clone());
        }
        let mut selected = selected_id
            .as_deref()
            .and_then(|id| data.sessions.iter().position(|s| s.id == id))
            .unwrap_or(0);
        let mut last_size = tty_size();
        let screen = render_screen_with_notice(&data, selected, last_size.0, last_size.1, color, confirm.as_deref(), notice.as_deref());
        draw(&screen).map_err(|e| (EXIT_COORDINATOR, format!("cannot write terminal: {e}")))?;
        let deadline = Instant::now() + interval;
        let mut need_refresh = false;
        while !need_refresh && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now()).as_millis() as i64;
            let wait = remaining.clamp(10, 100);
            let size = tty_size();
            if size != last_size {
                last_size = size;
                let screen = render_screen_with_notice(&data, selected, size.0, size.1, color, confirm.as_deref(), notice.as_deref());
                draw(&screen).map_err(|e| (EXIT_COORDINATOR, format!("cannot write terminal: {e}")))?;
            }
            let Some(key) = read_key(wait) else { continue; };
            if let Some(pending) = confirm.clone() {
                match key {
                    Key::Yes => {
                        match client.request("session.cancel", json!({"session_id": pending})) {
                            Ok(_) => notice = Some(format!("cancel requested for {pending}")),
                            Err(e) => notice = Some(format!("cancel failed: {e}")),
                        }
                        confirm = None;
                        need_refresh = true;
                    }
                    Key::No | Key::Esc => {
                        confirm = None;
                        notice = Some("cancel aborted".into());
                    }
                    Key::Quit => return Ok(0),
                    _ => {}
                }
            } else {
                match key {
                    Key::Quit => return Ok(0),
                    Key::Up if !data.sessions.is_empty() => {
                        selected = selected.saturating_sub(1);
                        selected_id = data.sessions.get(selected).map(|s| s.id.clone());
                        notice = None;
                    }
                    Key::Down if !data.sessions.is_empty() => {
                        selected = (selected + 1).min(data.sessions.len() - 1);
                        selected_id = data.sessions.get(selected).map(|s| s.id.clone());
                        notice = None;
                    }
                    Key::Cancel => {
                        if let Some(row) = data.sessions.get(selected) {
                            confirm = Some(row.id.clone());
                            notice = None;
                        }
                    }
                    Key::Refresh => need_refresh = true,
                    _ => {}
                }
            }
            if !need_refresh && Instant::now() < deadline {
                let size = tty_size();
                let screen = render_screen_with_notice(&data, selected, size.0, size.1, color, confirm.as_deref(), notice.as_deref());
                draw(&screen).map_err(|e| (EXIT_COORDINATOR, format!("cannot write terminal: {e}")))?;
            }
        }
    }
}

fn render_screen_with_notice(
    data: &Data,
    selected: usize,
    width: usize,
    height: usize,
    color: bool,
    confirm: Option<&str>,
    notice: Option<&str>,
) -> Vec<String> {
    let mut lines = render_screen(data, selected, width, height, color, confirm);
    if let Some(msg) = notice {
        lines.pop();
        let footer = format!("{msg} | q quit c cancel r refresh");
        lines.push(clip(&footer, width));
    }
    lines.truncate(height.max(1));
    lines
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&raw) {
        Ok(args) => args,
        Err(msg) if msg == "help" => {
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            eprintln!("hope-top: {msg}\n{}", usage());
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match run(args) {
        Ok(code) => ExitCode::from(code),
        Err((code, msg)) => {
            eprintln!("hope-top: {msg}");
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_never_fabricates_unknowns() {
        assert_eq!(format_bytes(None), "N/A");
        assert_eq!(format_bytes(Some(1536)), "1.5 KiB");
        assert_eq!(format_duration(500), "500ms");
        assert_eq!(format_duration(1250), "1.2s");
        assert_eq!(format_duration(65_000), "1m05s");
        assert_eq!(clip("abcdefgh", 6), "abc...");
        assert_eq!(clip("abc", 10), "abc");
    }

    #[test]
    fn render_handles_empty_narrow_and_confirmation_without_color() {
        let data = Data {
            sessions: vec![],
            derived: HashMap::new(),
            governor: json!({"pressure":"normal"}),
            telemetry: json!({"cpu":{"load_average_1m": null}}),
            policy: json!({"engine":"rust-fallback","healthy":true}),
            updated_at_ms: now_ms(),
        };
        let lines = render_plain(&data, 0, 120);
        let text = lines.join("\n");
        assert!(text.contains("Hope top"));
        assert!(text.contains("pressure normal"));
        assert!(text.contains("No sessions."));
        assert!(text.contains("cpu load N/A"));
        assert!(!text.contains("\x1b["));
        let narrow = render_plain(&data, 0, 30).join("\n");
        assert!(narrow.lines().all(|l| l.chars().count() <= 30));
        assert!(narrow.contains("No sessions"));
        let screen = render_screen(&data, 0, 30, 10, false, Some("s-123"));
        assert!(screen.iter().any(|l| l.contains("No sessions")));
    }

    #[test]
    fn queue_reason_maps_pressure_policy_and_pause() {
        let mut data = Data {
            sessions: vec![],
            derived: HashMap::new(),
            governor: json!({"pressure":"high","admission":{"light":"allowed","heavy":"closed"}}),
            telemetry: Value::Null,
            policy: json!({"healthy":true}),
            updated_at_ms: 0,
        };
        assert_eq!(queue_reason("QUEUED", &data).as_deref(), Some("pressure high"));
        data.policy = json!({"healthy":false});
        assert_eq!(queue_reason("QUEUED", &data).as_deref(), Some("policy unavailable"));
        data.policy = json!({"healthy":true});
        data.governor = json!({"pressure":"normal","admission":{"light":"allowed","heavy":"allowed"}});
        assert_eq!(queue_reason("QUEUED", &data).as_deref(), Some("waiting for budget/queue"));
        assert_eq!(queue_reason("PAUSED", &data).as_deref(), Some("paused by user (no new admission)"));
    }

    #[test]
    fn render_shows_running_and_queued_with_observed_memory_na() {
        let now = now_ms();
        let rows = vec![
            SessionRow { id: "s-run".into(), workspace: "/tmp/proj-run".into(), state: "RUNNING".into(), priority: "normal".into(), mode: "balanced".into(), artifact: "apk".into(), created_at: now.saturating_sub(2000), updated_at: now },
            SessionRow { id: "s-queue".into(), workspace: "/tmp/proj-queue".into(), state: "QUEUED".into(), priority: "high".into(), mode: "eco".into(), artifact: "apk".into(), created_at: now, updated_at: now },
        ];
        let mut derived = HashMap::new();
        derived.insert("s-run".into(), Derived { reserved_bytes: Some(16 * 1024 * 1024), ..Default::default() });
        let data = Data {
            sessions: rows,
            derived,
            governor: json!({"pressure":"normal","admission":{"light":"allowed","heavy":"allowed"},"reserved_memory_bytes": 16*1024*1024,"capacity":{"memory_bytes": 2u64*1024*1024*1024}}),
            telemetry: json!({"cpu":{"load_average_1m": 1.25,"logical_cores": 8}}),
            policy: json!({"engine":"blood-policy","healthy":true}),
            updated_at_ms: now,
        };
        let text = render_plain(&data, 0, 120).join("\n");
        assert!(text.contains("RUNNING"));
        assert!(text.contains("QUEUED"));
        assert!(text.contains("N/A"));
        let queued_text = render_plain(&data, 1, 120).join("\n");
        assert!(queued_text.contains("queue reason: waiting for budget/queue"));
        let colored = render_screen(&data, 0, 90, 20, true, None);
        assert!(colored.iter().any(|l| l.contains("\x1b[")));
        let mono = render_screen(&data, 0, 90, 20, false, Some("s-run"));
        assert!(mono.iter().any(|l| l.contains("Cancel session s-run? [y/N]")));
        assert!(!mono.iter().any(|l| l.contains("\x1b[")));
    }
}
