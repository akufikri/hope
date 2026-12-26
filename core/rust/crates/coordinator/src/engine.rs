//! Execution engine: conservative admission scheduling, build workers,
//! bounded log plumbing, profile sampling, artifact verification and policy
//! worker lifecycle.
//!
//! Scheduling loop (one thread):
//! 1. Ensures the configured policy worker (or Rust fallback) is healthy.
//! 2. Builds priority-sorted candidates for QUEUED sessions, using the
//!    observed profile peak estimate when available and a conservative
//!    unknown-demand estimate otherwise.
//! 3. Obtains proposals from the policy worker or Rust fallback, validates
//!    them, applies them through `Core::apply_policy_proposal` (Rust keeps
//!    final admission authority; stale generations are rejected by the
//!    governor) and spawns one build worker per admitted session.
//!
//! Build worker (one thread per admitted session):
//! RESERVED → RUNNING → spawn Gradle wrapper via `hope-process` → stream
//! bounded logs → wait (poll process + sample RSS + watch cancellation) →
//! post-exit process cleanup → release reservation → VERIFYING → discover and
//! verify artifacts with official tools → SUCCEEDED / FAILED. Interrupted
//! builds transition through CANCELLING and terminate owned process trees
//! with bounded escalation. Every transition/event is journaled.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use hope_adapters::{
    detect_project, discover_artifacts, plan_build, resolve_toolchain, snapshot_outputs, BuildPlan,
    PlanRequest,
};
use hope_artifact::{verify_artifacts, ArtifactKind, VerificationConfig};
use hope_governor::{GovernorSnapshot, PressureState};
use hope_ipc::protocol::codes;
use hope_process::{
    descendants_of, group_members, process_rss_bytes, ExitInfo, OwnedProcess, SpawnSpec, StdioMode,
};
use hope_state::recovery::{outcome, ProcessReconciliation};
use hope_state::{
    encode_group_identity, EventRecord, ListOptions, SessionRecord, SessionState, StateError,
};

use crate::core::{CancelCleanup, Core};
use crate::policy::{
    unknown_build_memory_bytes, validate_proposals, PolicyCandidate, ProposalRejection,
    RustFallbackPolicy, MIN_PROFILE_MEMORY_BYTES,
};
use crate::policy_worker::PolicyWorkerClient;

fn now_ms() -> u64 {
    hope_telemetry::now_ms()
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// Path to a Blood policy worker executable (argv only, no shell).
    pub policy_worker: Option<PathBuf>,
    /// Explicitly allow falling back to the Rust policy after the worker
    /// exhausts its retries. Without this, a failed worker closes admission.
    pub fallback_on_worker_failure: bool,
    pub policy_timeout: Duration,
    /// Number of retries after the first worker failure (attempts = retries + 1).
    pub policy_max_retries: u32,
    pub policy_retry_backoff: Duration,
    pub poll_interval: Duration,
    /// Opt-in Critical-pressure auto-cancel grace; zero disables it. Only
    /// sessions with spec.auto_cancel_on_critical=true and priority=low are
    /// eligible; high/normal and non-opted-in sessions are never cancelled.
    pub critical_autocancel_grace: Duration,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions {
            policy_worker: None,
            fallback_on_worker_failure: false,
            policy_timeout: Duration::from_secs(2),
            policy_max_retries: 3,
            policy_retry_backoff: Duration::from_millis(200),
            poll_interval: Duration::from_millis(25),
            critical_autocancel_grace: Duration::ZERO,
        }
    }
}

pub struct BuildHandle {
    #[allow(dead_code)]
    session_id: String,
    cancel_requested: AtomicBool,
    cancel_reason: Mutex<Option<String>>,
    state: Mutex<BuildHandleState>,
    cv: Condvar,
}

struct BuildHandleState {
    done: bool,
    cleanup: Option<CancelCleanup>,
    #[allow(dead_code)]
    terminal: Option<SessionState>,
}

impl BuildHandle {
    fn new(session_id: &str) -> Arc<BuildHandle> {
        Arc::new(BuildHandle {
            session_id: session_id.to_string(),
            cancel_requested: AtomicBool::new(false),
            cancel_reason: Mutex::new(None),
            state: Mutex::new(BuildHandleState {
                done: false,
                cleanup: None,
                terminal: None,
            }),
            cv: Condvar::new(),
        })
    }

    pub fn request_cancel(&self) {
        self.request_cancel_with_reason("user_cancel");
    }

    pub fn request_cancel_with_reason(&self, reason: &str) {
        {
            let mut slot = self.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(reason.to_string());
            }
        }
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    pub fn cancel_reason(&self) -> String {
        self.cancel_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "user_cancel".to_string())
    }

    pub fn is_cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    fn complete(&self, terminal: SessionState, cleanup: Option<CancelCleanup>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.done = true;
        state.terminal = Some(terminal);
        if cleanup.is_some() {
            state.cleanup = cleanup;
        }
        drop(state);
        self.cv.notify_all();
    }

    /// Waits until the worker marked the build complete; returns false on timeout.
    pub fn wait_done(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.done {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }

    pub fn cleanup(&self) -> Option<CancelCleanup> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cleanup
            .clone()
    }

    /// Sleeps up to `timeout` or until cancellation is requested / build done.
    fn wait_cancel_or(&self, timeout: Duration) -> bool {
        if self.is_cancel_requested() {
            return true;
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.done {
            return true;
        }
        let (state, _) = self
            .cv
            .wait_timeout(state, timeout)
            .unwrap_or_else(|e| e.into_inner());
        self.is_cancel_requested() || state.done
    }
}

struct EngineState {
    shutdown: bool,
    active: HashMap<String, Arc<BuildHandle>>,
}

pub struct Engine {
    core: Arc<Core>,
    options: EngineOptions,
    wake_mutex: Mutex<u64>,
    wake_cv: Condvar,
    state: Mutex<EngineState>,
    scheduler: Mutex<Option<JoinHandle<()>>>,
}

