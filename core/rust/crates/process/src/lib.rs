//! Process supervision primitives (H06).
//!
//! - Spawn takes an executable path plus argv; no shell is ever involved.
//! - Children are placed in their own process group (`process_group(0)`).
//! - A process start identity (pid + start time) is captured so cancellation
//!   can refuse to signal a pid that has been reused.
//! - Cancellation targets only owned, identity-verified processes: SIGTERM to
//!   the group (or verified individuals), a bounded grace period, then SIGKILL
//!   to whatever is still verified as ours, then a bounded wait. Anything still
//!   alive is reported as unconfirmed cleanup.
//! - Descendants are found by process-group membership plus the parent chain.
//!   A descendant that both changes its process group and outlives its parent
//!   cannot be attributed (disclosed limitation; see `core/rust/README.md`).
//!
//! PID reuse: macOS has no pidfd. Identity is checked immediately before every
//! signal, which shrinks but cannot eliminate the check-then-signal race.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: i32,
    /// Start time in microseconds (macOS: `pbi_start_tvsec * 1e6 + pbi_start_tvusec`).
    /// On Linux this stores `/proc/<pid>/stat` starttime ticks; identity is
    /// only ever compared within the same platform and boot.
    pub start_time_us: u64,
}

impl ProcessIdentity {
    pub fn new(pid: i32, start_time_us: u64) -> Self {
        ProcessIdentity { pid, start_time_us }
    }

    /// Stable textual encoding for journal rows.
    pub fn encode(&self) -> String {
        format!("v1:{}:{}", self.pid, self.start_time_us)
    }

    pub fn decode(text: &str) -> Option<ProcessIdentity> {
        let mut parts = text.split(':');
        if parts.next()? != "v1" {
            return None;
        }
        let pid: i32 = parts.next()?.parse().ok()?;
        let start: u64 = parts.next()?.parse().ok()?;
        if parts.next().is_some() || pid <= 0 {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            start_time_us: start,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub identity: ProcessIdentity,
    pub pgid: i32,
    pub ppid: i32,
    pub zombie: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

fn exit_info(status: ExitStatus) -> ExitInfo {
    use std::os::unix::process::ExitStatusExt;
    ExitInfo {
        code: status.code(),
        signal: status.signal(),
    }
}

/// Returns OS process info for `pid`, including zombies (needed to capture a
/// start identity even if the child exits immediately). `None` if no such pid.
pub fn process_info(pid: i32) -> Option<ProcessInfo> {
    sys::process_info(pid)
}

/// Returns the identity of a live (non-zombie) process.
pub fn live_identity(pid: i32) -> Option<ProcessIdentity> {
    process_info(pid).filter(|info| !info.zombie).map(|info| info.identity)
}

/// Resident set size of `pid` in bytes, or `None` when it cannot be read.
pub fn process_rss_bytes(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    sys::process_rss_bytes(pid)
}

/// Lists live (non-zombie) processes.
pub fn list_processes() -> Vec<ProcessInfo> {
    sys::list_processes()
}

/// True when `identity` matches the live process currently holding its pid.
pub fn identity_is_live(identity: &ProcessIdentity) -> bool {
    live_identity(identity.pid).as_ref() == Some(identity)
}

/// Live members of process group `pgid`.
pub fn group_members(pgid: i32) -> Vec<ProcessInfo> {
    if pgid <= 0 {
        return Vec::new();
    }
    list_processes()
        .into_iter()
        .filter(|p| p.pgid == pgid && !p.zombie)
        .collect()
}

/// Live descendants of `root_pid` discovered through the parent chain.
pub fn descendants_of(root_pid: i32) -> Vec<ProcessInfo> {
    if root_pid <= 0 {
        return Vec::new();
    }
    let procs = list_processes();
    let mut result = Vec::new();
    let mut frontier = vec![root_pid];
    let mut seen = vec![root_pid];
    while let Some(parent) = frontier.pop() {
        for p in &procs {
            if p.ppid == parent && !seen.contains(&p.identity.pid) {
                seen.push(p.identity.pid);
                frontier.push(p.identity.pid);
                if !p.zombie {
                    result.push(p.clone());
                }
            }
        }
    }
    result
}

fn add_unique(list: &mut Vec<ProcessIdentity>, identity: ProcessIdentity) {
    if identity.pid <= 0 {
        return;
    }
    if !list.iter().any(|existing| existing.pid == identity.pid) {
        list.push(identity);
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::*;
    use std::mem;
    use std::ptr;

    const PROC_ALL_PIDS: u32 = 1;

    pub fn process_info(pid: i32) -> Option<ProcessInfo> {
        if pid <= 0 {
            return None;
        }
        let mut bsd: libc::proc_bsdinfo = unsafe { mem::zeroed() };
        let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let r = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut bsd as *mut libc::proc_bsdinfo as *mut libc::c_void,
                size,
            )
        };
        if r != size {
            return None;
        }
        let start_time_us = bsd
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(bsd.pbi_start_tvusec);
        Some(ProcessInfo {
            identity: ProcessIdentity {
                pid,
                start_time_us,
            },
            pgid: bsd.pbi_pgid as i32,
            ppid: bsd.pbi_ppid as i32,
            zombie: bsd.pbi_status == libc::SZOMB,
        })
    }

    pub fn process_rss_bytes(pid: i32) -> Option<u64> {
        let mut info: libc::proc_taskinfo = unsafe { mem::zeroed() };
        let size = mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let r = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                &mut info as *mut libc::proc_taskinfo as *mut libc::c_void,
                size,
            )
        };
        if r == size {
            Some(info.pti_resident_size)
        } else {
            None
        }
    }

