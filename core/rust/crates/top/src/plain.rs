//! Headless `--once` / non-TTY snapshot output. No ANSI or terminal control codes.

use std::io::{self, Write};

use crate::data::{
    clip, derive_status, format_bytes, format_duration, jstr, now_ms, pad, pointer_f64,
    pointer_u64, queue_reason, AppData, SessionRow,
};

fn header_lines(data: &AppData, width: usize) -> Vec<String> {
    let pressure = jstr(data.governor(), "pressure").unwrap_or("N/A");
    let cap = pointer_u64(data.governor(), "/capacity/memory_bytes");
    let reserved = pointer_u64(data.governor(), "reserved_memory_bytes");
    let active = data.sessions.iter().filter(|s| !s.is_terminal()).count();
    let engine = jstr(data.policy(), "engine").unwrap_or("N/A");
    let healthy = data.policy().get("healthy").and_then(|v| v.as_bool());
    let healthy_txt = match healthy {
        Some(true) => "healthy",
        Some(false) => "unhealthy",
        None => "N/A",
    };
    let load = pointer_f64(data.telemetry(), "/cpu/load_average_1m");
    let cores = pointer_u64(data.telemetry(), "/cpu/logical_cores");
    let load_txt = match (load, cores) {
        (Some(l), Some(c)) => format!("{l:.2}/{c}"),
        (Some(l), None) => format!("{l:.2}"),
        _ => "N/A".into(),
    };
    vec![
        clip(
            &format!(
                "Hope top | pressure {} | sessions {}/{} | policy {} {} | cpu load {}",
                pressure, active, data.sessions.len(), engine, healthy_txt, load_txt
            ),
            width,
        ),
        clip(
            &format!(
                "resources reserved {} / capacity {} | refresh keys: q quit, c cancel, r refresh | {}",
                format_bytes(reserved),
                format_bytes(cap),
                format_duration(now_ms().saturating_sub(data.fetched_at_ms))
            ),
            width,
        ),
    ]
}

fn row_line(row: &SessionRow, data: &AppData, now: u64, selected: bool, width: usize) -> String {
    let marker = if selected { ">" } else { " " };
    let status = data.status(&row.id);
    let derived = derive_status(status);
    let reserved = derived.reserved_bytes;
    let observed = derived.observed_bytes;
    let art = derived.artifact_result.as_deref().unwrap_or("N/A");
    let id = clip(&row.id, 14);
    let line = if width >= 82 {
        format!(
            "{} {} {} {} {} {} {} {} {} {}",
            marker,
            pad(&id, 14),
            pad(&row.state, 10),
            pad(&format!("{}/{}", row.priority(), row.mode()), 14),
            pad(&format_bytes(reserved), 10),
            pad(&format_bytes(observed), 10),
            pad(&format_duration(row.elapsed_ms(now)), 8),
            pad(art, 8),
            row.artifact(),
            clip(&row.project_label(), width.saturating_sub(90)),
        )
    } else if width >= 48 {
        format!(
            "{} {} {} {} {} {} {} {} {}",
            marker,
            pad(&id, 12),
            pad(&row.state, 10),
            row.priority(),
            format_bytes(reserved),
            format_bytes(observed),
            format_duration(row.elapsed_ms(now)),
            art,
            row.project_label(),
        )
    } else {
        format!(
            "{} {} {} {}",
            marker,
            clip(&row.id, 10),
            row.state,
            format_duration(row.elapsed_ms(now))
        )
    };
    clip(&line, width)
}

fn detail_lines(data: &AppData, selected: usize, width: usize) -> Vec<String> {
    let Some(row) = data.sessions.get(selected) else { return vec![] };
    let derived = derive_status(data.status(&row.id));
    let reserved = derived.reserved_bytes;
    let observed = derived.observed_bytes;
    let art = derived.artifact_result.as_deref().unwrap_or("N/A");
    let art_path = derived.artifact_path.as_deref().unwrap_or("N/A");
    let err = derived.error.as_deref().unwrap_or("N/A");
    let reason = queue_reason(data, row).unwrap_or_else(|| "-".into());
    vec![
        clip(
            &format!("selected: {} ({}) workspace {}", row.id, row.state, row.workspace_id),
            width,
        ),
        clip(
            &format!(
                "queue reason: {} | est/reserved mem {} | observed peak mem {}",
                reason,
                format_bytes(reserved),
                format_bytes(observed)
            ),
            width,
        ),
        clip(
            &format!("artifact: {} path {} | error {}", art, art_path, err),
            width,
        ),
    ]
}