impl Engine {
    /// Starts the scheduler thread and attaches the engine to the core.
    pub fn start(core: Arc<Core>, options: EngineOptions) -> Arc<Engine> {
        let engine = Arc::new(Engine {
            core: Arc::clone(&core),
            options: options.clone(),
            wake_mutex: Mutex::new(0),
            wake_cv: Condvar::new(),
            state: Mutex::new(EngineState {
                shutdown: false,
                active: HashMap::new(),
            }),
            scheduler: Mutex::new(None),
        });
        core.attach_engine(&engine);
        let weak = Arc::downgrade(&engine);
        let core_thread = Arc::clone(&core);
        let handle = thread::Builder::new()
            .name("hope-scheduler".to_string())
            .spawn(move || scheduler_loop(weak, core_thread, options))
            .expect("spawn scheduler thread");
        *engine
            .scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handle);
        engine.wake();
        engine
    }

    pub fn options(&self) -> &EngineOptions {
        &self.options
    }

    pub fn wake(&self) {
        let mut generation = self.wake_mutex.lock().unwrap_or_else(|e| e.into_inner());
        *generation = generation.wrapping_add(1);
        self.wake_cv.notify_all();
    }

    fn wait_wake(&self, timeout: Duration) {
        let generation = self.wake_mutex.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.wake_cv.wait_timeout(generation, timeout);
    }

    fn is_shutdown(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown
    }

    pub fn active_build(&self, session_id: &str) -> Option<Arc<BuildHandle>> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .get(session_id)
            .cloned()
    }

    pub fn active_build_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .len()
    }

    fn register_build(self: &Arc<Self>, session_id: &str) -> Arc<BuildHandle> {
        let handle = BuildHandle::new(session_id);
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .insert(session_id.to_string(), Arc::clone(&handle));
        handle
    }

    fn remove_build(&self, session_id: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .remove(session_id);
    }

    /// Stops scheduling, shuts down the policy worker, and cancels active
    /// builds with a bounded wait for their cleanup.
    pub fn shutdown(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
        }
        self.wake();
        if let Some(handle) = self
            .scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        let handles: Vec<Arc<BuildHandle>> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active.values().cloned().collect()
        };
        for handle in &handles {
            handle.request_cancel();
        }
        let settings = self.core.cancel_settings();
        let wait = settings.graceful + settings.kill_wait + Duration::from_secs(3);
        for handle in handles {
            let _ = handle.wait_done(wait);
        }
    }
}

// ---- scheduler ----

fn base_priority_rank(priority: &str) -> u8 {
    match priority {
        "critical" => 4,
        "high" => 3,
        "normal" => 2,
        "low" => 1,
        _ => 2,
    }
}

/// Effective mode preset (`docs/CLI-SPEC.md`): all preserve the safety reserve.
/// Eco demotes scheduling priority one step and reserves a 10% memory margin;
/// balanced is unchanged; turbo promotes scheduling priority one step without
/// shrinking the demand estimate.
fn mode_of(spec: &Value) -> &str {
    match spec.get("mode").and_then(|v| v.as_str()) {
        Some("eco") => "eco",
        Some("turbo") => "turbo",
        _ => "balanced",
    }
}

fn mode_priority_shift(mode: &str) -> i32 {
    match mode {
        "eco" => -1,
        "turbo" => 1,
        _ => 0,
    }
}

fn effective_priority(priority: &str, mode: &str) -> &'static str {
    let rank = (base_priority_rank(priority) as i32 + mode_priority_shift(mode)).clamp(1, 4);
    match rank {
        4 => "critical",
        3 => "high",
        2 => "normal",
        _ => "low",
    }
}

fn effective_session_priority(session: &SessionRecord) -> &'static str {
    let priority = session
        .spec
        .get("priority")
        .and_then(|v| v.as_str())
        .unwrap_or("normal");
    effective_priority(priority, mode_of(&session.spec))
}

fn mode_memory_margin(mode: &str, memory_bytes: u64) -> u64 {
    if mode == "eco" {
        memory_bytes.saturating_add((memory_bytes as u128 * 10 / 100) as u64)
    } else {
        memory_bytes
    }
}

fn priority_rank(session: &SessionRecord) -> u8 {
    base_priority_rank(effective_session_priority(session))
}

