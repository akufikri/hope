//! `hope top`: optional OpenTUI terminal dashboard for the local coordinator.
//!
//! Read-only against the coordinator except explicit, confirmed actions
//! (`session.cancel`, `session.pause`, `session.resume`, `cache.clear`).
//! Non-TTY and `--once` output stays plain text with no ANSI control codes.

mod data;
mod plain;
mod ui;
mod worker;

use std::path::PathBuf;
use std::process::ExitCode;

use hope_ipc::Client;

use crate::data::fetch_data;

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
     keys: 1-8 or Tab switch panels, up/down or j/k select, Enter inspect,\n\
           c cancel (confirm y/n), p pause, s resume, x clear unacked cache entries,\n\
           r refresh, t light/dark theme, q quit"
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
                if v.is_empty() {
                    return Err("empty --socket".into());
                }
                out.socket = Some(PathBuf::from(v));
            }
            "--home" => {
                i += 1;
                let v = args.get(i).ok_or("missing value for --home")?;
                if v.is_empty() {
                    return Err("empty --home".into());
                }
                out.home = Some(PathBuf::from(v));
            }
            "--refresh-ms" => {
                i += 1;
                let v = args.get(i).ok_or("missing value for --refresh-ms")?;
                let n: u64 = v
                    .parse()
                    .map_err(|_| "--refresh-ms must be an integer 100..=10000")?;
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

fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

fn run(args: Args) -> Result<u8, (u8, String)> {
    let Some(socket) = resolve_socket(&args) else {
        return Err((
            EXIT_ENV,
            "cannot resolve coordinator socket: set --socket, --home, HOPE_HOME or HOME".into(),
        ));
    };
    let mut client = Client::connect(&socket).map_err(|e| {
        (
            EXIT_ENV,
            format!("cannot connect to coordinator at {}: {e}", socket.display()),
        )
    })?;
    let hello = client
        .hello()
        .map_err(|e| (EXIT_COORDINATOR, format!("coordinator hello failed: {e}")))?;
    let initial = fetch_data(&mut client, &hello, None)
        .map_err(|e| (EXIT_COORDINATOR, format!("dashboard refresh failed: {e}")))?;

    if args.once || !is_tty(0) || !is_tty(1) {
        plain::print_once(&initial)
            .map_err(|e| (EXIT_COORDINATOR, format!("cannot write stdout: {e}")))?;
        return Ok(0);
    }

    ui::run(client, hello, initial, socket, args.refresh_ms, args.no_color).map_err(|e| {
        (
            EXIT_COORDINATOR,
            format!("open terminal dashboard failed: {e}"),
        )
    })?;
    Ok(0)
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
