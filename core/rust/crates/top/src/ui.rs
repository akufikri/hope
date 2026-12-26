//! OpenTUI terminal dashboard for `hope top`.
//!
//! The visual language follows the supplied Hope TUI design tokens (dark and
//! light themes, square 1-cell panels, mint accent, quiet secondary text),
//! implemented with real coordinator IPC data only. No simulation state is
//! invented: unknown values print N/A and the Benchmark tab states that no
//! live benchmark API is exposed.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use hope_ipc::Client;
use opentui::prelude::*;
use serde_json::Value;

use crate::data::{
    collect_logs, derive_status, format_bytes, format_clock_ms, format_duration, jbool, jf64,
    jstr, ju64, now_ms, pointer_bool, pointer_f64, pointer_str, pointer_u64, queue_reason,
    AppData, Derived, LogEntry, LogLevel, SessionRow,
};
use crate::worker::{self, WorkerCmd, WorkerMsg};

const TAB_COUNT: usize = 8;
const TAB_LABELS: [&str; TAB_COUNT] = [
    "Overview",
    "Sessions",
    "Scheduler",
    "Resources",
    "Cache",
    "Logs",
    "Benchmark",
    "Settings",
];
const COMPACT_WIDTH: u16 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview = 0,
    Sessions = 1,
    Scheduler = 2,
    Resources = 3,
    Cache = 4,
    Logs = 5,
    Benchmark = 6,
    Settings = 7,
}

impl Tab {
    fn from_index(index: usize) -> Self {
        match index {
            0 => Self::Overview,
            1 => Self::Sessions,
            2 => Self::Scheduler,
            3 => Self::Resources,
            4 => Self::Cache,
            5 => Self::Logs,
            6 => Self::Benchmark,
            _ => Self::Settings,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone)]
enum Confirm {
    Cancel(String),
    CacheClear,
}

#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    panel: Color,
    up: Color,
    line: Color,
    active: Color,
    fg: Color,
    sub: Color,
    dim: Color,
    a: Color,
    ok: Color,
    warn: Color,
    err: Color,
    blue: Color,
    violet: Color,
    sel_fg: Color,
    sel_bg: Color,
    mono: bool,
}

fn palette(light: bool, mono: bool) -> Palette {
    if mono {
        return Palette {
            bg: Color::DEFAULT_BACKGROUND,
            panel: Color::DEFAULT_BACKGROUND,
            up: Color::DEFAULT_BACKGROUND,
            line: Color::DEFAULT_FOREGROUND,
            active: Color::DEFAULT_FOREGROUND,
            fg: Color::DEFAULT_FOREGROUND,
            sub: Color::DEFAULT_FOREGROUND,
            dim: Color::DEFAULT_FOREGROUND,
            a: Color::DEFAULT_FOREGROUND,
            ok: Color::DEFAULT_FOREGROUND,
            warn: Color::DEFAULT_FOREGROUND,
            err: Color::DEFAULT_FOREGROUND,
            blue: Color::DEFAULT_FOREGROUND,
            violet: Color::DEFAULT_FOREGROUND,
            sel_fg: Color::DEFAULT_BACKGROUND,
            sel_bg: Color::DEFAULT_FOREGROUND,
            mono: true,
        };
    }
    if light {
        Palette {
            bg: Color::hex(0xf4f5f7),
            panel: Color::hex(0xffffff),
            up: Color::hex(0xe9edf1),
            line: Color::hex(0xd3d9df),
            active: Color::hex(0x8995a3),
            fg: Color::hex(0x18212b),
            sub: Color::hex(0x52606d),
            dim: Color::hex(0x788592),
            a: Color::hex(0x047857),
            ok: Color::hex(0x15803d),
            warn: Color::hex(0xa16207),
            err: Color::hex(0xb91c1c),
            blue: Color::hex(0x1d4ed8),
            violet: Color::hex(0x7c3aed),
            sel_fg: Color::hex(0x18212b),
            sel_bg: Color::hex(0xdcefe6),
            mono: false,
        }
    } else {
        Palette {
            bg: Color::hex(0x0c0e10),
            panel: Color::hex(0x111418),
            up: Color::hex(0x171b20),
            line: Color::hex(0x292f36),
            active: Color::hex(0x52606d),
            fg: Color::hex(0xe6edf3),
            sub: Color::hex(0x9ba7b4),
            dim: Color::hex(0x687582),
            a: Color::hex(0x34d399),
            ok: Color::hex(0x22c55e),
            warn: Color::hex(0xeab308),
            err: Color::hex(0xef4444),
            blue: Color::hex(0x60a5fa),
            violet: Color::hex(0xa78bfa),
            sel_fg: Color::hex(0xe6edf3),
            sel_bg: Color::hex(0x1c2d27),
            mono: false,
        }
    }
}

fn app_theme(p: &Palette) -> Theme {
    let mut theme = Theme::dark();
    theme.background = p.bg;
    theme.surface = p.panel;
    theme.foreground = p.fg;
    theme.muted = p.sub;
    theme.accent = p.a;
    theme.border = p.line;
    theme.focus = p.a;
    theme.selection_bg = p.sel_bg;
    theme.selection_fg = p.sel_fg;
    theme.highlight_bg = p.a;
    theme.highlight_fg = p.bg;
    theme.input_bg = p.up;
    theme.input_focused_bg = p.panel;
    theme.cursor = p.a;
    theme.track = p.line;
    theme.thumb = p.active;
    theme.success = p.ok;
    theme.warning = p.warn;
    theme.error = p.err;
    theme
}

struct UiState {
    data: AppData,
    selected_id: Option<String>,
    tab: Tab,
    confirm: Option<Confirm>,
    notice: Option<String>,
    width: u16,
    height: u16,
    light: bool,
    mono: bool,
    cmd_tx: Sender<WorkerCmd>,
    msg_rx: Receiver<WorkerMsg>,
    widgets: Option<Widgets>,
}

struct OverviewWidgets {
    compact: bool,
    summary: Option<Text>,
    cpu: Option<Text>,
    mem: Option<Text>,
    disk: Option<Text>,
    table: Table,
    inspector: Text,
    logs: Option<Text>,
}

struct SessionsWidgets {
    compact: bool,
    table: Table,
    inspector: Text,
}

struct SchedulerWidgets {
    compact: bool,
    summary: Text,
    table: Table,
}

struct Widgets {
    compact: bool,
    header_left: Text,
    header_right: Text,
    tab_bar: Text,
    pages: Vec<View>,
    overview: OverviewWidgets,
    sessions: SessionsWidgets,
    scheduler: SchedulerWidgets,
    resources_scroll: ScrollBox,
    resources: Text,
    cache_scroll: ScrollBox,
    cache: Text,
    cache_clear: Text,
    logs_scroll: ScrollBox,
    logs: Text,
    benchmark_scroll: ScrollBox,
    benchmark: Text,
    settings_scroll: ScrollBox,
    settings: Text,
    footer_hint: Text,
    footer_status: Text,
}

fn panel(app: &App, p: &Palette, title: &str) -> View {
    View::new(app)
        .border(BorderStyle::Single)
        .border_color(p.line)
        .title(title)
        .title_color(if p.mono { p.fg } else { p.a })
        .bg(p.panel)
        .padding_x(1)
        .column()
}

fn text_widget(app: &App, p: &Palette) -> Text {
    Text::new(app, "")
        .fg(p.fg)
        .bg(p.panel)
        .wrap(WrapMode::None)
        .truncate(true)
        .selectable(false)
}

fn join_lines(lines: Vec<Vec<Span<'static>>>) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (index, line) in lines.into_iter().enumerate() {
        if index > 0 {
            out.push(Span::raw("\n"));
        }
        out.extend(line);
    }
    out
}

fn kv(label: &str, value: impl Into<String>, p: &Palette) -> Vec<Span<'static>> {
    vec![
        format!("{label}: ").fg(p.sub),
        value.into().fg(p.fg),
    ]
}

fn state_color(state: &str, p: &Palette) -> Color {
    match state {
        "RUNNING" | "VERIFYING" | "RESERVED" => p.warn,
        "SUCCEEDED" => p.ok,
        "FAILED" | "CANCELLING" => p.err,
        "CANCELLED" | "PAUSED" => p.violet,
        "QUEUED" | "SUBMITTED" | "VALIDATING" => p.blue,
        _ => p.dim,
    }
}

fn pressure_color(pressure: &str, p: &Palette) -> Color {
    match pressure {
        "normal" => p.a,
        "elevated" => p.warn,
        "high" | "critical" => p.err,
        _ => p.dim,
    }
}

fn priority_label(priority: &str) -> String {
    let mut chars = priority.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Normal".to_string(),
    }
}

fn h(name: &str) -> String {
    match name {
        "expo" | "rn-expo" => "Expo".into(),
        "react-native" => "React Native".into(),
        "flutter" => "Flutter".into(),
        "kotlin" | "kotlin-android" => "Kotlin".into(),
        other => other.to_string(),
    }
}

fn compact_widgets(width: u16) -> bool {
    width < COMPACT_WIDTH
}

fn build_session_table(
    app: &App,
    p: &Palette,
    compact: bool,
    detailed: bool,
    state_rc: &Rc<RefCell<UiState>>,
) -> Table {
    let table = Table::new(app)
        .grow(1.0)
        .show_header(true)
        .striped(false)
        .fg(p.fg)
        .header_colors(p.sub, p.up)
        .selected_colors(p.sel_fg, p.sel_bg);
    let columns: Vec<Column> = if detailed {
        if compact {
            vec![
                Column::new("ID").width(ColumnWidth::Cells(10)),
                Column::new("PROJECT"),
                Column::new("STATE").width(ColumnWidth::Cells(10)),
                Column::new("RESERVED").width(ColumnWidth::Cells(9)),
                Column::new("ELAPSED").width(ColumnWidth::Cells(8)).align(Alignment::Right),
            ]
        } else {
            vec![
                Column::new("ID").width(ColumnWidth::Cells(12)),
                Column::new("PROJECT"),
                Column::new("FRAMEWORK").width(ColumnWidth::Cells(11)),
                Column::new("TARGET").width(ColumnWidth::Cells(7)),
                Column::new("STATE").width(ColumnWidth::Cells(10)),
                Column::new("PRIORITY").width(ColumnWidth::Cells(8)),
                Column::new("RESERVED").width(ColumnWidth::Cells(9)),
                Column::new("OBSERVED").width(ColumnWidth::Cells(9)),
                Column::new("ELAPSED").width(ColumnWidth::Cells(8)).align(Alignment::Right),
            ]
        }
    } else if compact {
        vec![
            Column::new("ID").width(ColumnWidth::Cells(10)),
            Column::new("PROJECT"),
            Column::new("STATE").width(ColumnWidth::Cells(10)),
            Column::new("MEM").width(ColumnWidth::Cells(8)),
        ]
    } else {
        vec![
            Column::new("ID").width(ColumnWidth::Cells(12)),
            Column::new("PROJECT"),
            Column::new("STATE").width(ColumnWidth::Cells(10)),
            Column::new("MEM").width(ColumnWidth::Cells(8)),
            Column::new("ELAPSED").width(ColumnWidth::Cells(8)).align(Alignment::Right),
        ]
    };
    table.set_columns(columns);
    let rc_change = Rc::clone(state_rc);
    table.on_change(move |cx, index| {
        select_index(cx, &rc_change, index);
    });
    let rc_select = Rc::clone(state_rc);
    table.on_select(move |cx, _index| {
        let app: &App = &**cx;
        set_tab(app, &rc_select, Tab::Sessions.index());
    });
    table
}