fn list_queued_sorted(core: &Core) -> Result<Vec<SessionRecord>, StateError> {
    let mut sessions = core.journal().list_sessions(&ListOptions {
        state: Some(SessionState::Queued),
        workspace_id: None,
        limit: 1000,
    })?;
    sessions.sort_by(|a, b| {
        priority_rank(b)
            .cmp(&priority_rank(a))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(sessions)
}

fn build_candidates(
    core: &Core,
    queued: &[SessionRecord],
    snapshot: &GovernorSnapshot,
    now: u64,
) -> Vec<PolicyCandidate> {
    let unknown_memory = unknown_build_memory_bytes(snapshot);
    let mut candidates = Vec::with_capacity(queued.len());
    for session in queued {
        let mode = mode_of(&session.spec);
        let priority = effective_session_priority(session).to_string();
        let fingerprint = session
            .spec
            .get("profile_fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let profile = if fingerprint.is_empty() {
            None
        } else {
            core.journal().get_profile(fingerprint).ok().flatten()
        };
        let (memory_bytes, profile_known) = match profile {
            Some(p) if p.peak_estimate > 0 => (
                mode_memory_margin(mode, p.peak_estimate.max(MIN_PROFILE_MEMORY_BYTES)),
                true,
            ),
            _ => (unknown_memory, false),
        };
        candidates.push(PolicyCandidate::new(
            session.id.clone(),
            priority,
            now.saturating_sub(session.created_at),
            memory_bytes,
            1,
            0,
            profile_known,
        ));
    }
    candidates
}

fn emit_global(core: &Core, kind: &str, payload: Value) -> Result<EventRecord, StateError> {
    let _guard = core.lock_ops();
    let event = core.journal().append_event(None, kind, &payload, now_ms())?;
    core.publish_record(event.clone());
    Ok(event)
}

fn handle_worker_failure(
    core: &Arc<Core>,
    options: &EngineOptions,
    worker_name: &Option<String>,
    failures: &mut u32,
    next_retry: &mut Option<Instant>,
    fallback_installed: &mut bool,
    reason: String,
) {
    *failures += 1;
    core.set_external_policy_state(worker_name.clone(), false);
    let _ = emit_global(
        core,
        "policy.worker_failed",
        json!({
            "attempt": *failures,
            "max_retries": options.policy_max_retries,
            "worker": worker_name,
            "reason": clip(&reason, 400),
        }),
    );
    if *failures > options.policy_max_retries {
        if options.fallback_on_worker_failure {
            core.install_policy_engine(Box::new(RustFallbackPolicy));
            *fallback_installed = true;
            *next_retry = None;
            let _ = emit_global(
                core,
                "policy.fallback_activated",
                json!({"reason": "policy worker unavailable after retries", "worker": worker_name}),
            );
        } else {
            *next_retry = None;
        }
    } else {
        *next_retry = Some(Instant::now() + options.policy_retry_backoff);
    }
}

fn scheduler_loop(engine: Weak<Engine>, core: Arc<Core>, options: EngineOptions) {
    let mut worker: Option<PolicyWorkerClient> = None;
    let mut worker_name: Option<String> = None;
    let mut failures: u32 = 0;
    let mut next_retry: Option<Instant> = None;
    let mut fallback_installed = false;
    let mut critical_since: Option<Instant> = None;

    loop {
        let Some(engine_arc) = engine.upgrade() else {
            break;
        };
        if engine_arc.is_shutdown() {
            break;
        }

        // 0. Opt-in Critical-pressure low-priority auto-cancel after grace.
        // The governor's own hysteresis drives transitions; this timer only
        // runs while the authoritative snapshot pressure is Critical.
        if core.governor().snapshot().pressure == PressureState::Critical {
            let since = *critical_since.get_or_insert_with(Instant::now);
            if !options.critical_autocancel_grace.is_zero()
                && since.elapsed() >= options.critical_autocancel_grace
            {
                let grace_ms = options.critical_autocancel_grace.as_millis() as u64;
                let cancelled = core.auto_cancel_low_sessions(now_ms(), grace_ms);
                if !cancelled.is_empty() {
                    let _ = emit_global(
                        &core,
                        "governor.pressure_autocancel",
                        json!({
                            "reason": "pressure_autocancel",
                            "grace_ms": grace_ms,
                            "sessions": cancelled,
                        }),
                    );
                }
            }
        } else {
            critical_since = None;
        }

        // 1. Ensure the configured policy worker is running (bounded retries).
        if let Some(worker_path) = &options.policy_worker {
            if !fallback_installed && worker.is_none() {
                let can_try = failures <= options.policy_max_retries
                    && next_retry.map(|t| Instant::now() >= t).unwrap_or(true);
                if can_try {
                    match PolicyWorkerClient::spawn(worker_path, options.policy_timeout) {
                        Ok(client) => {
                            let name = client.worker_name().to_string();
                            worker_name = Some(name.clone());
                            worker = Some(client);
                            // Consecutive-failure count resets only after a
                            // successful policy.propose, not merely hello.
                            next_retry = None;
                            core.set_external_policy_state(Some(name.clone()), true);
                            let _ = emit_global(
                                &core,
                                "policy.worker_ready",
                                json!({"worker": name}),
                            );
                        }
                        Err(reason) => {
                            handle_worker_failure(
                                &core,
                                &options,
                                &worker_name,
                                &mut failures,
                                &mut next_retry,
                                &mut fallback_installed,
                                reason,
                            );
                        }
                    }
                }
            }
        }

        // 2. Admit queued work through the policy boundary.
        if core.policy_healthy() {
            if let Ok(queued) = list_queued_sorted(&core) {
                if !queued.is_empty() {
                    let snapshot = core.governor().snapshot();
                    let candidates = build_candidates(&core, &queued, &snapshot, now_ms());
                    let proposal_result: Result<Vec<crate::policy::PolicyProposal>, (bool, String)> =
                        if let Some(client) = worker.as_mut() {
                            client
                                .propose(&snapshot, &candidates)
                                .map_err(|msg| (true, msg))
                        } else {
                            core.propose_with_installed_policy(&snapshot, &candidates)
                                .map_err(|rpc| (false, format!("{}: {}", rpc.code, rpc.message)))
                        };
                    match proposal_result {
                        Ok(proposals) => {
                            if worker.is_some() {
                                failures = 0;
                                next_retry = None;
                            }
                            let source = if worker.is_some() {
                                "policy-worker"
                            } else {
                                "rust-fallback"
                            };
                            let (valid, rejections) = validate_proposals(
                                &snapshot,
                                &candidates,
                                &proposals,
                                source,
                            );
                            for rejection in rejections {
                                core.record_policy_rejection(&rejection);
                            }
                            let mut applied = 0usize;
                            for proposal in valid {
                                let session_id = proposal.session_id.clone();
                                match core.apply_policy_proposal(proposal.clone()) {
                                    Ok(result) => {
                                        applied += 1;
                                        let _ = emit_global(
                                            &core,
                                            "policy.proposal_applied",
                                            json!({
                                                "candidate_id": proposal.candidate_id,
                                                "session_id": session_id,
                                                "source": source,
                                                "snapshot_generation": proposal.snapshot_generation,
                                                "memory_bytes": proposal.memory_bytes,
                                                "cpu_units": proposal.cpu_units,
                                                "disk_bytes": proposal.disk_bytes,
                                                "reservation_id": result["reservation"]["id"],
                                            }),
                                        );
                                        spawn_build_worker(&core, &engine_arc, &session_id);
                                    }
                                    Err(rpc) => {
                                        if rpc.code == codes::POLICY_UNAVAILABLE {
                                            break;
                                        }
                                        core.record_policy_rejection(&ProposalRejection {
                                            candidate_id: proposal.candidate_id.clone(),
                                            session_id: proposal.session_id.clone(),
                                            code: rpc.code.clone(),
                                            reason: clip(&rpc.message, 300),
                                            source: "governor".to_string(),
                                        });
                                    }
                                }
                            }
                            if applied > 0 {
                                continue;
                            }
                        }
                        Err((is_worker, reason)) => {
                            if is_worker {
                                if let Some(mut client) = worker.take() {
                                    client.abort();
                                }
                                handle_worker_failure(
                                    &core,
                                    &options,
                                    &worker_name,
                                    &mut failures,
                                    &mut next_retry,
                                    &mut fallback_installed,
                                    reason,
                                );
                                continue;
                            }
                            // In-process policy unavailable: core.policy_healthy
                            // reflects it; just wait for a wake-up.
                        }
                    }
                }
            }
        }

        engine_arc.wait_wake(options.poll_interval);
    }

    if let Some(client) = worker.take() {
        client.shutdown();
    }
}

fn spawn_build_worker(core: &Arc<Core>, engine: &Arc<Engine>, session_id: &str) {
    let handle = engine.register_build(session_id);
    let core_thread = Arc::clone(core);
    let engine_weak = Arc::downgrade(engine);
    let sid = session_id.to_string();
    let thread_name = format!("hope-build-{}", &session_id[..session_id.len().min(16)]);
    let spawn_result = thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_build(&core_thread, &sid, &handle)
            }));
            let (terminal, cleanup) = match outcome {
                Ok(build_outcome) => {
                    let terminal = build_outcome
                        .terminal
                        .or_else(|| current_state(&core_thread, &sid))
                        .unwrap_or(SessionState::Failed);
                    (terminal, build_outcome.cleanup)
                }
                Err(_) => {
                    let _ = fail_active_session(
                        &core_thread,
                        &sid,
                        codes::INTERNAL,
                        "build worker panicked",
                        json!({}),
                    );
                    (
                        current_state(&core_thread, &sid).unwrap_or(SessionState::Failed),
                        None,
                    )
                }
            };
            handle.complete(terminal, cleanup);
            if let Some(engine) = engine_weak.upgrade() {
                engine.remove_build(&sid);
                engine.wake();
            }
        });
    if let Err(err) = spawn_result {
        engine.remove_build(session_id);
        let _ = fail_active_session(
            core,
            session_id,
            codes::INTERNAL,
            &format!("cannot spawn build worker thread: {err}"),
            json!({}),
        );
    }
}

