//! `hope-coordinator` binary: per-user singleton startup, recovery, governor
//! and telemetry wiring, IPC server accept loop, idle shutdown.

use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use hope_coordinator::config::{
    capacity_inputs_from_telemetry, governor_config_from, parse_args, CliAction, USAGE,
};
use hope_coordinator::core::{CancelSettings, Core, CoreOptions};
use hope_coordinator::engine::{Engine, EngineOptions};
use hope_coordinator::{signals, LockError, SingletonLock};
use hope_governor::Governor;
use hope_ipc::protocol::MAX_REQUEST_ID_BYTES;
use hope_ipc::{Handler, Server, ServerConfig, MAX_FRAME_BYTES};
use hope_state::recovery::{recover, RecoveryOptions};
use hope_state::{Journal, DEFAULT_RETENTION_MS};
use hope_telemetry::now_ms;

fn log(message: impl AsRef<str>) {
    eprintln!("hope-coordinator: {}", message.as_ref());
}

fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (action, cli) = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("hope-coordinator: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match action {
        CliAction::Help => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        CliAction::Version => {
            println!("hope-coordinator {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        CliAction::Run => {}
    }
    let cli = cli.expect("run action carries config");
    let config = match cli.resolve() {
        Ok(config) => config,
        Err(e) => {
            log(format!(
                "cannot prepare private state directory: {e}"
            ));
            return ExitCode::from(1);
        }
    };

    // Per-user singleton via OS file lock in the private run directory.
    let _lock = match SingletonLock::try_acquire(&config.lock_path) {
        Ok(lock) => lock,
        Err(LockError::AlreadyRunning { pid, path }) => {
            let pid_text = pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            eprintln!(
                "HOPE_COORDINATOR_ALREADY_RUNNING: coordinator already running (pid {pid_text}) at {}; lock {} is held",
                config.socket_path.display(),
                path.display()
            );
            return ExitCode::from(3);
        }
        Err(LockError::Io(e)) => {
            log(format!(
                "cannot acquire singleton lock {}: {e}",
                config.lock_path.display()
            ));
            return ExitCode::from(1);
        }
    };

    // We hold the singleton lock, so any existing socket file is stale. Only
    // remove real sockets; never unlink a symlink or regular file.
    match fs::symlink_metadata(&config.socket_path) {
        Ok(meta) => {
            if meta.file_type().is_socket() {
                if let Err(e) = fs::remove_file(&config.socket_path) {
                    log(format!(
                        "cannot remove stale socket {}: {e}",
                        config.socket_path.display()
                    ));
                    return ExitCode::from(1);
                }
                log(format!(
                    "removed stale socket {}",
                    config.socket_path.display()
                ));
            } else {
                eprintln!(
                    "hope-coordinator: refusing to replace non-socket path {}; remove it manually",
                    config.socket_path.display()
                );
                return ExitCode::from(1);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            log(format!(
                "cannot inspect socket path {}: {e}",
                config.socket_path.display()
            ));
            return ExitCode::from(1);
        }
    }

    if let Err(e) = signals::install() {
        log(format!("cannot install signal handlers: {e}"));
        return ExitCode::from(1);
    }

    let journal = match Journal::open(&config.journal_path) {
        Ok(journal) => Arc::new(journal),
        Err(e) => {
            log(format!(
                "cannot open journal {}: {e}",
                config.journal_path.display()
            ));
            return ExitCode::from(1);
        }
    };

    let startup_now = now_ms();
    let recovery_options = RecoveryOptions {
        terminate_verified: true,
        graceful: config.cancel_grace,
        kill_wait: config.cancel_kill_wait,
    };
    match recover(&journal, startup_now, &recovery_options) {
        Ok(report) => {
            log(format!(
                "recovery: {} session(s) interrupted, {} reservation(s) released, {} process row(s) reconciled, {} event(s) appended",
                report.sessions_interrupted.len(),
                report.reservations_released.len(),
                report.processes.len(),
                report.events_appended
            ));
            if report.unconfirmed_cleanup {
                for process in &report.processes {
                    if !process.confirmed {
                        eprintln!(
                            "hope-coordinator: WARNING unconfirmed cleanup session={} pid={} outcome={} detail={}",
                            process.session_id,
                            process.pid,
                            process.outcome,
                            process.detail.as_deref().unwrap_or("none")
                        );
                    }
                }
            }
        }
        Err(e) => {
            log(format!("recovery failed: {e}"));
            return ExitCode::from(1);
        }
    }

    let retention_cutoff = startup_now.saturating_sub(DEFAULT_RETENTION_MS);
    if let Ok(pruned) = journal.prune_events(retention_cutoff) {
        if pruned > 0 {
            log(format!("pruned {pruned} event(s) older than 30 days"));
        }
    }

    let cache = if config.cache_max_bytes > 0 {
        match hope_cache::Cache::open(&config.cache_dir, Arc::clone(&journal), config.cache_max_bytes) {
            Ok(cache) => {
                match cache.recover_staging() {
                    Ok(recovery) => log(format!(
                        "cache enabled at {} (max {} MiB, recovery: {} staging, {} metadata)",
                        config.cache_dir.display(),
                        config.cache_max_bytes / (1024 * 1024),
                        recovery.staging_files_removed,
                        recovery.missing_objects_removed
                    )),
                    Err(e) => log(format!("cache recovery warning: {e}")),
                }
                Some(Arc::new(cache))
            }
            Err(e) => {
                log(format!("cannot open cache {}: {e}", config.cache_dir.display()));
                return ExitCode::from(1);
            }
        }
    } else {
        log("cache disabled (--cache-max-mb 0)");
        None
    };

    let telemetry_snapshot = hope_telemetry::sample(&config.state_dir);
    let governor_config = governor_config_from(&config);
    let capacity_inputs = capacity_inputs_from_telemetry(&telemetry_snapshot);
    let governor = Arc::new(Governor::new(governor_config, capacity_inputs));

    let core = Arc::new(Core::new(
        Arc::clone(&journal),
        Arc::clone(&governor),
        Some(telemetry_snapshot),
        CoreOptions {
            coordinator_pid: std::process::id(),
            started_at_ms: startup_now,
            cancel: CancelSettings {
                graceful: config.cancel_grace,
                kill_wait: config.cancel_kill_wait,
            },
            event_bus_capacity: config.event_bus_capacity,
            toolchain: config.toolchain_overrides(),
            verification_timeout: config.verification_timeout,
            log_max_lines: config.log_max_lines,
            log_max_bytes: config.log_max_bytes,
            log_secrets: Vec::new(),
            cache: cache.clone(),
            gradle_tuning: config.gradle_tuning.clone(),
        },
    ));

    let activity_hook = {
        let core = Arc::clone(&core);
        Arc::new(move || core.touch_activity(now_ms()))
    };
    let server_config = ServerConfig {
        max_frame_bytes: MAX_FRAME_BYTES,
        max_connections: 64,
        idempotency_capacity: 256,
        partial_frame_timeout: config.partial_frame_timeout,
        write_timeout: config.write_timeout,
        handshake_required: true,
        activity_hook: Some(activity_hook),
    };
    let handler: Arc<dyn Handler> = Arc::clone(&core) as Arc<dyn Handler>;
    let server = match Server::bind(&config.socket_path, server_config, handler) {
        Ok(server) => server,
        Err(e) => {
            log(format!(
                "cannot bind socket {}: {e}",
                config.socket_path.display()
            ));
            return ExitCode::from(1);
        }
    };
    log(format!(
        "listening on {} (pid {}, max_request_id {} bytes, idle grace {} ms)",
        config.socket_path.display(),
        std::process::id(),
        MAX_REQUEST_ID_BYTES,
        config.idle_grace.as_millis()
    ));
    if let Some(worker) = &config.policy_worker {
        log(format!(
            "policy worker configured: {} (fallback_on_failure={}, timeout {} ms, max retries {})",
            worker.display(),
            config.policy_fallback_on_worker_failure,
            config.policy_timeout.as_millis(),
            config.policy_max_retries
        ));
    } else {
        log("policy engine: rust-fallback (conservative priority-order admission)");
    }

    let engine = Engine::start(
        Arc::clone(&core),
        EngineOptions {
            policy_worker: config.policy_worker.clone(),
            fallback_on_worker_failure: config.policy_fallback_on_worker_failure,
            policy_timeout: config.policy_timeout,
            policy_max_retries: config.policy_max_retries,
            policy_retry_backoff: Duration::from_millis(200),
            poll_interval: Duration::from_millis(25),
            critical_autocancel_grace: config.critical_autocancel_grace,
        },
    );

    if !config.telemetry_interval.is_zero() {
        let sampler_core = Arc::clone(&core);
        let state_dir = config.state_dir.clone();
        let interval = config.telemetry_interval;
        std::thread::spawn(move || loop {
            std::thread::sleep(interval);
            if signals::shutdown_requested() {
                break;
            }
            let snapshot = hope_telemetry::sample(&state_dir);
            if let Err(e) = sampler_core.record_telemetry(snapshot) {
                eprintln!("hope-coordinator: telemetry sample failed: {e}");
            }
        });
    }

    let idle_grace_ms = config.idle_grace.as_millis() as u64;
    let poll_ms = (idle_grace_ms / 4).clamp(10, 100);
    loop {
        if signals::shutdown_requested() {
            log("shutdown signal received");
            break;
        }
        let now = now_ms();
        if core.idle_expired(now, idle_grace_ms) {
            log(format!(
                "idle grace ({idle_grace_ms} ms) elapsed with no active sessions; shutting down"
            ));
            break;
        }
        match server.accept_ready() {
            Ok(accepted) => {
                if accepted > 0 {
                    core.touch_activity(now_ms());
                }
            }
            Err(e) => log(format!("accept error: {e}")),
        }
        std::thread::sleep(Duration::from_millis(poll_ms));
    }

    // Shutdown: stop scheduling, cancel active builds with a bounded wait,
    // close the socket and release the lock (drops below).
    engine.shutdown();
    server.remove_socket();
    drop(server);
    drop(engine);
    drop(core);
    drop(governor);
    drop(journal);
    drop(_lock);
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    run()
}