fn build_ui(app: &App, state_rc: &Rc<RefCell<UiState>>) -> Widgets {
    let (p, compact, data) = {
        let st = state_rc.borrow();
        let p = palette(st.light, st.mono);
        (p, compact_widgets(st.width), st.data.clone())
    };
    app.set_theme(app_theme(&p));
    let root = app.root();
    root.clear();
    root.bg(p.bg).column().gap(0).padding(0);

    let header_left = Text::new(app, header_left_content(&data, &p, compact))
        .fg(p.fg)
        .bg(p.panel)
        .truncate(true)
        .selectable(false);
    let header_right = Text::new(app, header_right_content(&data, &p, compact))
        .fg(p.sub)
        .bg(p.panel)
        .truncate(true)
        .selectable(false);
    let header = View::new(app)
        .row()
        .height(1)
        .padding_x(1)
        .gap(1)
        .bg(p.panel)
        .justify(Justify::SpaceBetween)
        .align_items(Align::Center)
        .child(&header_left)
        .child(&header_right);
    root.add(&header);

    let tab_row = View::new(app)
        .row()
        .height(1)
        .padding_x(1)
        .bg(p.up)
        .align_items(Align::Center);
    let tab_bar = Text::new(app, tab_bar_content(Tab::Overview, &p, compact))
        .fg(p.sub)
        .bg(p.up)
        .wrap(WrapMode::None)
        .truncate(true)
        .selectable(false);
    tab_row.add(&tab_bar);
    root.add(&tab_row);

    let main = View::new(app).column().grow(1.0).gap(1).padding_x(1);
    root.add(&main);
    let mut pages = Vec::new();

    // Overview
    let overview_page = View::new(app).column().grow(1.0).gap(1).visible(false);
    let overview = if compact {
        let summary_panel = panel(app, &p, "Summary").height(6);
        let summary = text_widget(app, &p);
        summary_panel.add(&summary);
        overview_page.add(&summary_panel);

        let table_panel = panel(app, &p, "Build sessions").grow(1.0);
        let table = build_session_table(app, &p, true, false, state_rc);
        table_panel.add(&table);
        overview_page.add(&table_panel);

        let inspector_panel = panel(app, &p, "Inspector").height(6);
        let inspector = text_widget(app, &p);
        inspector_panel.add(&inspector);
        overview_page.add(&inspector_panel);
        OverviewWidgets {
            compact: true,
            summary: Some(summary),
            cpu: None,
            mem: None,
            disk: None,
            table,
            inspector,
            logs: None,
        }
    } else {
        let top = View::new(app).row().gap(1).height(7);
        let cpu_panel = panel(app, &p, "CPU").grow(1.0);
        let cpu = text_widget(app, &p);
        cpu_panel.add(&cpu);
        let mem_panel = panel(app, &p, "Memory").grow(1.25);
        let mem = text_widget(app, &p);
        mem_panel.add(&mem);
        let disk_panel = panel(app, &p, "Disk / cache").grow(1.0);
        let disk = text_widget(app, &p);
        disk_panel.add(&disk);
        top.add(&cpu_panel).add(&mem_panel).add(&disk_panel);
        overview_page.add(&top);

        let mid = View::new(app).row().gap(1).grow(1.0);
        let table_panel = panel(app, &p, "Build sessions").grow(2.0);
        let table = build_session_table(app, &p, false, false, state_rc);
        table_panel.add(&table);
        let inspector_panel = panel(app, &p, "Inspector").width(Length::percent(36.0));
        let inspector = text_widget(app, &p);
        inspector_panel.add(&inspector);
        mid.add(&table_panel).add(&inspector_panel);
        overview_page.add(&mid);

        let logs_panel = panel(app, &p, "Live build logs").height(7);
        let logs = text_widget(app, &p);
        logs_panel.add(&logs);
        overview_page.add(&logs_panel);
        OverviewWidgets {
            compact: false,
            summary: None,
            cpu: Some(cpu),
            mem: Some(mem),
            disk: Some(disk),
            table,
            inspector,
            logs: Some(logs),
        }
    };
    main.add(&overview_page);
    pages.push(overview_page);

    // Sessions
    let sessions_page = View::new(app).column().grow(1.0).gap(1).visible(false);
    let sessions_table_panel = panel(app, &p, "Sessions").grow(1.0);
    let sessions_table = build_session_table(app, &p, compact, true, state_rc);
    sessions_table_panel.add(&sessions_table);
    let sessions_inspector_panel = panel(app, &p, "Inspector").height(if compact { 6 } else { 9 });
    let sessions_inspector = text_widget(app, &p);
    sessions_inspector_panel.add(&sessions_inspector);
    sessions_page
        .add(&sessions_table_panel)
        .add(&sessions_inspector_panel);
    main.add(&sessions_page);
    pages.push(sessions_page);
    let sessions = SessionsWidgets {
        compact,
        table: sessions_table,
        inspector: sessions_inspector,
    };

    // Scheduler
    let scheduler_page = View::new(app).column().grow(1.0).gap(1).visible(false);
    let scheduler_summary_panel = panel(app, &p, "Admission & pressure").height(if compact { 7 } else { 6 });
    let scheduler_summary = text_widget(app, &p);
    scheduler_summary_panel.add(&scheduler_summary);
    let scheduler_table_panel = panel(app, &p, "Global scheduler").grow(1.0);
    let scheduler_table = Table::new(app)
        .grow(1.0)
        .show_header(true)
        .striped(false)
        .fg(p.fg)
        .header_colors(p.sub, p.up)
        .selected_colors(p.sel_fg, p.sel_bg);
    if compact {
        scheduler_table.set_columns(vec![
            Column::new("ID").width(ColumnWidth::Cells(10)),
            Column::new("STATE").width(ColumnWidth::Cells(10)),
            Column::new("REASON"),
            Column::new("ELAPSED").width(ColumnWidth::Cells(8)).align(Alignment::Right),
        ]);
    } else {
        scheduler_table.set_columns(vec![
            Column::new("ID").width(ColumnWidth::Cells(12)),
            Column::new("PROJECT"),
            Column::new("PRIORITY").width(ColumnWidth::Cells(9)),
            Column::new("STATE").width(ColumnWidth::Cells(10)),
            Column::new("REASON"),
            Column::new("ELAPSED").width(ColumnWidth::Cells(8)).align(Alignment::Right),
        ]);
    }
    let rc_change = Rc::clone(state_rc);
    scheduler_table.on_change(move |cx, index| {
        select_index(cx, &rc_change, index);
    });
    scheduler_table_panel.add(&scheduler_table);
    scheduler_page
        .add(&scheduler_summary_panel)
        .add(&scheduler_table_panel);
    main.add(&scheduler_page);
    pages.push(scheduler_page);
    let scheduler = SchedulerWidgets {
        compact,
        summary: scheduler_summary,
        table: scheduler_table,
    };

    // Resources
    let resources_page = View::new(app).column().grow(1.0).visible(false);
    let resources_panel = panel(app, &p, "Resources & telemetry").grow(1.0);
    let resources = Text::new(app, "")
        .fg(p.fg)
        .bg(p.panel)
        .wrap(WrapMode::Word)
        .selectable(true);
    let resources_scroll = ScrollBox::new(app)
        .grow(1.0)
        .scrollbars(true)
        .scrollbar_colors(p.active, p.line)
        .child(&resources);
    resources_panel.add(&resources_scroll);
    resources_page.add(&resources_panel);
    main.add(&resources_page);
    pages.push(resources_page);

    // Cache
    let cache_page = View::new(app).column().grow(1.0).gap(1).visible(false);
    let cache_panel = panel(app, &p, "Verified-artifact cache").grow(1.0);
    let cache = Text::new(app, "")
        .fg(p.fg)
        .bg(p.panel)
        .wrap(WrapMode::Word)
        .selectable(true);
    let cache_clear = Text::new(app, " [x] Clear unleased entries ")
        .fg(p.err)
        .bg(p.panel)
        .selectable(false);
    let rc_clear = Rc::clone(state_rc);
    cache_clear.on_click(move |cx, _event| {
        confirm_cache_clear(cx, &rc_clear);
    });
    let cache_scroll = ScrollBox::new(app)
        .grow(1.0)
        .scrollbars(true)
        .scrollbar_colors(p.active, p.line)
        .child(&cache);
    cache_panel.add(&cache_scroll).add(&cache_clear);
    cache_page.add(&cache_panel);
    main.add(&cache_page);
    pages.push(cache_page);

    // Logs
    let logs_page = View::new(app).column().grow(1.0).visible(false);
    let logs_panel = panel(app, &p, "Events & build logs").grow(1.0);
    let logs = Text::new(app, "")
        .fg(p.fg)
        .bg(p.panel)
        .wrap(WrapMode::None)
        .truncate(true)
        .selectable(true);
    let logs_scroll = ScrollBox::new(app)
        .grow(1.0)
        .scrollbars(true)
        .scrollbar_colors(p.active, p.line)
        .child(&logs);
    logs_panel.add(&logs_scroll);
    logs_page.add(&logs_panel);
    main.add(&logs_page);
    pages.push(logs_page);

    // Benchmark
    let benchmark_page = View::new(app).column().grow(1.0).visible(false);
    let benchmark_panel = panel(app, &p, "Benchmark protocol").grow(1.0);
    let benchmark = Text::new(app, "")
        .fg(p.fg)
        .bg(p.panel)
        .wrap(WrapMode::Word)
        .selectable(true);
    let benchmark_scroll = ScrollBox::new(app)
        .grow(1.0)
        .scrollbars(true)
        .scrollbar_colors(p.active, p.line)
        .child(&benchmark);
    benchmark_panel.add(&benchmark_scroll);
    benchmark_page.add(&benchmark_panel);
    main.add(&benchmark_page);
    pages.push(benchmark_page);

    // Settings
    let settings_page = View::new(app).column().grow(1.0).visible(false);
    let settings_panel = panel(app, &p, "Settings & coordinator").grow(1.0);
    let settings = Text::new(app, "")
        .fg(p.fg)
        .bg(p.panel)
        .wrap(WrapMode::Word)
        .selectable(true);
    let settings_scroll = ScrollBox::new(app)
        .grow(1.0)
        .scrollbars(true)
        .scrollbar_colors(p.active, p.line)
        .child(&settings);
    settings_panel.add(&settings_scroll);
    settings_page.add(&settings_panel);
    main.add(&settings_page);
    pages.push(settings_page);

    let footer = View::new(app).column().height(2).bg(p.panel).padding_x(1);
    let footer_hint = Text::new(app, footer_hint_text(compact))
        .fg(p.sub)
        .bg(p.panel)
        .truncate(true)
        .selectable(false);
    let footer_status = Text::new(app, "")
        .fg(p.ok)
        .bg(p.panel)
        .truncate(true)
        .selectable(false);
    footer.add(&footer_hint).add(&footer_status);
    root.add(&footer);

    Widgets {
        compact,
        header_left,
        header_right,
        tab_bar,
        pages,
        overview,
        sessions,
        scheduler,
        resources_scroll,
        resources,
        cache_scroll,
        cache,
        cache_clear,
        logs_scroll,
        logs,
        benchmark_scroll,
        benchmark,
        settings_scroll,
        settings,
        footer_hint,
        footer_status,
    }
}