// ---- build worker ----

struct BuildOutcome {
    terminal: Option<SessionState>,
    cleanup: Option<CancelCleanup>,
}

fn current_state(core: &Core, session_id: &str) -> Option<SessionState> {
    core.journal()
        .get_session(session_id)
        .ok()
        .flatten()
        .map(|s| s.state)
}

fn append_event_locked(core: &Core, session_id: Option<&str>, kind: &str, payload: &Value, now: u64) {
    if let Ok(event) = core.journal().append_event(session_id, kind, payload, now) {
        core.publish_record(event);
    }
}

/// Fails a non-terminal session (releasing any reservation) and journals the
/// error code/message. Assumes the caller does not hold the ops lock.
fn fail_active_session(
    core: &Core,
    session_id: &str,
    error_code: &str,
    message: &str,
    extra: Value,
) -> Option<SessionState> {
    let _guard = core.lock_ops();
    let now = now_ms();
    let session = match core.journal().get_session(session_id) {
        Ok(Some(session)) => session,
        _ => return None,
    };
    if session.state.is_terminal() {
        return Some(session.state);
    }
    let _ = core.release_reservation_for_session(session_id, "failed", now);
    let mut payload = match extra {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    payload.insert("error_code".into(), json!(error_code));
    payload.insert("message".into(), json!(clip(message, 500)));
    match core.journal().transition_session(
        session_id,
        SessionState::Failed,
        "session.state_changed",
        Value::Object(payload),
        now,
    ) {
        Ok((updated, event)) => {
            core.publish_record(event);
            Some(updated.state)
        }
        Err(_) => current_state(core, session_id),
    }
}

fn plan_for_session(core: &Core, session: &SessionRecord) -> Result<BuildPlan, (String, String)> {
    let spec = &session.spec;
    let workspace = PathBuf::from(&session.workspace_id);
    let artifact = spec
        .get("artifact")
        .and_then(|v| v.as_str())
        .unwrap_or("apk")
        .to_string();
    let variant = spec
        .get("variant")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let flavor = spec
        .get("flavor")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let framework = spec
        .get("framework")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let project = detect_project(&workspace, framework.as_deref())
        .map_err(|e| (e.code().to_string(), e.to_string()))?;
    let toolchain = resolve_toolchain(&workspace, core.toolchain_overrides())
        .map_err(|e| (e.code().to_string(), e.to_string()))?;
    plan_build(
        &project,
        &PlanRequest {
            artifact,
            variant,
            flavor,
        },
        &toolchain,
    )
    .map_err(|e| (e.code().to_string(), e.to_string()))
}

const CACHE_SKIP_DIRS: &[&str] = &[".git", ".gradle", "build", "node_modules", ".idea", ".cxx"];
const CACHE_MAX_FILES: u64 = 5_000;
const CACHE_MAX_HASH_BYTES: u64 = 64 * 1024 * 1024;

struct HashWalk {
    files: u64,
    bytes: u64,
}

fn hash_workspace_tree(
    root: &Path,
    rel: &Path,
    hasher: &mut blake3::Hasher,
    walk: &mut HashWalk,
) -> Option<()> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let meta = fs::symlink_metadata(entry.path()).ok()?;
        if meta.file_type().is_symlink() {
            // Symlinks make the input manifest ambiguous; mark uncacheable.
            return None;
        }
        let child_rel = rel.join(&name);
        if meta.is_dir() {
            if CACHE_SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            hasher.update(b"D");
            hasher.update(child_rel.to_string_lossy().as_bytes());
            hasher.update(&[0]);
            hash_workspace_tree(&entry.path(), &child_rel, hasher, walk)?;
        } else if meta.is_file() {
            walk.files += 1;
            walk.bytes = walk.bytes.saturating_add(meta.len());
            if walk.files > CACHE_MAX_FILES || walk.bytes > CACHE_MAX_HASH_BYTES {
                return None;
            }
            hasher.update(b"F");
            hasher.update(child_rel.to_string_lossy().as_bytes());
            hasher.update(&[0]);
            let mut file = fs::File::open(entry.path()).ok()?;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf).ok()?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hasher.update(&[0xff]);
        }
    }
    Some(())
}

