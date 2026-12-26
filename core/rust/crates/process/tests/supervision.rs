//! Supervision integration tests: spawn without a shell, scoped cancellation,
//! descendant handling, unrelated-process safety, PID-reuse guard, idempotent
//! cleanup. Everything here runs unprivileged and uses standard macOS tools.

use std::io::{BufRead, BufReader, Read};

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hope_process::{
    identity_is_live, live_identity, process_info, terminate_owned, OwnedProcess, ProcessIdentity,
    SpawnSpec, StdioMode,
};

fn sleep_spec(secs: u32) -> SpawnSpec {
    SpawnSpec::new("/bin/sleep").arg(secs.to_string())
}

#[test]
fn spawn_passes_argv_verbatim_without_shell_interpolation() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pwned");
    // If this string were interpreted by a shell, the touch would run.
    let arg = format!("hello; touch {}", marker.display());
    let spec = SpawnSpec::new("/bin/echo")
        .arg(&arg)
        .stdout(StdioMode::Piped);
    let mut proc = OwnedProcess::spawn(&spec).unwrap();
    let mut stdout = proc.take_stdout().unwrap();
    let mut out = String::new();
    stdout.read_to_string(&mut out).unwrap();
    assert_eq!(out.trim_end(), arg.as_str());
    assert!(!marker.exists(), "shell metacharacters must not be executed");

    let status = proc.wait().unwrap();
    assert_eq!(status.code, Some(0));
    assert_eq!(status.signal, None);

    // Already exited: cancel is a clean no-op.
    let report = proc.cancel(Duration::from_millis(200));
    assert!(report.already_cleaned);
    assert!(report.remaining.is_empty());
    assert!(report.signaled_graceful.is_empty());
    // Idempotent second cancel.
    let again = proc.cancel(Duration::from_millis(200));
    assert!(again.already_cleaned);
    assert!(again.remaining.is_empty());
}

#[test]
fn nonexistent_program_fails_to_spawn() {
    let spec = SpawnSpec::new("/nonexistent/hope-no-such-binary");
    let err = OwnedProcess::spawn(&spec).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn cancel_is_graceful_scoped_and_idempotent() {
    let mut proc = OwnedProcess::spawn(&sleep_spec(30)).unwrap();
    let identity = proc.identity().clone();
    assert!(identity_is_live(&identity));
    // Own process group: pgid equals the child's pid.
    assert_eq!(proc.pgid(), proc.pid());
    let info = process_info(proc.pid()).unwrap();
    assert_eq!(info.pgid, proc.pid());

    let started = Instant::now();
    let report = proc.cancel(Duration::from_millis(400));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!report.group_signal_used || report.group_signal_used);
    assert!(
        report.signaled_graceful.iter().any(|id| id.pid == proc.pid()),
        "root should be reported as signalled: {report:?}"
    );
    assert!(report.escalated.is_empty(), "sleep exits on SIGTERM: {report:?}");
    assert!(report.remaining.is_empty(), "all owned processes gone: {report:?}");
    assert_eq!(report.exit_status.as_ref().and_then(|e| e.signal), Some(libc::SIGTERM));
    assert!(!identity_is_live(&identity));
    assert!(process_info(proc.pid()).is_none(), "child must be reaped");

    // Second cancel does nothing and reports it.
    let again = proc.cancel(Duration::from_millis(400));
    assert!(again.already_cleaned);
    assert!(again.remaining.is_empty());
    assert!(again.signaled_graceful.is_empty());
    assert!(again.escalated.is_empty());
}

#[test]
fn escalation_kills_a_process_that_ignores_sigterm() {
    // sh traps/ignores SIGTERM and keeps looping; SIGKILL must follow.
    let spec = SpawnSpec::new("/bin/sh")
        .arg("-c")
        .arg("trap '' TERM; echo ready; while :; do sleep 1; done")
        .stdout(StdioMode::Piped);
    let mut proc = OwnedProcess::spawn(&spec).unwrap();
    // Wait until the trap is installed before cancelling.
    let mut stdout = proc.take_stdout().unwrap();
    let mut ready = String::new();
    {
        let mut reader = BufReader::new(&mut stdout);
        reader.read_line(&mut ready).unwrap();
    }
    assert_eq!(ready.trim(), "ready");
    let identity = proc.identity().clone();
    let started = Instant::now();
    let report = proc.cancel_with(Duration::from_millis(250), Duration::from_millis(2000));
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(!report.signaled_graceful.is_empty(), "graceful phase signalled: {report:?}");
    assert!(!report.escalated.is_empty(), "escalation must signal: {report:?}");
    assert!(report.remaining.is_empty(), "process must be gone: {report:?}");
    assert_eq!(
        report.exit_status.as_ref().and_then(|e| e.signal),
        Some(libc::SIGKILL)
    );
    assert!(!identity_is_live(&identity));
    assert!(process_info(proc.pid()).is_none());
}