fn tab_bar_content(tab: Tab, p: &Palette, compact: bool) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if compact {
        let active = tab.index();
        // Active tab first, then the next two; other panels remain reachable by 1-8/Tab.
        for offset in 0..3usize {
            let index = (active + offset) % TAB_COUNT;
            if offset > 0 {
                spans.push("  ".fg(p.dim));
            }
            let text = format!("{} {}", index + 1, TAB_LABELS[index]);
            if offset == 0 {
                spans.push(format!(" {text} ").bg(p.a).fg(p.bg).bold());
            } else {
                spans.push(text.fg(p.sub));
            }
        }
        let others = TAB_COUNT - 3;
        spans.push(format!("  +{others}").fg(p.dim));
        return spans;
    }
    for (index, label) in TAB_LABELS.iter().enumerate() {
        if index > 0 {
            spans.push("  ".fg(p.dim));
        }
        let text = format!("{} {}", index + 1, label);
        if index == tab.index() {
            spans.push(format!(" {text} ").bg(p.a).fg(p.bg).bold());
        } else {
            spans.push(text.fg(p.sub));
        }
    }
    spans
}

fn footer_hint_text(compact: bool) -> String {
    if compact {
        "↑↓ Select  1-8 Tabs  c Cancel  p Pause  s Resume  q Quit".into()
    } else {
        "↑↓ Select  Enter Open  1-8 Tab  c Cancel  p Pause  s Resume  x Clear  r Refresh  t Theme  q Quit".into()
    }
}

fn header_left_content(data: &AppData, p: &Palette, compact: bool) -> Vec<Span<'static>> {
    let version = jstr(&data.hello, "version").unwrap_or("?");
    let mut spans = vec!["▌".fg(p.a), " hope ".fg(p.fg).bold()];
    if !compact {
        spans.push(format!(" v{version}  ").fg(p.dim));
    } else {
        spans.push(" ".into());
    }
    spans.push("Hope top".fg(p.sub));
    spans
}

fn header_right_content(data: &AppData, p: &Palette, compact: bool) -> Vec<Span<'static>> {
    let pressure = jstr(data.governor(), "pressure").unwrap_or("N/A");
    let engine = jstr(data.policy(), "engine").unwrap_or("N/A");
    let healthy = jbool(data.policy(), "healthy");
    let active = data.sessions.iter().filter(|s| !s.is_terminal()).count();
    let platform = format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH);
    let mut spans = vec!["● ".fg(p.ok), "Connected".fg(p.ok)];
    let _ = (engine, healthy);
    if compact {
        spans.push(" · ".fg(p.dim));
        spans.push(format!("pressure {}", pressure).fg(pressure_color(pressure, p)));
    } else {
        spans.push(format!("  {}  ", platform).fg(p.dim));
        spans.push(format!("pressure {}", pressure).fg(pressure_color(pressure, p)));
        spans.push(format!("  {} active", active).fg(p.sub));
    }
    spans
}

fn pressure_summary(data: &AppData, p: &Palette) -> Vec<Span<'static>> {
    let pressure = jstr(data.governor(), "pressure").unwrap_or("N/A");
    let active = data.sessions.iter().filter(|s| !s.is_terminal()).count();
    let queued = data.sessions.iter().filter(|s| s.state == "QUEUED" || s.state == "PAUSED").count();
    vec![
        "pressure ".fg(p.sub),
        pressure.to_string().fg(pressure_color(pressure, p)).bold(),
        format!(" · {} active · {} waiting", active, queued).fg(p.sub),
    ]
}

fn cpu_summary_lines(data: &AppData, p: &Palette) -> Vec<Vec<Span<'static>>> {
    let t = data.telemetry();
    let load1 = pointer_f64(t, "/cpu/load_average_1m");
    let load5 = pointer_f64(t, "/cpu/load_average_5m");
    let load15 = pointer_f64(t, "/cpu/load_average_15m");
    let cores = pointer_u64(t, "/cpu/logical_cores");
    let load_text = match (load1, cores) {
        (Some(l), Some(c)) if c > 0 => format!("{l:.2}/{c} ({:.0}%)", (l / c as f64 * 100.0).min(100.0)),
        (Some(l), _) => format!("{l:.2}"),
        _ => "N/A".into(),
    };
    let load5_text = load5.map(|v| format!("{v:.2}")).unwrap_or_else(|| "N/A".into());
    let load15_text = load15.map(|v| format!("{v:.2}")).unwrap_or_else(|| "N/A".into());
    let pressure = jstr(data.governor(), "pressure").unwrap_or("N/A");
    let active = data.sessions.iter().filter(|s| !s.is_terminal()).count();
    let waiting = data.sessions.iter().filter(|s| s.state == "QUEUED" || s.state == "PAUSED").count();
    vec![
        vec!["load 1m  ".fg(p.sub), load_text.fg(p.fg)],
        vec!["5m ".fg(p.sub), load5_text.fg(p.fg), "  15m ".fg(p.sub), load15_text.fg(p.fg)],
        vec!["pressure ".fg(p.sub), pressure.to_string().fg(pressure_color(pressure, p)).bold()],
        vec![format!("{active} active · {waiting} waiting").fg(p.sub)],
    ]
}

fn memory_summary_lines(data: &AppData, p: &Palette) -> Vec<Vec<Span<'static>>> {
    let t = data.telemetry();
    let total = pointer_u64(t, "/memory/total_bytes");
    let avail = pointer_u64(t, "/memory/available_bytes");
    let used = match (total, avail) {
        (Some(t), Some(a)) => Some(t.saturating_sub(a)),
        _ => None,
    };
    let g = data.governor();
    let budget = pointer_u64(g, "/capacity/memory_bytes");
    let reserved = pointer_u64(g, "reserved_memory_bytes");
    let free_budget = pointer_u64(g, "available_memory_bytes");
    let swap_used = pointer_u64(t, "/memory/swap_used_bytes");
    let swap_total = pointer_u64(t, "/memory/swap_total_bytes");
    vec![
        vec![
            "used ".fg(p.sub),
            format!("{} / {}", format_bytes(used), format_bytes(total)).fg(p.fg),
        ],
        vec![
            "avail ".fg(p.sub),
            format_bytes(avail).fg(p.fg),
            " · rsv ".fg(p.sub),
            format_bytes(pointer_u64(g, "/capacity/safety_reserve_bytes")).fg(p.fg),
        ],
        vec![
            "budget ".fg(p.sub),
            format_bytes(budget).fg(p.fg),
            " · free ".fg(p.sub),
            format_bytes(free_budget).fg(p.fg),
        ],
        vec![
            "res ".fg(p.sub),
            format_bytes(reserved).fg(p.fg),
            " · swap ".fg(p.sub),
            if swap_total.is_some() || swap_used.is_some() {
                format!("{} / {}", format_bytes(swap_used), format_bytes(swap_total)).fg(p.fg)
            } else {
                "N/A".fg(p.dim)
            },
        ],
    ]
}

fn format_gib_pair(used: Option<u64>, total: Option<u64>) -> String {
    match (used, total) {
        (Some(u), Some(t)) if t >= 1024 * 1024 * 1024 => format!(
            "{:.2} / {:.2} GiB",
            u as f64 / (1024.0 * 1024.0 * 1024.0),
            t as f64 / (1024.0 * 1024.0 * 1024.0)
        ),
        _ => format!("{} / {}", format_bytes(used), format_bytes(total)),
    }
}

fn disk_summary_lines(data: &AppData, p: &Palette) -> Vec<Vec<Span<'static>>> {
    let t = data.telemetry();
    let total = pointer_u64(t, "/disk/total_bytes");
    let avail = pointer_u64(t, "/disk/available_bytes");
    let used = match (total, avail) {
        (Some(t), Some(a)) => Some(t.saturating_sub(a)),
        _ => None,
    };
    let fs = pointer_str(t, "/disk/filesystem").unwrap_or("N/A");
    let cache = data.cache();
    let enabled = jbool(cache, "enabled");
    let entries = ju64(cache, "entries");
    let engine = jstr(data.policy(), "engine").unwrap_or("N/A");
    let healthy = jbool(data.policy(), "healthy");
    vec![
        vec![
            "disk free ".fg(p.sub),
            format_bytes(avail).fg(p.fg),
            format!(" {fs}").fg(p.dim),
        ],
        vec![
            "used ".fg(p.sub),
            format_gib_pair(used, total).fg(p.fg),
        ],
        vec![
            "cache ".fg(p.sub),
            match enabled {
                Some(true) => format!(
                    "{} entries",
                    entries.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())
                ).fg(p.fg),
                Some(false) => "disabled".fg(p.dim),
                None => "N/A".fg(p.dim),
            },
        ],
        vec![
            "policy ".fg(p.sub),
            engine.to_string().fg(if healthy == Some(false) { p.err } else { p.fg }),
        ],
        vec![
            "healthy ".fg(p.sub),
            match healthy {
                Some(true) => "true".fg(p.ok),
                Some(false) => "false".fg(p.err),
                None => "N/A".fg(p.dim),
            },
        ],
    ]
}