fn list_dir_names(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .map(|rows| {
            rows.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn wrapper_properties_digest(plan: &BuildPlan) -> Option<String> {
    for candidate in [
        plan.android_dir.join("gradle/wrapper/gradle-wrapper.properties"),
        plan.workspace.join("gradle/wrapper/gradle-wrapper.properties"),
    ] {
        if let Ok(bytes) = fs::read(&candidate) {
            return Some(hope_cache::digest_bytes(&bytes));
        }
    }
    None
}

fn cache_inputs(plan: &BuildPlan) -> Option<Value> {
    let mut hasher = blake3::Hasher::new();
    let mut walk = HashWalk { files: 0, bytes: 0 };
    let root = fs::canonicalize(&plan.workspace).ok()?;
    hash_workspace_tree(&root, Path::new(""), &mut hasher, &mut walk)?;
    let workspace_digest = format!("b3-{}", hasher.finalize().to_hex());
    let mut env_allow = Map::new();
    for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT", "JAVA_HOME", "GRADLE_OPTS", "HOPE_GRADLE_OPTS"] {
        if let Some(val) = std::env::var_os(key) {
            env_allow.insert(key.to_string(), json!(val.to_string_lossy()));
        }
    }
    let sdk = &plan.toolchain.android_sdk;
    let inputs = json!({
        "schema": "hope-verified-artifact-v1",
        "adapter": plan.adapter,
        "adapter_version": plan.adapter_version,
        "framework": plan.framework,
        "artifact": plan.artifact,
        "variant": plan.variant,
        "flavor": plan.flavor,
        "application_id": plan.application_id,
        "abis": plan.abis,
        "task": plan.task,
        "profile_fingerprint": plan.fingerprint,
        "workspace_digest": workspace_digest,
        "workspace_files": walk.files,
        "workspace_bytes": walk.bytes,
        "wrapper_properties_digest": wrapper_properties_digest(plan),
        "sdk_build_tools": list_dir_names(&sdk.join("build-tools")),
        "sdk_platforms": list_dir_names(&sdk.join("platforms")),
        "env_allowlist": env_allow,
    });
    Some(inputs)
}

/// Safe MVP cache integration point: store verified artifact bytes after a
/// successful build/verification, keyed by the declared input manifest. The
/// cache is never used to skip or bypass Gradle execution because Gradle tasks
/// are opaque/non-hermetic; hits/misses are audited via `cache.artifact` events.
fn store_verified_artifact(core: &Core, plan: &BuildPlan, path: &Path, session_id: &str) {
    let Some(cache) = core.cache() else { return };
    let Some(inputs) = cache_inputs(plan) else { return };
    let key = hope_cache::derive_key(&inputs);
    let now = now_ms();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    let max_bytes = cache.max_bytes();
    let leased = cache.acquire_lease(&key, session_id, 60_000, now).is_ok();
    let mut hit = false;
    let mut tampered = false;
    match cache.get_bytes(&key, now) {
        Ok(Some(_)) => hit = true,
        Ok(None) => {}
        Err(hope_cache::CacheError::DigestMismatch { .. }) => tampered = true,
        Err(_) => {
            if leased {
                let _ = cache.release_lease(&key, session_id);
            }
            return;
        }
    }
    let mut stored = false;
    if !hit && bytes.len() as u64 <= max_bytes {
        if cache.put_bytes(&key, &bytes, now).is_ok() {
            stored = true;
        }
    }
    if leased {
        let _ = cache.release_lease(&key, session_id);
    }
    let pressure = core.governor().snapshot().pressure;
    let eviction = cache.enforce_capacity(pressure, now, 64).ok();
    let evicted = eviction.as_ref().map(|r| r.evicted.len()).unwrap_or(0);
    let eviction_refused = eviction.as_ref().map(|r| r.pressure_refused).unwrap_or(false);
    let payload = json!({
        "key": key,
        "hit": hit,
        "stored": stored,
        "tampered": tampered,
        "size_bytes": bytes.len(),
        "max_bytes": max_bytes,
        "evicted_entries": evicted,
        "eviction_refused_by_pressure": eviction_refused,
    });
    if let Ok(record) = core.journal().append_event(Some(session_id), "cache.artifact", &payload, now) {
        core.publish_record(record);
    }
}

fn verification_config_for(core: &Core, plan: &BuildPlan) -> VerificationConfig {
    let overrides = core.toolchain_overrides();
    VerificationConfig {
        apksigner: overrides
            .apksigner
            .clone()
            .or_else(|| plan.toolchain.apksigner.clone()),
        jarsigner: overrides
            .jarsigner
            .clone()
            .or_else(|| plan.toolchain.jarsigner.clone()),
        android_sdk: Some(plan.toolchain.android_sdk.clone()),
        jdk_home: plan.toolchain.java_home.clone(),
        aapt2: None,
        bundletool: None,
        expected_application_id: plan.application_id.clone(),
        timeout: core.verification_timeout(),
    }
}

fn record_profile_sample(
    core: &Core,
    plan: &BuildPlan,
    started_at: u64,
    peak_rss: u64,
    reserved_memory: u64,
) {
    let duration = now_ms().saturating_sub(started_at);
    let peak = if peak_rss > 0 {
        peak_rss.saturating_mul(125) / 100
    } else {
        reserved_memory
    }
    .max(MIN_PROFILE_MEMORY_BYTES);
    let _ = core.journal().upsert_profile(&plan.fingerprint, peak, duration);
}

fn sample_tree_rss(root_pid: i32, pgid: i32) -> u64 {
    let mut pids: HashSet<i32> = HashSet::new();
    pids.insert(root_pid);
    for member in group_members(pgid) {
        pids.insert(member.identity.pid);
    }
    for child in descendants_of(root_pid) {
        pids.insert(child.identity.pid);
    }
    let mut total = 0u64;
    for pid in pids {
        if let Some(rss) = process_rss_bytes(pid) {
            total = total.saturating_add(rss);
        }
    }
    total
}

fn spawn_log_reader<R: Read + Send + 'static>(
    core: Arc<Core>,
    session_id: String,
    reader: R,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("hope-build-log".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']);
                        core.append_log(&session_id, trimmed);
                    }
                    Err(_) => break,
                }
            }
        })
        .ok()
}