    pub fn list_processes() -> Vec<ProcessInfo> {
        // First call reports the buffer size needed (in bytes).
        let needed = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, ptr::null_mut(), 0) };
        if needed <= 0 {
            return Vec::new();
        }
        let capacity = (needed as usize) / mem::size_of::<libc::pid_t>() + 64;
        let mut raw = vec![0 as libc::pid_t; capacity];
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_ALL_PIDS,
                0,
                raw.as_mut_ptr() as *mut libc::c_void,
                (capacity * mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if bytes <= 0 {
            return Vec::new();
        }
        let count = ((bytes as usize) / mem::size_of::<libc::pid_t>()).min(capacity);
        let mut out = Vec::with_capacity(count);
        for pid in raw.into_iter().take(count) {
            if pid > 0 {
                if let Some(info) = process_info(pid) {
                    out.push(info);
                }
            }
        }
        out
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::*;
    use std::fs;

    pub fn process_info(pid: i32) -> Option<ProcessInfo> {
        if pid <= 0 {
            return None;
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close_paren = stat.rfind(')')?;
        let rest = stat.get(close_paren + 2..)?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // After ") ": [0]=state, [1]=ppid, [2]=pgrp, ..., [19]=starttime (field 22)
        let state = *fields.first()?;
        let ppid: i32 = fields.get(1)?.parse().ok()?;
        let pgrp: i32 = fields.get(2)?.parse().ok()?;
        let starttime: u64 = fields.get(19)?.parse().ok()?;
        Some(ProcessInfo {
            identity: ProcessIdentity {
                pid,
                start_time_us: starttime,
            },
            pgid: pgrp,
            ppid,
            zombie: state == "Z" || state == "X",
        })
    }

    pub fn process_rss_bytes(pid: i32) -> Option<u64> {
        let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return None;
        }
        Some(resident_pages.saturating_mul(page_size as u64))
    }

    pub fn list_processes() -> Vec<ProcessInfo> {
        let mut out = Vec::new();
        let Ok(dir) = fs::read_dir("/proc") else {
            return out;
        };
        for entry in dir.flatten() {
            if let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() {
                if let Some(info) = process_info(pid) {
                    out.push(info);
                }
            }
        }
        out
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod sys {
    use super::*;

    pub fn process_info(_pid: i32) -> Option<ProcessInfo> {
        None
    }

    pub fn process_rss_bytes(_pid: i32) -> Option<u64> {
        None
    }

    pub fn list_processes() -> Vec<ProcessInfo> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioMode {
    Null,
    Inherit,
    Piped,
}

impl StdioMode {
    fn to_stdio(self) -> Stdio {
        match self {
            StdioMode::Null => Stdio::null(),
            StdioMode::Inherit => Stdio::inherit(),
            StdioMode::Piped => Stdio::piped(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub envs: Vec<(OsString, OsString)>,
    /// Default is `/dev/null`; policy workers use `Piped`.
    pub stdin: StdioMode,
    pub stdout: StdioMode,
    pub stderr: StdioMode,
}

impl SpawnSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        SpawnSpec {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            envs: Vec::new(),
            stdin: StdioMode::Null,
            stdout: StdioMode::Null,
            stderr: StdioMode::Null,
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    pub fn stdin(mut self, mode: StdioMode) -> Self {
        self.stdin = mode;
        self
    }

    pub fn stdout(mut self, mode: StdioMode) -> Self {
        self.stdout = mode;
        self
    }

    pub fn stderr(mut self, mode: StdioMode) -> Self {
        self.stderr = mode;
        self
    }
}

/// Result of a scoped cancellation. `remaining` lists owned, identity-verified
/// processes that were still alive after the bounded escalation wait; a
/// non-empty `remaining` is an unconfirmed cleanup and must be surfaced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CleanupReport {
    pub root: ProcessIdentity,
    pub group_signal_used: bool,
    pub signaled_graceful: Vec<ProcessIdentity>,
    pub escalated: Vec<ProcessIdentity>,
    pub remaining: Vec<ProcessIdentity>,
    pub exit_status: Option<ExitInfo>,
    /// True when the root pid now belongs to a different process (PID reuse).
    /// No signal was sent to that process.
    pub identity_mismatch: bool,
    /// True when no signal was needed / the owned process was already cleaned.
    pub already_cleaned: bool,
    pub notes: Vec<String>,
}

impl CleanupReport {
    pub fn unconfirmed(&self) -> bool {
        !self.remaining.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootState {
    /// Live and matches the recorded identity.
    OursAlive,
    /// Zombie or gone; identity not reused by another process.
    Gone,
    /// The pid now belongs to a different process.
    Reused,
}

fn root_state(root: &ProcessIdentity) -> RootState {
    match process_info(root.pid) {
        None => RootState::Gone,
        Some(info) if info.identity == *root => {
            if info.zombie {
                RootState::Gone
            } else {
                RootState::OursAlive
            }
        }
        Some(_) => RootState::Reused,
    }
}

/// Group signalling is allowed only while the process-group leader slot is
/// either still our root or empty. If the pid was reused by an unrelated
/// process, a group signal could hit a new unrelated group.
fn group_signal_allowed(root: &ProcessIdentity, pgid: i32) -> (bool, bool) {
    if pgid <= 0 || pgid != root.pid {
        return (false, false);
    }
    match process_info(pgid) {
        None => (true, false),
        Some(info) if info.identity == *root => (true, false),
        Some(_) => (false, true),
    }
}

fn errno_of_last() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn send_signal_pid(pid: i32, signal: i32) -> i32 {
    if pid <= 0 {
        return libc::EINVAL;
    }
    let r = unsafe { libc::kill(pid, signal) };
    if r == 0 {
        0
    } else {
        errno_of_last()
    }
}

fn send_signal_group(pgid: i32, signal: i32) -> i32 {
    if pgid <= 0 {
        return libc::EINVAL;
    }
    let r = unsafe { libc::kill(-pgid, signal) };
    if r == 0 {
        0
    } else {
        errno_of_last()
    }
}

fn scan_and_track(root: &ProcessIdentity, pgid: i32, tracked: &mut Vec<ProcessIdentity>) {
    let state = root_state(root);
    let (group_ok, _) = group_signal_allowed(root, pgid);
    if group_ok {
        for member in group_members(pgid) {
            if member.identity != *root {
                add_unique(tracked, member.identity);
            }
        }
    }
    // Parent-chain discovery is only valid while the root pid is still ours.
    if state == RootState::OursAlive {
        for child in descendants_of(root.pid) {
            if child.identity != *root {
                add_unique(tracked, child.identity);
            }
        }
    }
    tracked.retain(|identity| identity_is_live(identity));
}

/// Signals every owned, identity-verified process. Group members are covered
/// by one group signal when allowed; escaped descendants and the root (when
/// not group-signalled) are signalled individually after re-verifying identity.
fn signal_phase(
    root: &ProcessIdentity,
    pgid: i32,
    tracked: &mut Vec<ProcessIdentity>,
    signal: i32,
    notes: &mut Vec<String>,
) -> (Vec<ProcessIdentity>, bool) {
    let mut signaled: Vec<ProcessIdentity> = Vec::new();
    let state = root_state(root);
    let (group_ok, root_reused) = group_signal_allowed(root, pgid);
    if root_reused {
        notes.push(
            "root pid was reused by a different process; group signal skipped".to_string(),
        );
    }
    scan_and_track(root, pgid, tracked);

    let mut group_used = false;
    if group_ok {
        let members = group_members(pgid);
        let errno = send_signal_group(pgid, signal);
        if errno == 0 {
            group_used = true;
            for member in members {
                add_unique(&mut signaled, member.identity);
            }
        } else if errno != libc::ESRCH {
            notes.push(format!("group signal errno {errno}"));
        }
    }

    // Root itself, when not covered by a group signal.
    if state == RootState::OursAlive && !group_ok && identity_is_live(root) {
        let errno = send_signal_pid(root.pid, signal);
        if errno == 0 {
            add_unique(&mut signaled, root.clone());
        } else if errno != libc::ESRCH {
            notes.push(format!("signal pid {} errno {errno}", root.pid));
        }
    }

    // Tracked descendants not covered by the group signal.
    let candidates: Vec<ProcessIdentity> = tracked.clone();
    for identity in candidates {
        let Some(info) = live_identity(identity.pid) else {
            continue;
        };
        if info != identity {
            continue; // pid reused; never signal
        }
        if group_ok && group_members(pgid).iter().any(|m| m.identity == identity) {
            continue; // already covered by the group signal
        }
        let errno = send_signal_pid(identity.pid, signal);
        if errno == 0 {
            add_unique(&mut signaled, identity);
        } else if errno != libc::ESRCH {
            notes.push(format!("signal pid {} errno {errno}", identity.pid));
        }
    }

    (signaled, group_used)
}

fn collect_remaining(
    root: &ProcessIdentity,
    pgid: i32,
    tracked: &[ProcessIdentity],
) -> Vec<ProcessIdentity> {
    let mut remaining = Vec::new();
    if identity_is_live(root) {
        add_unique(&mut remaining, root.clone());
    }
    for identity in tracked {
        if identity_is_live(identity) {
            add_unique(&mut remaining, identity.clone());
        }
    }
    let (group_ok, _) = group_signal_allowed(root, pgid);
    if group_ok {
        for member in group_members(pgid) {
            if member.identity != *root {
                add_unique(&mut remaining, member.identity);
            }
        }
    }
    remaining
}

fn poll_until_gone(
    root: &ProcessIdentity,
    pgid: i32,
    tracked: &mut Vec<ProcessIdentity>,
    child: &mut Option<&mut Child>,
    exit_status: &mut Option<ExitInfo>,
    timeout: Duration,
) -> Vec<ProcessIdentity> {
    let deadline = Instant::now() + timeout;
    loop {
        if exit_status.is_none() {
            if let Some(c) = child.as_mut() {
                match c.try_wait() {
                    Ok(Some(status)) => *exit_status = Some(exit_info(status)),
                    Ok(None) => {}
                    Err(_) => {}
                }
            }
        }
        tracked.retain(|identity| identity_is_live(identity));
        let remaining = collect_remaining(root, pgid, tracked);
        if remaining.is_empty() {
            // A zombie counts as gone for liveness, but we still own the Child
            // handle and must reap it before reporting exit status.
            if exit_status.is_none() {
                if let Some(c) = child.as_mut() {
                    if let Ok(Some(status)) = c.try_wait() {
                        *exit_status = Some(exit_info(status));
                    }
                }
            }
            if exit_status.is_some() || child.is_none() {
                return remaining;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return remaining;
        }
        let step = Duration::from_millis(10).min(deadline - now);
        std::thread::sleep(step);
    }
}

#[allow(clippy::too_many_arguments)]
fn cancel_impl(
    root: &ProcessIdentity,
    pgid: i32,
    mut child: Option<&mut Child>,
    exit_status: &mut Option<ExitInfo>,
    tracked: &mut Vec<ProcessIdentity>,
    graceful: Duration,
    kill_wait: Duration,
) -> CleanupReport {
    let mut notes = Vec::new();
    let mut group_signal_used = false;
    let mut identity_mismatch = false;

    // Reap an already-finished root first.
    if exit_status.is_none() {
        if let Some(c) = child.as_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                *exit_status = Some(exit_info(status));
            }
        }
    }

    let initial_state = root_state(root);
    if initial_state == RootState::Reused {
        identity_mismatch = true;
    }

    // Already nothing left to do?
    if initial_state == RootState::Gone {
        let mut scratch: Vec<ProcessIdentity> = tracked.clone();
        let (group_ok, _) = group_signal_allowed(root, pgid);
        if !group_ok {
            scratch.retain(|id| identity_is_live(id));
        }
        let remaining = collect_remaining(root, pgid, &scratch);
        if remaining.is_empty() {
            return CleanupReport {
                root: root.clone(),
                group_signal_used: false,
                signaled_graceful: Vec::new(),
                escalated: Vec::new(),
                remaining: Vec::new(),
                exit_status: exit_status.clone(),
                identity_mismatch,
                already_cleaned: true,
                notes,
            };
        }
    }

    // Phase 1: graceful.
    let (signaled, group_used) = signal_phase(
        root,
        pgid,
        tracked,
        libc::SIGTERM,
        &mut notes,
    );
    if group_used {
        group_signal_used = true;
    }
    let mut remaining = poll_until_gone(
        root,
        pgid,
        tracked,
        &mut child,
        exit_status,
        graceful,
    );

    // Phase 2: bounded escalation.
    let mut escalated = Vec::new();
    if !remaining.is_empty() {
        let (killed, group_used_kill) =
            signal_phase(root, pgid, tracked, libc::SIGKILL, &mut notes);
        if group_used_kill {
            group_signal_used = true;
        }
        escalated = killed;
        remaining = poll_until_gone(
            root,
            pgid,
            tracked,
            &mut child,
            exit_status,
            kill_wait,
        );
    }

    if !remaining.is_empty() {
        notes.push(format!(
            "unconfirmed cleanup: {} owned process(es) still alive after escalation",
            remaining.len()
        ));
    }
    if identity_mismatch {
        notes.push("root pid no longer matches recorded start identity".to_string());
    }

    CleanupReport {
        root: root.clone(),
        group_signal_used,
        signaled_graceful: signaled,
        escalated,
        remaining,
        exit_status: exit_status.clone(),
        identity_mismatch,
        already_cleaned: false,
        notes,
    }
}

/// Cancels owned processes given only persisted identities (recovery path).
/// Only processes whose live start identity matches `root` are signalled.
pub fn terminate_owned(
    root: &ProcessIdentity,
    pgid: i32,
    graceful: Duration,
    kill_wait: Duration,
) -> CleanupReport {
    let mut exit_status = None;
    let mut tracked = Vec::new();
    cancel_impl(
        root,
        pgid,
        None,
        &mut exit_status,
        &mut tracked,
        graceful,
        kill_wait,
    )
}

/// A spawned child owned by the supervisor.
pub struct OwnedProcess {
    identity: ProcessIdentity,
    pgid: i32,
    child: Option<Child>,
    exit_status: Option<ExitInfo>,
    tracked: Vec<ProcessIdentity>,
    cleaned: bool,
}

impl OwnedProcess {
    /// Spawns `program` with `args` directly (never through a shell), in its
    /// own process group, and captures its start identity.
    pub fn spawn(spec: &SpawnSpec) -> io::Result<OwnedProcess> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &spec.envs {
            command.env(key, value);
        }
        command
            .stdin(spec.stdin.to_stdio())
            .stdout(spec.stdout.to_stdio())
            .stderr(spec.stderr.to_stdio());
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        let pid = child.id() as i32;
        let info = match process_info(pid) {
            Some(info) => info,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other(
                    "spawned child disappeared before its start identity was captured",
                ));
            }
        };
        Ok(OwnedProcess {
            identity: info.identity,
            pgid: if info.pgid > 0 { info.pgid } else { pid },
            child: Some(child),
            exit_status: None,
            tracked: Vec::new(),
            cleaned: false,
        })
    }

    pub fn identity(&self) -> &ProcessIdentity {
        &self.identity
    }

    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    pub fn pid(&self) -> i32 {
        self.identity.pid
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut().and_then(|c| c.stdin.take())
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut().and_then(|c| c.stdout.take())
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut().and_then(|c| c.stderr.take())
    }

    pub fn exit_status(&self) -> Option<&ExitInfo> {
        self.exit_status.as_ref()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitInfo>> {
        if self.exit_status.is_some() {
            return Ok(self.exit_status.clone());
        }
        if let Some(child) = self.child.as_mut() {
            if let Some(status) = child.try_wait()? {
                let info = exit_info(status);
                self.exit_status = Some(info.clone());
                return Ok(Some(info));
            }
        }
        Ok(None)
    }

    /// Waits for the root process to exit (does not wait for descendants).
    pub fn wait(&mut self) -> io::Result<ExitInfo> {
        if let Some(info) = &self.exit_status {
            return Ok(info.clone());
        }
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("child handle already reaped"))?;
        let status = child.wait()?;
        let info = exit_info(status);
        self.exit_status = Some(info.clone());
        Ok(info)
    }

    /// Scans and remembers descendants (process group plus parent chain).
    pub fn refresh_descendants(&mut self) -> Vec<ProcessIdentity> {
        scan_and_track(&self.identity, self.pgid, &mut self.tracked);
        self.tracked.clone()
    }

    /// Descendant identities remembered so far.
    pub fn descendants(&self) -> Vec<ProcessIdentity> {
        self.tracked.clone()
    }

    /// Gracefully cancels the owned tree, escalating after `graceful`.
    pub fn cancel(&mut self, graceful: Duration) -> CleanupReport {
        self.cancel_with(graceful, Duration::from_secs(2))
    }

    pub fn cancel_with(&mut self, graceful: Duration, kill_wait: Duration) -> CleanupReport {
        if self.cleaned {
            return CleanupReport {
                root: self.identity.clone(),
                group_signal_used: false,
                signaled_graceful: Vec::new(),
                escalated: Vec::new(),
                remaining: Vec::new(),
                exit_status: self.exit_status.clone(),
                identity_mismatch: false,
                already_cleaned: true,
                notes: vec!["process tree was already cleaned".to_string()],
            };
        }
        let report = {
            let child_opt = self.child.as_mut();
            cancel_impl(
                &self.identity,
                self.pgid,
                child_opt,
                &mut self.exit_status,
                &mut self.tracked,
                graceful,
                kill_wait,
            )
        };
        if self.exit_status.is_some() {
            self.child = None;
        }
        if report.remaining.is_empty() && !report.identity_mismatch {
            self.cleaned = true;
        }
        if self.exit_status.is_some() {
            self.child = None;
        }
        report
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = self.cancel_with(Duration::from_millis(20), Duration::from_millis(250));
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.try_wait();
        }
    }
}

impl fmt::Debug for OwnedProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedProcess")
            .field("identity", &self.identity)
            .field("pgid", &self.pgid)
            .field("exit_status", &self.exit_status)
            .field("tracked", &self.tracked)
            .field("cleaned", &self.cleaned)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_encoding_roundtrips_and_rejects_garbage() {
        let id = ProcessIdentity::new(4321, 987654321);
        let encoded = id.encode();
        assert_eq!(encoded, "v1:4321:987654321");
        assert_eq!(ProcessIdentity::decode(&encoded), Some(id));
        assert_eq!(ProcessIdentity::decode("v2:1:2"), None);
        assert_eq!(ProcessIdentity::decode("v1:abc:2"), None);
        assert_eq!(ProcessIdentity::decode("v1:0:2"), None);
        assert_eq!(ProcessIdentity::decode("v1:5:6:7"), None);
    }

    #[test]
    fn process_info_reports_own_process_and_pgid() {
        let pid = std::process::id() as i32;
        let info = process_info(pid).expect("own process info");
        assert_eq!(info.identity.pid, pid);
        assert!(!info.zombie);
        assert!(info.pgid > 0);
        assert!(info.identity.start_time_us > 0);
        // Identity is stable across probes.
        assert_eq!(live_identity(pid), Some(info.identity.clone()));
        // Listing finds our own pid.
        assert!(list_processes().iter().any(|p| p.pid() == pid));
    }

    #[test]
    fn rss_is_readable_for_own_process() {
        let rss = process_rss_bytes(std::process::id() as i32).expect("own rss");
        assert!(rss > 0, "resident size should be positive");
        assert!(process_rss_bytes(-1).is_none());
        assert!(process_rss_bytes(0).is_none());
    }

    #[test]
    fn group_members_rejects_invalid_pgid() {
        assert!(group_members(0).is_empty());
        assert!(group_members(-1).is_empty());
    }

    impl ProcessInfo {
        fn pid(&self) -> i32 {
            self.identity.pid
        }
    }
}