fn compact_summary_lines(data: &AppData, p: &Palette) -> Vec<Vec<Span<'static>>> {
    let t = data.telemetry();
    let total = pointer_u64(t, "/memory/total_bytes");
    let avail = pointer_u64(t, "/memory/available_bytes");
    let used = match (total, avail) {
        (Some(t), Some(a)) => Some(t.saturating_sub(a)),
        _ => None,
    };
    let load1 = pointer_f64(t, "/cpu/load_average_1m");
    let cores = pointer_u64(t, "/cpu/logical_cores");
    let load_text = match (load1, cores) {
        (Some(l), Some(c)) if c > 0 => format!("{l:.2}/{c} cores"),
        (Some(l), _) => format!("{l:.2}"),
        _ => "N/A".into(),
    };
    let disk = pointer_u64(t, "/disk/available_bytes");
    let cache = data.cache();
    vec![
        pressure_summary(data, p),
        vec![
            "cpu ".fg(p.sub),
            load_text.fg(p.fg),
            "  mem ".fg(p.sub),
            format!("{} / {}", format_bytes(used), format_bytes(total)).fg(p.fg),
        ],
        vec![
            "budget ".fg(p.sub),
            format!(
                "reserved {} / {}",
                format_bytes(pointer_u64(data.governor(), "reserved_memory_bytes")),
                format_bytes(pointer_u64(data.governor(), "/capacity/memory_bytes"))
            ).fg(p.fg),
        ],
        vec![
            "disk free ".fg(p.sub),
            format_bytes(disk).fg(p.fg),
            "  cache ".fg(p.sub),
            match jbool(cache, "enabled") {
                Some(true) => format!("{} entries", ju64(cache, "entries").unwrap_or(0)).fg(p.fg),
                Some(false) => "disabled".fg(p.dim),
                None => "N/A".fg(p.dim),
            },
        ],
    ]
}

fn session_state_span(row: &SessionRow, p: &Palette) -> Span<'static> {
    format!("● {} ", row.state).fg(state_color(&row.state, p))
}

fn inspector_content(
    data: &AppData,
    selected_id: Option<&str>,
    p: &Palette,
    compact: bool,
) -> Vec<Span<'static>> {
    let Some(row) = selected_id.and_then(|id| data.session(id)) else {
        return vec!["No session selected.".fg(p.sub)];
    };
    let d: Derived = derive_status(data.status(&row.id));
    let reason = queue_reason(data, row).unwrap_or_else(|| "-".into());
    let art = d.artifact_result.clone().unwrap_or_else(|| "N/A".into());
    let art_path = d.artifact_path.clone().unwrap_or_else(|| "N/A".into());
    let err = d.error.clone().unwrap_or_else(|| "N/A".into());
    if compact {
        join_lines(vec![
            vec![
                "session ".fg(p.sub),
                row.short_id().fg(p.fg).bold(),
                " · ".fg(p.dim),
                session_state_span(row, p),
            ],
            vec![
                "queue reason: ".fg(p.sub),
                reason.fg(if row.state == "QUEUED" { p.warn } else { p.fg }),
            ],
            vec![
                "reserved ".fg(p.sub),
                format_bytes(d.reserved_bytes).fg(p.fg),
                " · observed ".fg(p.sub),
                format_bytes(d.observed_bytes).fg(p.fg),
            ],
            {
                let mut line = vec![
                    "artifact ".fg(p.sub),
                    art.clone().fg(if art == "failed" { p.err } else if art == "verified" { p.ok } else { p.dim }),
                ];
                if d.artifact_path.is_some() {
                    line.push(" · ".fg(p.dim));
                    line.push(clip_path(&art_path, 14).fg(p.dim));
                }
                if d.error.is_some() {
                    line.push(" · error ".fg(p.sub));
                    line.push(clip_path(&err, 12).fg(p.err));
                }
                line
            },
        ])
    } else {
        let mut artifact_line = vec![
            "artifact ".fg(p.sub),
            art.clone().fg(if art == "failed" { p.err } else if art == "verified" { p.ok } else { p.dim }),
        ];
        if d.artifact_path.is_some() {
            artifact_line.push(" · path ".fg(p.dim));
            artifact_line.push(clip_path(&art_path, 34).fg(p.fg));
        }
        let mut memory_line = vec![
            "mem ".fg(p.sub),
            format_bytes(d.reserved_bytes).fg(p.fg),
            " · obs ".fg(p.sub),
            format_bytes(d.observed_bytes).fg(p.fg),
        ];
        if let Some(cpu) = d.reserved_cpu_units {
            memory_line.push(" · cpu ".fg(p.sub));
            memory_line.push(cpu.to_string().fg(p.fg));
        }
        join_lines(vec![
            vec![
                "session ".fg(p.sub),
                row.short_id().fg(p.fg).bold(),
                "  ".into(),
                session_state_span(row, p),
            ],
            kv("workspace", row.workspace_id.clone(), p),
            vec![
                h(&row.framework()).fg(p.fg),
                " · ".fg(p.dim),
                format!("{} {}", row.artifact().to_uppercase(), row.variant()).fg(p.fg),
                " · ".fg(p.dim),
                priority_label(&row.priority()).fg(p.fg),
            ],
            vec![
                "queue reason: ".fg(p.sub),
                reason.fg(if row.state == "QUEUED" { p.warn } else { p.fg }),
            ],
            memory_line,
            artifact_line,
            vec![
                "error ".fg(p.sub),
                err.clone().fg(if d.error.is_some() { p.err } else { p.dim }),
                " · cleanup ".fg(p.sub),
                match d.cleanup_confirmed {
                    Some(true) => "confirmed".fg(p.ok),
                    Some(false) => "unconfirmed".fg(p.err),
                    None => "N/A".fg(p.dim),
                },
            ],
        ])
    }
}

fn clip_path(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    if max <= 4 {
        return chars.into_iter().take(max).collect();
    }
    let tail: String = chars[chars.len() - (max - 3)..].iter().collect();
    format!("...{tail}")
}

fn logs_content(entries: &[LogEntry], p: &Palette, max_chars: usize) -> Vec<Span<'static>> {
    if entries.is_empty() {
        return vec!["No events or build logs yet.".fg(p.sub)];
    }
    let mut lines = Vec::new();
    for entry in entries {
        let time = entry
            .time_ms
            .map(format_clock_ms)
            .unwrap_or_else(|| "--:--:--".to_string());
        let (level, color) = match entry.level {
            LogLevel::Success => ("SUCCESS", p.ok),
            LogLevel::Info => ("INFO", p.blue),
            LogLevel::Warn => ("WARN", p.warn),
            LogLevel::Error => ("ERROR", p.err),
        };
        let src = entry
            .session_id
            .as_deref()
            .map(|id| id.chars().take(10).collect::<String>())
            .unwrap_or_else(|| entry.source.clone());
        let prefix_len = time.len() + 1 + level.len() + 1 + src.chars().count() + 1;
        let budget = max_chars.saturating_sub(prefix_len).max(12);
        let msg: String = entry.message.chars().take(budget).collect();
        lines.push(vec![
            time.fg(p.dim),
            " ".into(),
            level.fg(color).bold(),
            " ".into(),
            src.fg(p.sub),
            " ".into(),
            msg.fg(if entry.level == LogLevel::Error { p.err } else { p.fg }),
        ]);
    }
    join_lines(lines)
}

fn resources_content(data: &AppData, p: &Palette) -> Vec<Span<'static>> {
    let t = data.telemetry();
    let caps = t.get("capabilities").unwrap_or(&Value::Null);
    let m = |key: &str| format_bytes(pointer_u64(t, &format!("/memory/{key}")));
    let level = pointer_str(t, "/memory/pressure_level").unwrap_or("N/A").to_string();
    let raw = pointer_u64(t, "/memory/pressure_raw").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into());
    let cap_flag = |key: &str| match pointer_bool(t, &format!("/capabilities/{key}")) {
        Some(true) => "true",
        Some(false) => "false",
        None => "N/A",
    };
    let unknown = t
        .get("unknown_fields")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    let notes = caps
        .get("notes")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("; "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    let disk_path = pointer_str(t, "/disk/path").unwrap_or("N/A").to_string();
    let disk_fs = pointer_str(t, "/disk/filesystem").unwrap_or("N/A").to_string();
    let disk_total = pointer_u64(t, "/disk/total_bytes");
    let disk_avail = pointer_u64(t, "/disk/available_bytes");
    let disk_used = match (disk_total, disk_avail) {
        (Some(total), Some(avail)) => Some(total.saturating_sub(avail)),
        _ => None,
    };
    let lines = vec![
        vec!["MEMORY".fg(p.a).bold()],
        kv("  total", m("total_bytes"), p),
        kv("  available (reclaimable estimate)", m("available_bytes"), p),
        kv("  free", m("free_bytes"), p),
        kv("  inactive", m("inactive_bytes"), p),
        kv("  purgeable", m("purgeable_bytes"), p),
        kv("  wired", m("wired_bytes"), p),
        kv("  compressor", m("compressor_bytes"), p),
        kv("  swap used", m("swap_used_bytes"), p),
        kv("  swap total", m("swap_total_bytes"), p),
        vec![
            "  pressure: ".fg(p.sub),
            format!("{level} (raw {raw})").fg(p.fg),
        ],
        vec![Span::raw("")],
        vec!["CPU".fg(p.a).bold()],
        kv("  logical cores", pointer_u64(t, "/cpu/logical_cores").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()), p),
        kv("  load 1m", pointer_f64(t, "/cpu/load_average_1m").map(|v| format!("{v:.3}")).unwrap_or_else(|| "N/A".into()), p),
        kv("  load 5m", pointer_f64(t, "/cpu/load_average_5m").map(|v| format!("{v:.3}")).unwrap_or_else(|| "N/A".into()), p),
        kv("  load 15m", pointer_f64(t, "/cpu/load_average_15m").map(|v| format!("{v:.3}")).unwrap_or_else(|| "N/A".into()), p),
        vec![Span::raw("")],
        vec!["DISK".fg(p.a).bold()],
        kv("  path", disk_path, p),
        kv("  filesystem", disk_fs, p),
        kv("  total", format_bytes(disk_total), p),
        kv("  available", format_bytes(disk_avail), p),
        kv("  used", format_bytes(disk_used), p),
        vec![Span::raw("")],
        vec!["CAPABILITIES / UNKNOWNS".fg(p.a).bold()],
        vec![
            "  platform: ".fg(p.sub),
            pointer_str(t, "/capabilities/platform").unwrap_or("N/A").to_string().fg(p.fg),
            "  memory: ".fg(p.sub),
            cap_flag("memory").fg(p.fg),
            "  pressure: ".fg(p.sub),
            cap_flag("memory_pressure").fg(p.fg),
            "  swap: ".fg(p.sub),
            cap_flag("swap").fg(p.fg),
        ],
        vec![
            "  cpu: ".fg(p.sub),
            cap_flag("cpu").fg(p.fg),
            "  disk: ".fg(p.sub),
            cap_flag("disk").fg(p.fg),
        ],
        vec!["  unknown fields: ".fg(p.sub), unknown.fg(p.dim)],
        vec!["  notes: ".fg(p.sub), notes.fg(p.dim)],
    ];
    join_lines(lines)
}