fn wait_readers(readers: Vec<JoinHandle<()>>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !readers.iter().all(|h| h.is_finished()) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    for handle in readers {
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

enum BeginRunning {
    Started(i64),
    Skipped(Option<SessionState>),
    Failed(String),
}

fn begin_running(
    core: &Core,
    session_id: &str,
    task: &str,
    handle: &BuildHandle,
) -> BeginRunning {
    let _guard = core.lock_ops();
    let now = now_ms();
    if handle.is_cancel_requested() {
        return BeginRunning::Skipped(current_state(core, session_id));
    }
    let session = match core.journal().get_session(session_id) {
        Ok(Some(session)) => session,
        Ok(None) => return BeginRunning::Skipped(None),
        Err(e) => return BeginRunning::Failed(format!("cannot read session: {e}")),
    };
    if session.state != SessionState::Reserved {
        return BeginRunning::Skipped(Some(session.state));
    }
    match core.journal().transition_session(
        session_id,
        SessionState::Running,
        "session.state_changed",
        json!({"task": task}),
        now,
    ) {
        Ok((_session, event)) => core.publish_record(event),
        Err(e) => return BeginRunning::Failed(format!("cannot transition to RUNNING: {e}")),
    }
    match core.journal().record_process_pending(session_id, now) {
        Ok(row) => BeginRunning::Started(row.id),
        Err(e) => BeginRunning::Failed(format!("cannot journal process intent: {e}")),
    }
}

fn finish_cancelled_terminal(
    core: &Arc<Core>,
    session_id: &str,
    plan: &BuildPlan,
    row_id: i64,
    pid: i32,
    started_at: u64,
    peak_rss: u64,
    reserved_memory: u64,
    confirmed: bool,
    remaining: Vec<i32>,
    reason: &str,
) -> BuildOutcome {
    let now = now_ms();
    let mut terminal_state = current_state(core, session_id);
    if let Some(state) = terminal_state {
        if !state.is_terminal() && state != SessionState::Cancelling {
            let _guard = core.lock_ops();
            if let Ok((_updated, event)) = core.journal().transition_session(
                session_id,
                SessionState::Cancelling,
                "session.state_changed",
                json!({"reason": reason}),
                now,
            ) {
                core.publish_record(event);
                terminal_state = Some(SessionState::Cancelling);
            }
        }
    }
    if let Some(state) = terminal_state {
        if !state.is_terminal() {
            let _guard = core.lock_ops();
            let _ = core.release_reservation_for_session(session_id, "cancelled", now);
            let (to, why) = if confirmed {
                (SessionState::Cancelled, reason)
            } else {
                (SessionState::Failed, "cleanup_unconfirmed")
            };
            match core.journal().transition_session(
                session_id,
                to,
                "session.state_changed",
                json!({"reason": why, "cleanup_confirmed": confirmed}),
                now,
            ) {
                Ok((_updated, event)) => {
                    core.publish_record(event);
                    terminal_state = Some(to);
                }
                Err(_) => {
                    terminal_state = current_state(core, session_id);
                }
            }
        } else {
            let _guard = core.lock_ops();
            let _ = core.release_reservation_for_session(session_id, "cancelled", now);
        }
    }
    let processes = vec![ProcessReconciliation {
        row_id,
        session_id: session_id.to_string(),
        pid,
        outcome: if confirmed {
            outcome::TERMINATED.to_string()
        } else {
            outcome::UNCONFIRMED.to_string()
        },
        confirmed,
        detail: Some(if remaining.is_empty() {
            format!("cancelled ({reason})")
        } else {
            format!("cancelled ({reason}); remaining pids {remaining:?}")
        }),
    }];
    let cleanup = CancelCleanup {
        confirmed,
        processes,
    };
    record_profile_sample(core, plan, started_at, peak_rss, reserved_memory);
    BuildOutcome {
        terminal: terminal_state,
        cleanup: Some(cleanup),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_cancelled_after_exit(
    core: &Arc<Core>,
    session_id: &str,
    plan: &BuildPlan,
    row_id: i64,
    pid: i32,
    started_at: u64,
    peak_rss: u64,
    reserved_memory: u64,
    reason: &str,
) -> BuildOutcome {
    finish_cancelled_terminal(
        core,
        session_id,
        plan,
        row_id,
        pid,
        started_at,
        peak_rss,
        reserved_memory,
        true,
        Vec::new(),
        reason,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_cancellation(
    core: &Arc<Core>,
    session_id: &str,
    process: &mut OwnedProcess,
    plan: &BuildPlan,
    started_at: u64,
    peak_rss: u64,
    reserved_memory: u64,
    readers: Vec<JoinHandle<()>>,
    row_id: i64,
    pid: i32,
    reason: &str,
) -> BuildOutcome {
    let cancel = core.cancel_settings();
    let report = process.cancel_with(cancel.graceful, cancel.kill_wait);
    wait_readers(readers, Duration::from_millis(500));
    let confirmed = report.remaining.is_empty();
    let remaining: Vec<i32> = report.remaining.iter().map(|i| i.pid).collect();
    let exit = report.exit_status.clone();
    let now = now_ms();
    {
        let _guard = core.lock_ops();
        let _ = core.journal().update_process_state(
            row_id,
            if confirmed { "terminated" } else { "unconfirmed" },
            now,
        );
        append_event_locked(
            core,
            Some(session_id),
            "process.exited",
            &json!({
                "process_row": row_id,
                "pid": pid,
                "cancelled": true,
                "cleanup_confirmed": confirmed,
                "remaining": remaining,
                "exit_code": exit.as_ref().and_then(|e| e.code),
                "signal": exit.as_ref().and_then(|e| e.signal),
                "peak_rss_bytes": peak_rss,
            }),
            now,
        );
    }
    finish_cancelled_terminal(
        core,
        session_id,
        plan,
        row_id,
        pid,
        started_at,
        peak_rss,
        reserved_memory,
        confirmed,
        remaining,
        reason,
    )
}

fn run_build(core: &Arc<Core>, session_id: &str, handle: &Arc<BuildHandle>) -> BuildOutcome {
    let session = match core.journal().get_session(session_id) {
        Ok(Some(session)) => session,
        _ => {
            return BuildOutcome {
                terminal: current_state(core, session_id),
                cleanup: None,
            }
        }
    };
    if session.state != SessionState::Reserved {
        return BuildOutcome {
            terminal: Some(session.state),
            cleanup: None,
        };
    }
    if handle.is_cancel_requested() {
        return BuildOutcome {
            terminal: None,
            cleanup: None,
        };
    }
    let started_at = now_ms();
    let reserved_memory = core
        .journal()
        .active_reservation_for_session(session_id)
        .ok()
        .flatten()
        .map(|r| r.memory_bytes)
        .unwrap_or(0);
    let plan = match plan_for_session(core, &session) {
        Ok(plan) => plan,
        Err((code, message)) => {
            let _ = fail_active_session(core, session_id, &code, &message, json!({}));
            return BuildOutcome {
                terminal: current_state(core, session_id),
                cleanup: None,
            };
        }
    };
    core.append_log(
        session_id,
        &format!(
            "build plan: adapter={} task={} artifact={} variant={} flavor={}",
            plan.adapter,
            plan.task,
            plan.artifact,
            plan.variant,
            plan.flavor.as_deref().unwrap_or("-")
        ),
    );
    let before = snapshot_outputs(&plan);

    let row_id = match begin_running(core, session_id, &plan.task, handle) {
        BeginRunning::Started(row_id) => row_id,
        BeginRunning::Skipped(state) => {
            return BuildOutcome {
                terminal: state,
                cleanup: None,
            }
        }
        BeginRunning::Failed(message) => {
            let _ = fail_active_session(core, session_id, codes::BUILD_FAILED, &message, json!({}));
            return BuildOutcome {
                terminal: current_state(core, session_id),
                cleanup: None,
            };
        }
    };

    let mut spawn_spec = SpawnSpec::new(&plan.program)
        .cwd(&plan.cwd)
        .stdin(StdioMode::Null)
        .stdout(StdioMode::Piped)
        .stderr(StdioMode::Piped);
    for arg in &plan.args {
        spawn_spec = spawn_spec.arg(arg);
    }
    for (key, value) in plan.environment() {
        spawn_spec = spawn_spec.env(key, value);
    }
    let mut process = match OwnedProcess::spawn(&spawn_spec) {
        Ok(process) => process,
        Err(err) => {
            let detail = format!("failed to spawn {}: {err}", plan.program.display());
            core.append_log(session_id, &format!("spawn failed: {detail}"));
            {
                let _guard = core.lock_ops();
                let now = now_ms();
                let _ = core
                    .journal()
                    .update_process_state(row_id, "spawn_failed", now);
            }
            let _ = fail_active_session(
                core,
                session_id,
                codes::BUILD_FAILED,
                &detail,
                json!({}),
            );
            record_profile_sample(core, &plan, started_at, 0, reserved_memory);
            return BuildOutcome {
                terminal: current_state(core, session_id),
                cleanup: None,
            };
        }
    };
    let identity = process.identity().clone();
    let pid = identity.pid;
    let pgid = process.pgid();
    // Capture an initial RSS sample before bookkeeping: very fast fake
    // toolchains can exit before the wait loop's first probe on Linux.
    let initial_rss = process_rss_bytes(pid).unwrap_or(0);
    {
        let _guard = core.lock_ops();
        let now = now_ms();
        let _ = core.journal().record_process_spawned(
            row_id,
            pid,
            &identity.encode(),
            &encode_group_identity(pgid),
            now,
        );
        append_event_locked(
            core,
            Some(session_id),
            "process.started",
            &json!({"process_row": row_id, "pid": pid, "pgid": pgid}),
            now,
        );
    }
    core.append_log(session_id, &format!("spawned pid={pid} pgid={pgid}"));
    let mut readers: Vec<JoinHandle<()>> = Vec::new();
    if let Some(stdout) = process.take_stdout() {
        if let Some(handle) = spawn_log_reader(Arc::clone(core), session_id.to_string(), stdout) {
            readers.push(handle);
        }
    }
    if let Some(stderr) = process.take_stderr() {
        if let Some(handle) = spawn_log_reader(Arc::clone(core), session_id.to_string(), stderr) {
            readers.push(handle);
        }
    }

    // Wait loop: poll process, sample tree RSS, watch cancellation.
    let mut exit_info: Option<ExitInfo> = None;
    let mut peak_rss: u64 = initial_rss;
    let mut last_rss_sample: Option<Instant> = None;
    let mut poll_count: u64 = 0;
    let mut cancel_mode = false;
    loop {
        if handle.is_cancel_requested() {
            cancel_mode = true;
            break;
        }
        if poll_count % 4 == 0 {
            match current_state(core, session_id) {
                Some(SessionState::Cancelling) => {
                    cancel_mode = true;
                    break;
                }
                Some(state) if state.is_terminal() => {
                    cancel_mode = true;
                    break;
                }
                _ => {}
            }
        }
        // Sample before reaping: fast fake toolchains can exit between
        // try_wait() and the first RSS probe, which would report a fake zero.
        let now_inst = Instant::now();
        let do_sample = last_rss_sample
            .map(|t| now_inst.duration_since(t) >= Duration::from_millis(100))
            .unwrap_or(true);
        if do_sample {
            last_rss_sample = Some(now_inst);
            let rss = sample_tree_rss(pid, pgid);
            if rss > peak_rss {
                peak_rss = rss;
            }
        }
        match process.try_wait() {
            Ok(Some(info)) => {
                exit_info = Some(info);
                break;
            }
            Ok(None) => {}
            Err(err) => {
                core.append_log(session_id, &format!("wait error: {err}"));
                cancel_mode = true;
                break;
            }
        }
        poll_count += 1;
        if handle.wait_cancel_or(Duration::from_millis(25)) {
            cancel_mode = true;
            break;
        }
    }

    if cancel_mode {
        return finalize_cancellation(
            core,
            session_id,
            &mut process,
            &plan,
            started_at,
            peak_rss,
            reserved_memory,
            readers,
            row_id,
            pid,
            &handle.cancel_reason(),
        );
    }

    // Normal process exit: clean any remaining owned descendants (bounded),
    // then release the reservation and verify artifacts.
    let cancel_settings = core.cancel_settings();
    let post_cleanup = process.cancel_with(cancel_settings.graceful, cancel_settings.kill_wait);
    wait_readers(readers, Duration::from_millis(500));
    let cleanup_confirmed = post_cleanup.remaining.is_empty();
    let remaining: Vec<i32> = post_cleanup.remaining.iter().map(|i| i.pid).collect();
    let exit = exit_info
        .or_else(|| process.exit_status().cloned())
        .or_else(|| post_cleanup.exit_status.clone());
    let exit_code = exit.as_ref().and_then(|e| e.code);
    let exit_signal = exit.as_ref().and_then(|e| e.signal);
    {
        let _guard = core.lock_ops();
        let now = now_ms();
        let _ = core.journal().update_process_state(
            row_id,
            if cleanup_confirmed {
                "exited"
            } else {
                "unconfirmed"
            },
            now,
        );
        append_event_locked(
            core,
            Some(session_id),
            "process.exited",
            &json!({
                "process_row": row_id,
                "pid": pid,
                "exit_code": exit_code,
                "signal": exit_signal,
                "cancelled": false,
                "cleanup_confirmed": cleanup_confirmed,
                "remaining": remaining,
                "peak_rss_bytes": peak_rss,
            }),
            now,
        );
        let _ = core.release_reservation_for_session(session_id, "finished", now);
    }
    if !cleanup_confirmed {
        let message = format!("unconfirmed process cleanup: remaining pids {remaining:?}");
        let _ = fail_active_session(
            core,
            session_id,
            codes::BUILD_FAILED,
            &message,
            json!({"exit_code": exit_code, "signal": exit_signal}),
        );
        record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
        return BuildOutcome {
            terminal: current_state(core, session_id),
            cleanup: None,
        };
    }
    if handle.is_cancel_requested() || current_state(core, session_id) == Some(SessionState::Cancelling) {
        return finalize_cancelled_after_exit(
            core,
            session_id,
            &plan,
            row_id,
            pid,
            started_at,
            peak_rss,
            reserved_memory,
            "cancel_requested",
        );
    }
    if exit_code != Some(0) || exit_signal.is_some() {
        let message = match (exit_code, exit_signal) {
            (Some(code), _) => format!("gradle build failed with exit code {code}"),
            (_, Some(signal)) => format!("gradle build terminated by signal {signal}"),
            _ => "gradle build failed".to_string(),
        };
        core.append_log(session_id, &message);
        let _ = fail_active_session(
            core,
            session_id,
            codes::BUILD_FAILED,
            &message,
            json!({"exit_code": exit_code, "signal": exit_signal}),
        );
        record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
        return BuildOutcome {
            terminal: current_state(core, session_id),
            cleanup: None,
        };
    }

    // RUNNING -> VERIFYING
    {
        let _guard = core.lock_ops();
        let now = now_ms();
        match core.journal().transition_session(
            session_id,
            SessionState::Verifying,
            "session.state_changed",
            json!({"artifact": plan.artifact}),
            now,
        ) {
            Ok((_session, event)) => core.publish_record(event),
            Err(err) => {
                drop(_guard);
                let _ = fail_active_session(
                    core,
                    session_id,
                    codes::BUILD_FAILED,
                    &format!("cannot transition to VERIFYING: {err}"),
                    json!({}),
                );
                record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
                return BuildOutcome {
                    terminal: current_state(core, session_id),
                    cleanup: None,
                };
            }
        }
    }
    if handle.is_cancel_requested() || current_state(core, session_id) == Some(SessionState::Cancelling) {
        return finalize_cancelled_after_exit(
            core,
            session_id,
            &plan,
            row_id,
            pid,
            started_at,
            peak_rss,
            reserved_memory,
            "cancel_requested",
        );
    }

    let found = discover_artifacts(&plan, &before);
    let artifact_paths: Vec<Value> = found
        .iter()
        .map(|p| json!(p.display().to_string()))
        .collect();
    if found.is_empty() {
        let message = format!(
            "build exited 0 but produced no artifact under {}",
            plan.output_dir.display()
        );
        core.append_log(session_id, &message);
        {
            let _guard = core.lock_ops();
            let now = now_ms();
            append_event_locked(
                core,
                Some(session_id),
                "artifact.discovery",
                &json!({"found": 0, "output_dir": plan.output_dir.display().to_string()}),
                now,
            );
        }
        let _ = fail_active_session(
            core,
            session_id,
            codes::BUILD_FAILED,
            &message,
            json!({"artifacts": artifact_paths}),
        );
        record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
        return BuildOutcome {
            terminal: current_state(core, session_id),
            cleanup: None,
        };
    }
    let kind = if plan.artifact == "aab" {
        ArtifactKind::Aab
    } else {
        ArtifactKind::Apk
    };
    let artifacts: Vec<(PathBuf, ArtifactKind)> = found.iter().map(|p| (p.clone(), kind)).collect();
    let verification_config = verification_config_for(core, &plan);
    match verify_artifacts(&artifacts, &verification_config) {
        Ok(verified) => {
            let verified_json: Vec<Value> = verified
                .iter()
                .map(|v| {
                    json!({
                        "path": v.path.display().to_string(),
                        "kind": v.kind,
                        "size": v.size,
                        "verifier": v.verifier,
                        "verifier_path": v.verifier_path.display().to_string(),
                        "output_excerpt": v.output_excerpt,
                        "metadata": v.metadata,
                    })
                })
                .collect();
            let _guard = core.lock_ops();
            let now = now_ms();
            if handle.is_cancel_requested()
                || current_state(core, session_id) == Some(SessionState::Cancelling)
            {
                drop(_guard);
                return finalize_cancelled_after_exit(
                    core,
                    session_id,
                    &plan,
                    row_id,
                    pid,
                    started_at,
                    peak_rss,
                    reserved_memory,
                    "cancel_requested",
                );
            }
            append_event_locked(
                core,
                Some(session_id),
                "artifact.verification",
                &json!({"verified": true, "artifacts": verified_json}),
                now,
            );
            let extra = json!({
                "artifacts": verified_json,
                "cleanup_confirmed": true,
                "peak_rss_bytes": peak_rss,
            });
            let transition = core.journal().transition_session(
                session_id,
                SessionState::Succeeded,
                "session.state_changed",
                extra,
                now,
            );
            match transition {
                Ok((_session, event)) => {
                    core.publish_record(event);
                    drop(_guard);
                    if let Some(first) = verified.first() {
                        store_verified_artifact(core, &plan, &first.path, session_id);
                    }
                    record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
                    BuildOutcome {
                        terminal: current_state(core, session_id),
                        cleanup: None,
                    }
                }
                Err(err) => {
                    drop(_guard);
                    let _ = fail_active_session(
                        core,
                        session_id,
                        codes::BUILD_FAILED,
                        &format!("cannot record SUCCEEDED: {err}"),
                        json!({}),
                    );
                    record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
                    BuildOutcome {
                        terminal: current_state(core, session_id),
                        cleanup: None,
                    }
                }
            }
        }
        Err(err) => {
            let code = err.code().to_string();
            let detail = clip(&err.to_string(), 800);
            core.append_log(
                session_id,
                &format!("artifact verification failed ({code}): {detail}"),
            );
            let _guard = core.lock_ops();
            if handle.is_cancel_requested()
                || current_state(core, session_id) == Some(SessionState::Cancelling)
            {
                drop(_guard);
                return finalize_cancelled_after_exit(
                    core,
                    session_id,
                    &plan,
                    row_id,
                    pid,
                    started_at,
                    peak_rss,
                    reserved_memory,
                    "cancel_requested",
                );
            }
            let now = now_ms();
            append_event_locked(
                core,
                Some(session_id),
                "artifact.verification",
                &json!({"verified": false, "code": code, "message": detail, "artifacts": artifact_paths}),
                now,
            );
            let extra = json!({
                "error_code": code,
                "message": detail,
                "artifacts": artifact_paths,
            });
            match core.journal().transition_session(
                session_id,
                SessionState::Failed,
                "session.state_changed",
                extra,
                now,
            ) {
                Ok((_session, event)) => core.publish_record(event),
                Err(transition_err) => {
                    drop(_guard);
                    let _ = fail_active_session(
                        core,
                        session_id,
                        &code,
                        &format!("{detail} (transition error: {transition_err})"),
                        json!({}),
                    );
                    record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
                    return BuildOutcome {
                        terminal: current_state(core, session_id),
                        cleanup: None,
                    };
                }
            }
            drop(_guard);
            record_profile_sample(core, &plan, started_at, peak_rss, reserved_memory);
            BuildOutcome {
                terminal: current_state(core, session_id),
                cleanup: None,
            }
        }
    }
}


#[cfg(test)]
mod mode_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_presets_shift_priority_and_eco_adds_margin() {
        assert_eq!(effective_priority("normal", "eco"), "low");
        assert_eq!(effective_priority("low", "eco"), "low");
        assert_eq!(effective_priority("critical", "eco"), "high");
        assert_eq!(effective_priority("normal", "balanced"), "normal");
        assert_eq!(effective_priority("high", "turbo"), "critical");
        assert_eq!(effective_priority("critical", "turbo"), "critical");
        assert_eq!(mode_memory_margin("eco", 1000), 1100);
        assert_eq!(mode_memory_margin("balanced", 1000), 1000);
        assert_eq!(mode_memory_margin("turbo", 1000), 1000);
        let _ = json!({});
    }
}