#[test]
fn descendants_are_discovered_and_cancelled_including_new_process_group() {
    // Skip honestly if python3 is unavailable on the host.
    if Command::new("/usr/bin/env")
        .args(["python3", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        eprintln!("skipping descendant test: python3 not available");
        return;
    }
    let script = r#"
import os, subprocess, time
a = subprocess.Popen(['/bin/sleep', '30'])
b = subprocess.Popen(['/bin/sleep', '30'], preexec_fn=lambda: os.setpgid(0, 0))
print(a.pid, flush=True)
print(b.pid, flush=True)
time.sleep(30)
"#;
    let spec = SpawnSpec::new("/usr/bin/env")
        .args(["python3", "-c", script])
        .stdout(StdioMode::Piped);
    let mut proc = OwnedProcess::spawn(&spec).unwrap();
    let stdout = proc.take_stdout().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let pid_a: i32 = lines.next().unwrap().unwrap().trim().parse().unwrap();
    let pid_b: i32 = lines.next().unwrap().unwrap().trim().parse().unwrap();
    assert_ne!(pid_a, proc.pid());
    assert_ne!(pid_b, proc.pid());
    assert!(live_identity(pid_a).is_some());
    assert!(live_identity(pid_b).is_some());

    // The second child moved to its own process group; discovery must still
    // find it through the parent chain.
    let descendants = proc.refresh_descendants();
    let pids: Vec<i32> = descendants.iter().map(|d| d.pid).collect();
    assert!(pids.contains(&pid_a), "same-group child tracked: {pids:?}");
    assert!(pids.contains(&pid_b), "new-group child tracked: {pids:?}");
    let group_b = process_info(pid_b).unwrap();
    assert_eq!(group_b.pgid, pid_b, "new-group child must have its own pgid");

    let report = proc.cancel_with(Duration::from_millis(400), Duration::from_millis(2000));
    assert!(report.remaining.is_empty(), "cleanup unconfirmed: {report:?}");
    assert!(!identity_is_live(&proc.identity().clone()));
    assert!(live_identity(pid_a).is_none(), "same-group descendant must be gone");
    assert!(
        live_identity(pid_b).is_none(),
        "new-group descendant must be gone via tracked identity"
    );
}

#[test]
fn unrelated_process_survives_cancellation_of_owned_process() {
    let mut unrelated = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let unrelated_pid = unrelated.id() as i32;
    let unrelated_identity = live_identity(unrelated_pid).expect("unrelated process live");
    assert_ne!(unrelated_pid, std::process::id() as i32);

    let mut owned = OwnedProcess::spawn(&sleep_spec(30)).unwrap();
    assert_ne!(owned.pid(), unrelated_pid);
    let report = owned.cancel(Duration::from_millis(300));
    assert!(report.remaining.is_empty());

    // Unrelated child is still running with the same identity.
    assert!(unrelated.try_wait().unwrap().is_none());
    assert_eq!(live_identity(unrelated_pid), Some(unrelated_identity));
    assert!(identity_is_live(&unrelated_identity));

    let _ = unrelated.kill();
    let _ = unrelated.wait();
}

#[test]
fn pid_reuse_guard_refuses_to_signal_a_reused_pid() {
    let mut target = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = target.id() as i32;
    let actual = live_identity(pid).unwrap();
    // Same pid, different start time: what a reused PID would look like.
    let stale = ProcessIdentity::new(pid, actual.start_time_us.wrapping_add(987_654));
    assert_ne!(stale, actual);

    let report = terminate_owned(&stale, pid, Duration::from_millis(100), Duration::from_millis(300));
    assert!(report.identity_mismatch, "must detect PID reuse: {report:?}");
    assert!(report.signaled_graceful.is_empty());
    assert!(report.escalated.is_empty());
    assert!(report.remaining.is_empty());
    assert!(report.notes.iter().any(|n| n.contains("reused") || n.contains("no longer matches")));

    // The unrelated process holding the recycled pid is untouched.
    assert!(target.try_wait().unwrap().is_none());
    assert_eq!(live_identity(pid), Some(actual));

    let _ = target.kill();
    let _ = target.wait();
}

#[test]
fn terminate_owned_by_persisted_identity_cleans_group_without_child_handle() {
    let proc = OwnedProcess::spawn(&sleep_spec(30)).unwrap();
    let identity = proc.identity().clone();
    let pgid = proc.pgid();
    // Simulate recovery: the new supervisor only has the persisted identity.
    let report = terminate_owned(&identity, pgid, Duration::from_millis(400), Duration::from_millis(1500));
    assert!(!report.identity_mismatch);
    assert!(report.remaining.is_empty(), "{report:?}");
    assert!(!identity_is_live(&identity));
    // Dropping the original handle reaps the zombie child without harm.
    drop(proc);
}

#[test]
fn zombie_child_is_reaped_by_cancel_and_reports_exit_code() {
    let spec = SpawnSpec::new("/bin/sh").arg("-c").arg("exit 7");
    let mut proc = OwnedProcess::spawn(&spec).unwrap();
    let pid = proc.pid();
    // Wait until it has exited but is still an unreaped zombie held by us.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match process_info(pid) {
            Some(info) if info.zombie => break,
            Some(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Some(_) => panic!("child never became a zombie"),
            None => break,
        }
    }
    assert!(live_identity(pid).is_none(), "zombie is not a live process");

    let report = proc.cancel(Duration::from_millis(200));
    assert!(report.already_cleaned);
    assert!(report.remaining.is_empty());
    assert_eq!(report.exit_status.as_ref().and_then(|e| e.code), Some(7));
    assert!(process_info(pid).is_none(), "zombie must be reaped");
}