fn cache_content(data: &AppData, p: &Palette) -> Vec<Span<'static>> {
    let c = data.cache();
    let enabled = jbool(c, "enabled");
    let entries = ju64(c, "entries");
    let total = ju64(c, "total_bytes");
    let max = ju64(c, "max_bytes");
    let root = jstr(c, "root").unwrap_or("N/A");
    let error = jstr(c, "error").unwrap_or("none");
    join_lines(vec![
        vec!["VERIFIED-ARTIFACT CACHE".fg(p.a).bold()],
        kv("  enabled", match enabled { Some(true) => "true", Some(false) => "false", None => "N/A" }, p),
        kv("  entries", entries.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()), p),
        kv("  bytes", format!("{} / {} max", format_bytes(total), format_bytes(max)), p),
        kv("  root", root, p),
        kv("  error", error, p),
        vec![Span::raw("")],
        vec!["BLAKE3 verified-artifact archive (H16).".fg(p.sub)],
        vec!["Opt-in: --cache-max-mb N --cache-dir PATH.".fg(p.sub)],
        vec!["Off by default; never bypasses Gradle.".fg(p.sub)],
        vec!["Stores only artifacts that passed verification.".fg(p.sub)],
        vec!["Key: workspace inputs + toolchain + build plan.".fg(p.sub)],
        vec!["Signing secrets are never stored.".fg(p.sub)],
        vec!["Leased entries are never cleared.".fg(p.sub)],
        vec![Span::raw("")],
        vec!["Press x or click below to clear unleased entries.".fg(p.dim)],
    ])
}

fn benchmark_content(data: &AppData, p: &Palette) -> Vec<Span<'static>> {
    let _ = data;
    join_lines(vec![
        vec!["REPRODUCIBLE BENCHMARK PROTOCOL (H02 / H13)".fg(p.a).bold()],
        vec![Span::raw("")],
        vec!["  No benchmark samples are exposed through the coordinator IPC.".fg(p.warn)],
        vec!["  The dashboard does not fabricate benchmark numbers.".fg(p.sub)],
        vec![Span::raw("")],
        vec!["  Run the protocol harness from the repository:".fg(p.fg)],
        vec!["    hope benchmark --baseline all --workload single-warm-rn \\".fg(p.blue)],
        vec!["      --repetitions 5 --cache-mode warm --artifact apk --out <dir>".fg(p.blue)],
        vec![Span::raw("")],
        vec!["  Conditions:".fg(p.sub)],
        vec!["    B0 default-gradle      B1 tuned-concurrent   B2 tuned-sequential".fg(p.fg)],
        vec!["    B3 rust-only           B4 blood-rust".fg(p.fg)],
        vec![Span::raw("")],
        vec!["  Proposed gates (docs/BENCHMARK-SPEC.md):".fg(p.sub)],
        vec!["    ≥20% lower peak managed memory and ≥30% lower swap growth".fg(p.fg)],
        vec!["    ≥30% lower p95 responsiveness latency vs tuned concurrent".fg(p.fg)],
        vec!["    ≤10% makespan regression; idle combined RSS ≤50 MiB; IPC ≤1%".fg(p.fg)],
        vec!["    zero observed orphan processes; all correctness tests pass".fg(p.fg)],
        vec![Span::raw("")],
        vec!["  Raw results, environment metadata and pass/fail accounting belong".fg(p.sub)],
        vec!["  in the repository benchmark results tracked for issue #6.".fg(p.sub)],
    ])
}

fn settings_content(data: &AppData, p: &Palette, light: bool) -> Vec<Span<'static>> {
    let g = data.governor();
    let cap = g.get("capacity").unwrap_or(&Value::Null);
    let summary = &data.summary;
    let pid = ju64(summary, "coordinator_pid");
    let uptime = ju64(summary, "uptime_ms");
    let cancel_grace = pointer_u64(summary, "/cancel/graceful_ms");
    let cancel_kill = pointer_u64(summary, "/cancel/kill_wait_ms");
    let generation = ju64(g, "generation");
    let cache_enabled = jbool(data.cache(), "enabled");
    let engine = jstr(data.policy(), "engine").unwrap_or("N/A");
    let healthy = jbool(data.policy(), "healthy");
    join_lines(vec![
        vec!["RUNTIME GOVERNOR POLICY".fg(p.a).bold()],
        kv("  generation", generation.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()), p),
        kv("  memory cap (configured)", format_bytes(pointer_u64(cap, "memory_cap_bytes")), p),
        kv("  memory capacity (effective)", format_bytes(pointer_u64(cap, "memory_bytes")), p),
        kv("  physical memory", format_bytes(pointer_u64(cap, "physical_memory_bytes")), p),
        kv("  non-build demand", format_bytes(pointer_u64(cap, "non_build_demand_bytes")), p),
        kv("  safety reserve", format_bytes(pointer_u64(cap, "safety_reserve_bytes")), p),
        kv("  cpu cap units", pointer_u64(cap, "cpu_cap_units").map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()), p),
        kv("  disk reserve", format_bytes(pointer_u64(cap, "disk_reserve_bytes")), p),
        vec![Span::raw("")],
        vec!["  Updates are runtime-only via `hope governor set ...` and reset on".fg(p.sub)],
        vec!["  coordinator restart. Lowering capacity below active reservations is".fg(p.sub)],
        vec!["  rejected atomically; active reservations are preserved on changes.".fg(p.sub)],
        vec![Span::raw("")],
        vec!["COORDINATOR".fg(p.a).bold()],
        kv("  pid", pid.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()), p),
        kv("  uptime", uptime.map(format_duration).unwrap_or_else(|| "N/A".into()), p),
        kv("  version", jstr(&data.hello, "version").unwrap_or("N/A"), p),
        kv("  policy engine", engine, p),
        kv("  policy healthy", match healthy { Some(true) => "true", Some(false) => "false", None => "N/A" }, p),
        kv("  cache enabled", match cache_enabled { Some(true) => "true", Some(false) => "false", None => "N/A" }, p),
        kv("  cancel grace / kill wait", format!("{} / {}", cancel_grace.map(format_duration).unwrap_or_else(|| "N/A".into()), cancel_kill.map(format_duration).unwrap_or_else(|| "N/A".into())), p),
        vec![Span::raw("")],
        vec!["DISPLAY".fg(p.a).bold()],
        kv("  theme", if light { "light" } else { "dark" }, p),
        kv("  no-color / mono", if p.mono { "true" } else { "false" }, p),
        vec!["  Press t to toggle light/dark when color is enabled.".fg(p.sub)],
        vec![Span::raw("")],
        vec!["CLI EQUIVALENTS".fg(p.a).bold()],
        vec!["  hope governor snapshot".fg(p.blue)],
        vec!["  hope governor set --max-memory SIZE --cpu-cap-units N".fg(p.blue)],
        vec!["  hope doctor | hope cache stats | hope cache clear | hope benchmark".fg(p.blue)],
    ])
}

fn scheduler_summary_content(data: &AppData, p: &Palette, compact: bool) -> Vec<Span<'static>> {
    let g = data.governor();
    let pressure = jstr(g, "pressure").unwrap_or("N/A");
    let light_a = pointer_str(g, "/admission/light").unwrap_or("?");
    let heavy_a = pointer_str(g, "/admission/heavy").unwrap_or("?");
    let maint = g.pointer("/admission/maintenance_deferred").and_then(|v| v.as_bool());
    let cap = pointer_u64(g, "/capacity/memory_bytes");
    let reserved = pointer_u64(g, "reserved_memory_bytes");
    let avail = pointer_u64(g, "available_memory_bytes");
    let active_res = ju64(g, "active_reservations");
    let heavy_res = ju64(g, "heavy_reservations");
    let heavy_pct = jf64(g, "heavy_memory_percent");
    let generation = ju64(g, "generation");
    let queued = data.sessions.iter().filter(|s| s.state == "QUEUED" || s.state == "PAUSED").count();
    let lines = if compact {
        vec![
            vec![
                "pressure ".fg(p.sub),
                pressure.to_string().fg(pressure_color(pressure, p)).bold(),
                " · light ".fg(p.sub),
                light_a.to_string().fg(if light_a == "allowed" { p.ok } else { p.warn }),
                " · heavy ".fg(p.sub),
                heavy_a.to_string().fg(if heavy_a == "allowed" { p.ok } else { p.warn }),
            ],
            vec![
                "budget ".fg(p.sub),
                format!("res {} / {} · free {}", format_bytes(reserved), format_bytes(cap), format_bytes(avail)).fg(p.fg),
            ],
            vec![
                "active ".fg(p.sub),
                active_res.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()).fg(p.fg),
                " · heavy ".fg(p.sub),
                heavy_res.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()).fg(p.fg),
                " · heavy% ".fg(p.sub),
                heavy_pct.map(|v| format!("{v:.1}%")).unwrap_or_else(|| "N/A".into()).fg(p.fg),
                " · gen ".fg(p.sub),
                generation.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()).fg(p.fg),
                " · wait ".fg(p.sub),
                queued.to_string().fg(p.fg),
            ],
            vec!["ordering priority then FIFO; reservations preserved".fg(p.dim)],
        ]
    } else {
        vec![
            vec![
                "pressure ".fg(p.sub),
                pressure.to_string().fg(pressure_color(pressure, p)).bold(),
                "  admission light ".fg(p.sub),
                light_a.to_string().fg(if light_a == "allowed" { p.ok } else { p.warn }),
                " heavy ".fg(p.sub),
                heavy_a.to_string().fg(if heavy_a == "allowed" { p.ok } else { p.warn }),
                format!("  maintenance_deferred {}", maint.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into())).fg(p.dim),
            ],
            vec![
                "budget ".fg(p.sub),
                format!("reserved {} / capacity {} · available {}", format_bytes(reserved), format_bytes(cap), format_bytes(avail)).fg(p.fg),
            ],
            vec![
                "reservations ".fg(p.sub),
                format!(
                    "active {} · heavy {} · heavy_memory_percent {} · generation {} · queued/paused {}",
                    active_res.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
                    heavy_res.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
                    heavy_pct.map(|v| format!("{v:.1}%")).unwrap_or_else(|| "N/A".into()),
                    generation.map(|v| v.to_string()).unwrap_or_else(|| "N/A".into()),
                    queued
                ).fg(p.fg),
            ],
            vec!["ordering ".fg(p.sub), "waiting: priority then FIFO; active reservations are never evicted on budget changes".fg(p.dim)],
        ]
    };
    join_lines(lines)
}