pub fn render_plain(data: &AppData, selected: usize, width: usize) -> Vec<String> {
    let now = now_ms();
    let mut lines = header_lines(data, width);
    lines.push(clip(
        "  ID             STATE      PRI/MODE       EST/RES   OBS       ELAPSED  ART      WORKSPACE",
        width,
    ));
    if data.sessions.is_empty() {
        lines.push("No sessions.".into());
    } else {
        for (idx, row) in data.sessions.iter().enumerate() {
            lines.push(row_line(row, data, now, idx == selected, width));
        }
        lines.extend(detail_lines(data, selected, width));
    }
    lines
}

pub fn print_once(data: &AppData) -> io::Result<()> {
    let mut lines = render_plain(data, 0, 120);
    lines.push("keys (interactive TTY): q quit | 1-8 tabs | up/down select | c cancel (y/n) | p pause | s resume | r refresh".into());
    let mut stdout = io::stdout();
    for line in lines {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::SessionRow;
    use serde_json::json;

    fn sample_data() -> AppData {
        let now = now_ms();
        AppData {
            sessions: vec![
                SessionRow {
                    id: "s-run".into(),
                    workspace_id: "/tmp/proj-run".into(),
                    state: "RUNNING".into(),
                    created_at: now.saturating_sub(2000),
                    updated_at: now,
                    spec: json!({"priority":"normal","mode":"balanced","artifact":"apk","framework":"expo"}),
                },
                SessionRow {
                    id: "s-queue".into(),
                    workspace_id: "/tmp/proj-queue".into(),
                    state: "QUEUED".into(),
                    created_at: now,
                    updated_at: now,
                    spec: json!({"priority":"high","mode":"eco","artifact":"apk","framework":"expo"}),
                },
            ],
            statuses: Default::default(),
            summary: json!({
                "governor":{"pressure":"normal","admission":{"light":"allowed","heavy":"allowed"},"reserved_memory_bytes":16777216,"capacity":{"memory_bytes":2147483648u64}},
                "telemetry":{"cpu":{"load_average_1m":1.25,"logical_cores":8}},
                "policy":{"engine":"blood-policy","healthy":true},
                "cache":{"enabled":false,"entries":0,"total_bytes":0,"max_bytes":0}
            }),
            hello: json!({"version":"0.1.0"}),
            fetched_at_ms: now,
        }
    }

    #[test]
    fn plain_snapshot_contains_required_contract_without_ansi() {
        let data = sample_data();
        let text = render_plain(&data, 0, 120).join("\n");
        assert!(text.contains("Hope top"));
        assert!(text.contains("pressure normal"));
        assert!(text.contains("RUNNING"));
        assert!(text.contains("QUEUED"));
        assert!(text.contains("N/A"));
        assert!(!text.contains("\x1b["));
        let queued = render_plain(&data, 1, 120).join("\n");
        assert!(queued.contains("queue reason: waiting for budget/queue"));
    }

    #[test]
    fn empty_and_narrow_snapshots_do_not_fabricate_metrics() {
        let data = AppData::default();
        let text = render_plain(&data, 0, 120).join("\n");
        assert!(text.contains("No sessions."));
        assert!(text.contains("pressure N/A"));
        assert!(text.contains("cpu load N/A"));
        let narrow = render_plain(&data, 0, 30).join("\n");
        assert!(narrow.contains("No sessions."));
        assert!(narrow.lines().all(|l| l.chars().count() <= 30));
        assert_eq!(format_bytes(None), "N/A");
        assert_eq!(format_duration(500), "500ms");
        assert_eq!(format_duration(65_000), "1m05s");
        assert_eq!(clip("abcdefgh", 6), "abc...");
    }
}