fn overview_table_rows(data: &AppData, compact: bool) -> Vec<Vec<String>> {
    let now = now_ms();
    data.sessions
        .iter()
        .map(|row| {
            let d = derive_status(data.status(&row.id));
            if compact {
                vec![
                    row.short_id(),
                    row.project_label(),
                    row.state.clone(),
                    format_bytes(d.reserved_bytes),
                ]
            } else {
                vec![
                    row.short_id(),
                    row.project_label(),
                    row.state.clone(),
                    format_bytes(d.reserved_bytes),
                    format_duration(row.elapsed_ms(now)),
                ]
            }
        })
        .collect()
}

fn sessions_table_rows(data: &AppData, compact: bool) -> Vec<Vec<String>> {
    let now = now_ms();
    data.sessions
        .iter()
        .map(|row| {
            let d = derive_status(data.status(&row.id));
            if compact {
                vec![
                    row.short_id(),
                    row.project_label(),
                    row.state.clone(),
                    format_bytes(d.reserved_bytes),
                    format_duration(row.elapsed_ms(now)),
                ]
            } else {
                vec![
                    row.short_id(),
                    row.project_label(),
                    h(&row.framework()),
                    row.artifact().to_uppercase(),
                    row.state.clone(),
                    priority_label(&row.priority()),
                    format_bytes(d.reserved_bytes),
                    format_bytes(d.observed_bytes),
                    format_duration(row.elapsed_ms(now)),
                ]
            }
        })
        .collect()
}

fn scheduler_rows(data: &AppData, compact: bool) -> Vec<Vec<String>> {
    let now = now_ms();
    data.sessions
        .iter()
        .map(|row| {
            let reason = queue_reason(data, row).unwrap_or_else(|| "-".into());
            if compact {
                vec![
                    row.short_id(),
                    row.state.clone(),
                    reason,
                    format_duration(row.elapsed_ms(now)),
                ]
            } else {
                vec![
                    row.short_id(),
                    row.project_label(),
                    priority_label(&row.priority()),
                    row.state.clone(),
                    reason,
                    format_duration(row.elapsed_ms(now)),
                ]
            }
        })
        .collect()
}

fn confirm_text(confirm: &Confirm) -> String {
    match confirm {
        Confirm::Cancel(id) => format!("Cancel session {id}? [y/N] (n/ESC keep)"),
        Confirm::CacheClear => "Clear unleased cache entries? [y/N] (n/ESC keep)".into(),
    }
}

fn footer_status_text(st: &UiState, p: &Palette) -> Vec<Span<'static>> {
    if let Some(confirm) = &st.confirm {
        return vec![format!("! {}", confirm_text(confirm)).fg(p.warn).bold()];
    }
    if let Some(notice) = &st.notice {
        let color = if notice.contains("failed") || notice.contains("error") {
            p.err
        } else {
            p.warn
        };
        return vec![format!("● {}", notice).fg(color)];
    }
    let active = st.data.sessions.iter().filter(|s| !s.is_terminal()).count();
    let queued = st.data.sessions.iter().filter(|s| s.state == "QUEUED" || s.state == "PAUSED").count();
    let pressure = jstr(st.data.governor(), "pressure").unwrap_or("N/A");
    let reserved = pointer_u64(st.data.governor(), "reserved_memory_bytes");
    let cap = pointer_u64(st.data.governor(), "/capacity/memory_bytes");
    vec![
        "● ".fg(p.ok),
        "Connected".fg(p.ok),
        format!("  {} active · {} queued  ", active, queued).fg(p.sub),
        format!("reserved {} / {}  ", format_bytes(reserved), format_bytes(cap)).fg(p.fg),
        format!("pressure {pressure}  ").fg(pressure_color(pressure, p)),
        format!("{}  ", TAB_LABELS[st.tab.index()]).fg(p.a).bold(),
        format_clock_ms(now_ms()).fg(p.dim),
    ]
}

impl Widgets {
    fn apply_all(
        &mut self,
        st_data: &AppData,
        selected_id: Option<&str>,
        tab: Tab,
        confirm: Option<&Confirm>,
        notice: Option<&str>,
        light: bool,
        mono: bool,
        width: u16,
    ) {
        let p = palette(light, mono);
        let compact = self.compact;
        let max_chars = width.saturating_sub(6).max(20) as usize;
        let selected_index = selected_id.and_then(|id| st_data.sessions.iter().position(|s| s.id == id));

        self.header_left.set_text(header_left_content(st_data, &p, compact));
        self.header_right.set_text(header_right_content(st_data, &p, compact));

        self.tab_bar.set_text(tab_bar_content(tab, &p, compact));
        for (index, page) in self.pages.iter().enumerate() {
            page.visible(index == tab.index());
        }

        // Tables (all pages stay in sync on the same session order).
        self.overview.table.set_rows(overview_table_rows(st_data, self.overview.compact));
        self.overview.table.select(selected_index);
        self.sessions.table.set_rows(sessions_table_rows(st_data, self.sessions.compact));
        self.sessions.table.select(selected_index);
        self.scheduler.table.set_rows(scheduler_rows(st_data, self.scheduler.compact));
        self.scheduler.table.select(selected_index);

        if let Some(summary) = &self.overview.summary {
            summary.set_text(join_lines(compact_summary_lines(st_data, &p)));
        }
        if let Some(cpu) = &self.overview.cpu {
            cpu.set_text(join_lines(cpu_summary_lines(st_data, &p)));
        }
        if let Some(mem) = &self.overview.mem {
            mem.set_text(join_lines(memory_summary_lines(st_data, &p)));
        }
        if let Some(disk) = &self.overview.disk {
            disk.set_text(join_lines(disk_summary_lines(st_data, &p)));
        }
        self.overview
            .inspector
            .set_text(inspector_content(st_data, selected_id, &p, self.overview.compact));
        if let Some(logs) = &self.overview.logs {
            let entries = collect_logs(st_data, selected_id, 5);
            logs.set_text(logs_content(&entries, &p, max_chars));
        }
        self.sessions
            .inspector
            .set_text(inspector_content(st_data, selected_id, &p, self.sessions.compact));
        self.scheduler
            .summary
            .set_text(scheduler_summary_content(st_data, &p, self.scheduler.compact));
        self.resources.set_text(resources_content(st_data, &p));
        self.cache.set_text(cache_content(st_data, &p));
        self.cache_clear
            .set_text(" [x] Clear unleased entries ")
            .fg(if jbool(st_data.cache(), "enabled") == Some(true) { p.err } else { p.dim });
        let entries = collect_logs(st_data, selected_id, 200);
        self.logs.set_text(logs_content(&entries, &p, max_chars));
        self.benchmark.set_text(benchmark_content(st_data, &p));
        self.settings.set_text(settings_content(st_data, &p, light));

        self.footer_hint.set_text(footer_hint_text(compact));
        let footer = if let Some(confirm) = confirm {
            vec![format!("! {}", confirm_text(confirm)).fg(p.warn).bold()]
        } else if let Some(notice) = notice {
            let color = if notice.contains("failed") || notice.contains("error") {
                p.err
            } else {
                p.warn
            };
            vec![format!("● {notice}").fg(color)]
        } else {
            let active = st_data.sessions.iter().filter(|s| !s.is_terminal()).count();
            let queued = st_data
                .sessions
                .iter()
                .filter(|s| s.state == "QUEUED" || s.state == "PAUSED")
                .count();
            let pressure = jstr(st_data.governor(), "pressure").unwrap_or("N/A");
            let reserved = pointer_u64(st_data.governor(), "reserved_memory_bytes");
            let cap = pointer_u64(st_data.governor(), "/capacity/memory_bytes");
            if compact {
                vec![
                    "● ".fg(p.ok),
                    "Connected".fg(p.ok),
                    format!(" {active}a·{queued}q  res {} / {}  ", format_bytes(reserved), format_bytes(cap)).fg(p.sub),
                    format!("{}", TAB_LABELS[tab.index()]).fg(p.a).bold(),
                ]
            } else {
                vec![
                    "● ".fg(p.ok),
                    "Connected".fg(p.ok),
                    format!("  {} active · {} queued  ", active, queued).fg(p.sub),
                    format!("res {} / {}", format_bytes(reserved), format_bytes(cap)).fg(p.fg),
                    format!("  pressure {pressure}  ").fg(pressure_color(pressure, &p)),
                    format!("{}  ", TAB_LABELS[tab.index()]).fg(p.a).bold(),
                    format_clock_ms(now_ms()).fg(p.dim),
                ]
            }
        };
        self.footer_status.set_text(footer);
        self.footer_status.fg(p.fg).bg(p.panel);

        self.focus_active(tab);
    }

    fn focus_active(&self, tab: Tab) {
        let tables = &[
            (Tab::Overview, &self.overview.table),
            (Tab::Sessions, &self.sessions.table),
            (Tab::Scheduler, &self.scheduler.table),
        ];
        for (table_tab, table) in tables {
            let active = tab == *table_tab && (tab != Tab::Overview || true);
            table.focusable(active);
            if active {
                table.focus();
            }
        }
        if tab == Tab::Resources {
            self.resources_scroll.focusable(true);
            self.resources_scroll.focus();
        } else {
            self.resources_scroll.focusable(false);
        }
        if tab == Tab::Logs {
            self.logs_scroll.focusable(true);
            self.logs_scroll.focus();
        } else {
            self.logs_scroll.focusable(false);
        }
        if tab == Tab::Cache {
            self.cache_scroll.focusable(true);
            self.cache_scroll.focus();
        } else {
            self.cache_scroll.focusable(false);
        }
        if tab == Tab::Benchmark {
            self.benchmark_scroll.focusable(true);
            self.benchmark_scroll.focus();
        } else {
            self.benchmark_scroll.focusable(false);
        }
        if tab == Tab::Settings {
            self.settings_scroll.focusable(true);
            self.settings_scroll.focus();
        } else {
            self.settings_scroll.focusable(false);
        }
    }
}

fn ensure_selection(st: &mut UiState) -> bool {
    let new_id = if let Some(current) = &st.selected_id {
        if st.data.sessions.iter().any(|s| &s.id == current) {
            Some(current.clone())
        } else {
            st.data.sessions.first().map(|s| s.id.clone())
        }
    } else {
        st.data.sessions.first().map(|s| s.id.clone())
    };
    if new_id != st.selected_id {
        st.selected_id = new_id.clone();
        let _ = st.cmd_tx.send(WorkerCmd::Select(new_id));
        true
    } else {
        false
    }
}

fn apply_all(app: &App, state_rc: &Rc<RefCell<UiState>>) {
    let mut st = state_rc.borrow_mut();
    ensure_selection(&mut st);
    let Some(mut widgets) = st.widgets.take() else { return };
    let selected_id = st.selected_id.clone();
    let tab = st.tab;
    let confirm = st.confirm.clone();
    let notice = st.notice.clone();
    let light = st.light;
    let mono = st.mono;
    let width = st.width;
    widgets.apply_all(
        &st.data,
        selected_id.as_deref(),
        tab,
        confirm.as_ref(),
        notice.as_deref(),
        light,
        mono,
        width,
    );
    let _ = app;
    st.widgets = Some(widgets);
}

fn apply_footer_only(app: &App, state_rc: &Rc<RefCell<UiState>>) {
    let _ = app;
    let mut st = state_rc.borrow_mut();
    let Some(widgets) = st.widgets.take() else { return };
    let p = palette(st.light, st.mono);
    let text = if let Some(confirm) = &st.confirm {
        vec![format!("! {}", confirm_text(confirm)).fg(p.warn).bold()]
    } else if let Some(notice) = &st.notice {
        let color = if notice.contains("failed") || notice.contains("error") {
            p.err
        } else {
            p.warn
        };
        vec![format!("● {notice}").fg(color)]
    } else {
        footer_status_text(&st, &p)
    };
    widgets.footer_status.set_text(text).fg(p.fg).bg(p.panel);
    st.widgets = Some(widgets);
}

fn rebuild(app: &App, state_rc: &Rc<RefCell<UiState>>) {
    let widgets = build_ui(app, state_rc);
    state_rc.borrow_mut().widgets = Some(widgets);
    apply_all(app, state_rc);
}

fn set_tab(app: &App, state_rc: &Rc<RefCell<UiState>>, index: usize) {
    if index >= TAB_COUNT {
        return;
    }
    {
        let mut st = state_rc.borrow_mut();
        st.tab = Tab::from_index(index);
        st.notice = None;
        st.confirm = None;
    }
    apply_all(app, state_rc);
}

fn select_index(cx: &mut Cx<'_>, state_rc: &Rc<RefCell<UiState>>, index: usize) {
    let app: &App = &**cx;
    let changed_id = {
        let mut st = state_rc.borrow_mut();
        let Some(row) = st.data.sessions.get(index).cloned() else { return };
        let changed = st.selected_id.as_deref() != Some(row.id.as_str());
        st.selected_id = Some(row.id.clone());
        st.notice = None;
        if changed {
            let _ = st.cmd_tx.send(WorkerCmd::Select(Some(row.id)));
        }
        changed
    };
    if changed_id {
        apply_all(app, state_rc);
    }
}

fn confirm_cache_clear(cx: &mut Cx<'_>, state_rc: &Rc<RefCell<UiState>>) {
    let app: &App = &**cx;
    {
        let mut st = state_rc.borrow_mut();
        st.tab = Tab::Cache;
        st.confirm = Some(Confirm::CacheClear);
        st.notice = None;
    }
    apply_all(app, state_rc);
    apply_footer_only(app, state_rc);
}

fn request_cancel(cx: &mut Cx<'_>, state_rc: &Rc<RefCell<UiState>>) {
    let app: &App = &**cx;
    let maybe_id = { state_rc.borrow().selected_id.clone() };
    let Some(id) = maybe_id else {
        let mut st = state_rc.borrow_mut();
        st.notice = Some("no session selected".into());
        drop(st);
        apply_footer_only(app, state_rc);
        return;
    };
    {
        let mut st = state_rc.borrow_mut();
        st.confirm = Some(Confirm::Cancel(id));
        st.notice = None;
    }
    apply_footer_only(app, state_rc);
}

fn handle_key(cx: &mut Cx<'_>, state_rc: &Rc<RefCell<UiState>>, key: &KeyEvent) {
    let ch = match key.code {
        KeyCode::Char(c) => Some(c),
        _ => None,
    };
    let is_confirm = { state_rc.borrow().confirm.is_some() };
    if is_confirm {
        if key.matches("q") || key.matches("ctrl+c") {
            cx.quit();
            return;
        }
        let confirm = { state_rc.borrow_mut().confirm.take() };
        match ch {
            Some('y') | Some('Y') => {
                if let Some(confirm) = confirm {
                    match confirm {
                        Confirm::Cancel(id) => {
                            let _ = state_rc.borrow().cmd_tx.send(WorkerCmd::Cancel(id));
                            state_rc.borrow_mut().notice = Some("cancelling; waiting for cleanup confirmation".into());
                        }
                        Confirm::CacheClear => {
                            let _ = state_rc.borrow().cmd_tx.send(WorkerCmd::CacheClear);
                            state_rc.borrow_mut().notice = Some("clearing unleased cache entries".into());
                        }
                    }
                    let app: &App = &**cx;
                    apply_footer_only(app, state_rc);
                }
            }
            Some('n') | Some('N') | _ if key.matches("escape") || matches!(ch, Some('n') | Some('N')) => {
                if let Some(confirm) = confirm {
                    let mut st = state_rc.borrow_mut();
                    st.notice = Some(match confirm {
                        Confirm::Cancel(_) => "cancel aborted".into(),
                        Confirm::CacheClear => "cache clear aborted".into(),
                    });
                    drop(st);
                    let app: &App = &**cx;
                    apply_footer_only(app, state_rc);
                } else {
                    state_rc.borrow_mut().confirm = None;
                    let app: &App = &**cx;
                    apply_footer_only(app, state_rc);
                }
            }
            _ => {
                // Keep confirmation pending; consume unrelated keys.
                let mut st = state_rc.borrow_mut();
                st.confirm = confirm;
                drop(st);
            }
        }
        cx.prevent_default();
        return;
    }

    if key.matches("q") || key.matches("ctrl+c") {
        cx.quit();
        return;
    }
    if key.matches("tab") || key.matches("shift+tab") {
        cx.prevent_default();
        let current = state_rc.borrow().tab.index();
        let next = if key.matches("shift+tab") {
            (current + TAB_COUNT - 1) % TAB_COUNT
        } else {
            (current + 1) % TAB_COUNT
        };
        set_tab(&**cx, state_rc, next);
        return;
    }
    if let Some(c) = ch {
        if ('1'..='8').contains(&c) {
            cx.prevent_default();
            set_tab(&**cx, state_rc, (c as u8 - b'1') as usize);
            return;
        }
        match c {
            'c' | 'C' => {
                cx.prevent_default();
                request_cancel(cx, state_rc);
                return;
            }
            'p' | 'P' => {
                cx.prevent_default();
                let id = state_rc.borrow().selected_id.clone();
                if let Some(id) = id {
                    let _ = state_rc.borrow().cmd_tx.send(WorkerCmd::Pause(id.clone()));
                    state_rc.borrow_mut().notice = Some(format!("sending pause for {id}"));
                    let app: &App = &**cx;
                    apply_footer_only(app, state_rc);
                }
                return;
            }
            's' | 'S' => {
                cx.prevent_default();
                let id = state_rc.borrow().selected_id.clone();
                if let Some(id) = id {
                    let _ = state_rc.borrow().cmd_tx.send(WorkerCmd::Resume(id.clone()));
                    state_rc.borrow_mut().notice = Some(format!("sending resume for {id}"));
                    let app: &App = &**cx;
                    apply_footer_only(app, state_rc);
                }
                return;
            }
            'x' | 'X' => {
                let tab = state_rc.borrow().tab;
                if tab == Tab::Cache {
                    cx.prevent_default();
                    {
                        let mut st = state_rc.borrow_mut();
                        st.confirm = Some(Confirm::CacheClear);
                        st.notice = None;
                    }
                    let app: &App = &**cx;
                    apply_footer_only(app, state_rc);
                }
                return;
            }
            'r' | 'R' => {
                cx.prevent_default();
                let _ = state_rc.borrow().cmd_tx.send(WorkerCmd::Refresh);
                state_rc.borrow_mut().notice = Some("refresh requested".into());
                let app: &App = &**cx;
                apply_footer_only(app, state_rc);
                return;
            }
            't' | 'T' => {
                cx.prevent_default();
                {
                    let mut st = state_rc.borrow_mut();
                    if !st.mono {
                        st.light = !st.light;
                        st.notice = None;
                    }
                }
                rebuild(&**cx, state_rc);
                return;
            }
            _ => {}
        }
    }
    if key.matches("escape") {
        state_rc.borrow_mut().notice = None;
        let app: &App = &**cx;
        apply_footer_only(app, state_rc);
    }
}

fn handle_msg(cx: &mut Cx<'_>, state_rc: &Rc<RefCell<UiState>>, msg: WorkerMsg) {
    let app: &App = &**cx;
    match msg {
        WorkerMsg::Data(data) => {
            {
                let mut st = state_rc.borrow_mut();
                st.data = data;
            }
            apply_all(app, state_rc);
        }
        WorkerMsg::Notice(notice) => {
            {
                let mut st = state_rc.borrow_mut();
                st.notice = Some(notice);
                st.confirm = None;
            }
            apply_footer_only(app, state_rc);
        }
    }
}

fn drain_messages(cx: &mut Cx<'_>, state_rc: &Rc<RefCell<UiState>>) {
    let messages: Vec<WorkerMsg> = {
        let st = state_rc.borrow();
        let mut out = Vec::new();
        while let Ok(msg) = st.msg_rx.try_recv() {
            out.push(msg);
        }
        out
    };
    for msg in messages {
        handle_msg(cx, state_rc, msg);
    }
}

pub fn run(
    client: Client,
    hello: Value,
    initial_data: AppData,
    socket: PathBuf,
    refresh_ms: u64,
    no_color: bool,
) -> opentui::Result<()> {
    let mono = no_color
        || std::env::var_os("NO_COLOR").map(|v| !v.is_empty()).unwrap_or(false)
        || std::env::var_os("TERM").map(|v| v == "dumb").unwrap_or(false);
    let p = palette(false, mono);
    let app = App::new(
        AppOptions::default()
            .with_theme(app_theme(&p))
            .with_title("hope top"),
    )?;
    let (w, h) = app.size();
    let width = if w == 0 { 100 } else { w };
    let height = if h == 0 { 30 } else { h };
    let selected_id = initial_data.sessions.first().map(|s| s.id.clone());
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();
    worker::spawn(
        client,
        hello,
        socket,
        selected_id.clone(),
        Duration::from_millis(refresh_ms.max(100)),
        cmd_rx,
        msg_tx,
    );
    let state_rc = Rc::new(RefCell::new(UiState {
        data: initial_data,
        selected_id,
        tab: Tab::Overview,
        confirm: None,
        notice: None,
        width,
        height,
        light: false,
        mono,
        cmd_tx,
        msg_rx,
        widgets: None,
    }));

    app.root().bg(p.bg).column().gap(0).padding(0);
    let widgets = build_ui(&app, &state_rc);
    state_rc.borrow_mut().widgets = Some(widgets);
    apply_all(&app, &state_rc);

    let rc_key = Rc::clone(&state_rc);
    app.on_key(move |cx, key| {
        handle_key(cx, &rc_key, key);
    });

    let rc_timer = Rc::clone(&state_rc);
    app.set_interval(Duration::from_millis(50), move |cx| {
        drain_messages(cx, &rc_timer);
    });

    let rc_layout = Rc::clone(&state_rc);
    app.on_layout_changed(move |cx, w, h| {
        let w = w.max(20).min(u16::MAX as u32) as u16;
        let h = h.max(8).min(u16::MAX as u32) as u16;
        let changed = {
            let mut st = rc_layout.borrow_mut();
            if st.width == w && st.height == h {
                false
            } else {
                st.width = w;
                st.height = h;
                true
            }
        };
        if changed {
            let app: &App = &**cx;
            rebuild(app, &rc_layout);
        }
    });

    let result = app.run();
    let _ = state_rc.borrow().cmd_tx.send(WorkerCmd::Quit);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::SessionRow;
    use serde_json::json;

    #[test]
    fn palette_uses_design_tokens_and_mono_fallback() {
        let dark = palette(false, false);
        assert_eq!(dark.bg, Color::hex(0x0c0e10));
        assert_eq!(dark.a, Color::hex(0x34d399));
        let light = palette(true, false);
        assert_eq!(light.bg, Color::hex(0xf4f5f7));
        assert_eq!(light.a, Color::hex(0x047857));
        let mono = palette(false, true);
        assert!(mono.mono);
        assert_eq!(mono.a, Color::DEFAULT_FOREGROUND);
    }

    #[test]
    fn confirm_prompt_contract_is_stable() {
        assert_eq!(
            confirm_text(&Confirm::Cancel("s-1".into())),
            "Cancel session s-1? [y/N] (n/ESC keep)"
        );
        assert_eq!(
            confirm_text(&Confirm::CacheClear),
            "Clear unleased cache entries? [y/N] (n/ESC keep)"
        );
    }

    #[test]
    fn inspector_unknowns_are_na_not_fabricated() {
        let p = palette(false, false);
        let data = AppData {
            sessions: vec![SessionRow {
                id: "s-1".into(),
                workspace_id: "/tmp/w".into(),
                state: "QUEUED".into(),
                created_at: 1,
                updated_at: 1,
                spec: json!({"priority":"normal","artifact":"apk"}),
            }],
            summary: json!({"governor":{"pressure":"normal","admission":{"light":"allowed","heavy":"allowed"}},"policy":{"healthy":true}}),
            ..Default::default()
        };
        let compact = inspector_content(&data, Some("s-1"), &p, true);
        let text: String = compact.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("queue reason: waiting for budget/queue"));
        assert!(text.contains("N/A"));
        let no_sel = inspector_content(&data, None, &p, true);
        let text: String = no_sel.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "No session selected.");
    }
    fn sample_data() -> AppData {
        let now = now_ms();
        let mut statuses = std::collections::HashMap::new();
        statuses.insert(
            "s-run".to_string(),
            crate::data::SessionStatus {
                events: vec![
                    json!({"seq":1,"session_id":"s-run","type":"session.created","payload":{},"created_at":now.saturating_sub(3000)}),
                    json!({"seq":2,"session_id":"s-run","type":"reservation.created","payload":{"memory_bytes":16777216u64,"cpu_units":2},"created_at":now.saturating_sub(2600)}),
                    json!({"seq":3,"session_id":"s-run","type":"process.started","payload":{"pid":4242,"pgid":4242},"created_at":now.saturating_sub(2500)}),
                ],
                logs: vec!["> Task :app:compileReleaseJavaWithJavac".into()],
                reservation: Some(json!({"id":"r-1","session_id":"s-run","memory_bytes":16777216u64,"cpu_units":2,"state":"active","created_at":now,"updated_at":now})),
            },
        );
        AppData {
            sessions: vec![
                SessionRow {
                    id: "s-run".into(),
                    workspace_id: "/tmp/projects/ghapy".into(),
                    state: "RUNNING".into(),
                    created_at: now.saturating_sub(2000),
                    updated_at: now,
                    spec: json!({"priority":"high","mode":"balanced","artifact":"apk","framework":"expo","variant":"release"}),
                },
                SessionRow {
                    id: "s-queue".into(),
                    workspace_id: "/tmp/projects/android-lab".into(),
                    state: "QUEUED".into(),
                    created_at: now,
                    updated_at: now,
                    spec: json!({"priority":"normal","mode":"eco","artifact":"aab","framework":"kotlin","variant":"release"}),
                },
            ],
            statuses,
            summary: json!({
                "coordinator_pid": 1234,
                "uptime_ms": 65000,
                "governor": {
                    "generation": 3,
                    "pressure": "normal",
                    "admission": {"light":"allowed","heavy":"allowed","maintenance_deferred":false},
                    "capacity": {"memory_bytes":4831838208u64,"memory_cap_bytes":8589934592u64,"physical_memory_bytes":8589934592u64,"non_build_demand_bytes":2684354560u64,"safety_reserve_bytes":1073741824u64,"cpu_cap_units":8,"disk_reserve_bytes":67108864u64},
                    "reserved_memory_bytes":16777216u64,
                    "available_memory_bytes":4815060992u64,
                    "active_reservations":1,
                    "heavy_reservations":1,
                    "heavy_memory_percent":0.0
                },
                "telemetry": {
                    "sampled_at_ms": now,
                    "capabilities": {"platform":"macos","memory":true,"memory_pressure":true,"swap":true,"cpu":true,"disk":true,"notes":[]},
                    "memory": {"total_bytes":8589934592u64,"available_bytes":2684354560u64,"free_bytes":536870912u64,"inactive_bytes":1073741824u64,"wired_bytes":null,"compressor_bytes":null,"swap_used_bytes":0u64,"swap_total_bytes":0u64,"pressure_level":"normal","pressure_raw":1},
                    "cpu": {"logical_cores":8,"load_average_1m":0.55,"load_average_5m":0.40,"load_average_15m":0.35},
                    "disk": {"path":"/","filesystem":"apfs","total_bytes":512000000000u64,"available_bytes":256000000000u64},
                    "unknown_fields": ["memory.purgeable_bytes"]
                },
                "policy": {"engine":"blood-policy","healthy":true},
                "cache": {"enabled":false,"entries":0,"total_bytes":0,"max_bytes":0,"root":null},
                "cancel": {"graceful_ms":5000,"kill_wait_ms":5000}
            }),
            hello: json!({"version":"0.1.0"}),
            fetched_at_ms: now,
        }
    }

    fn test_state(data: AppData, width: u16, height: u16) -> Rc<RefCell<UiState>> {
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let (_msg_tx, msg_rx) = std::sync::mpsc::channel();
        Rc::new(RefCell::new(UiState {
            data,
            selected_id: Some("s-run".into()),
            tab: Tab::Overview,
            confirm: None,
            notice: None,
            width,
            height,
            light: false,
            mono: false,
            cmd_tx,
            msg_rx,
            widgets: None,
        }))
    }

    #[test]
    fn dashboard_renders_all_pages_at_desktop_and_compact_sizes() {
        for (width, height, compact) in [(100u16, 30u16, false), (60, 24, true)] {
            let app = opentui::testing::TestApp::new(width, height);
            let state = test_state(sample_data(), width, height);
            let widgets = build_ui(&app, &state);
            state.borrow_mut().widgets = Some(widgets);
            apply_all(&app, &state);
            let text = app.text();
            if std::env::var_os("HOPE_TOP_TEST_PRINT").is_some() {
                println!("--- {width}x{height} ---\n{text}");
            }
            assert!(text.contains("Hope top"), "{width}x{height}: {text}");
            assert!(text.contains("RUNNING") && text.contains("QUEUED"), "{width}x{height}: {text}");
            assert!(text.contains("pressure normal"), "{width}x{height}: {text}");
            if compact {
                assert!(text.contains("Summary"));
            } else {
                assert!(text.contains("Memory") && text.contains("Live build logs"));
            }
            for index in 0..TAB_COUNT {
                state.borrow_mut().tab = Tab::from_index(index);
                apply_all(&app, &state);
                let page_text = app.text();
                if std::env::var_os("HOPE_TOP_TEST_PRINT").is_some() && index > 0 {
                    println!("--- {width}x{height} {} ---\n{page_text}", TAB_LABELS[index]);
                }
                assert!(!page_text.is_empty());
            }
        }
    }

}
