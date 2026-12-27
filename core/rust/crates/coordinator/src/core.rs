//! Coordinator core: request handlers, session registry, admission boundary,
//! event publication and idle tracking. Transport lives in `hope-ipc`; durable
//! state in `hope-state`; reservations in `hope-governor`.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use hope_adapters::{
    apply_gradle_tuning, detect_project, plan_build, resolve_toolchain, AdapterError, GradleTuning,
    PlanRequest, ToolchainOverrides,
};
use hope_artifact::{verify_path, VerificationConfig};
use hope_cache::Cache;
use hope_governor::{
    Governor, GovernorError, GovernorPolicyUpdate, PressureSample, PressureUpdate,
    ReservationRequest,
};
use hope_ipc::protocol::{
    codes, METHOD_EVENTS_SUBSCRIBE, METHOD_GOVERNOR_SET, METHOD_GOVERNOR_SNAPSHOT, METHOD_HELLO,
    METHOD_CACHE_CLEAR, METHOD_CACHE_STATS, METHOD_REPORT_GET, METHOD_SESSION_CANCEL,
    METHOD_SESSION_LIST, METHOD_SESSION_PAUSE, METHOD_SESSION_RESUME, METHOD_SESSION_STATUS,
    METHOD_SESSION_SUBMIT, METHOD_TOOLCHAIN_REPORT, METHOD_PROJECT_PLAN, METHOD_ARTIFACT_VERIFY,
    METHOD_SESSION_SET_PRIORITY, METHOD_EVENTS_PRUNE, METHOD_RECOVERY_CLEANUP, METHOD_CACHE_GC,
    METHOD_GOVERNOR_RESET, PROTOCOL_VERSION,
};
use hope_ipc::{Event, EventBus, EventFilter, Handler, HandlerOutcome, Request, RpcError, StreamReply};
use hope_state::recovery::{reconcile_session_processes, ProcessReconciliation, RecoveryOptions};
use hope_state::{
    EventRecord, Journal, ListOptions, NewReservation, NewSession, RegisterOutcome,
    SessionRecord, SessionState, StateError,
};
use hope_telemetry::TelemetrySnapshot;

use crate::engine::{BuildHandle, Engine};
use crate::ids;
use crate::logs::{LogStore, LogView};
use crate::policy::{
    PolicyCandidate, PolicyEngine, PolicyProposal, ProposalRejection, RustFallbackPolicy,
};
use crate::redact;

const MAX_LABEL_BYTES: usize = 256;
const REPLAY_LIMIT: usize = 512;
const SUBSCRIBE_SNAPSHOT_SESSION_LIMIT: usize = 500;

fn now_ms() -> u64 {
    hope_telemetry::now_ms()
}

#[derive(Debug, Clone, Copy)]
pub struct CancelSettings {
    pub graceful: Duration,
    pub kill_wait: Duration,
}

impl Default for CancelSettings {
    fn default() -> Self {
        CancelSettings {
            graceful: Duration::from_secs(2),
            kill_wait: Duration::from_secs(2),
        }
    }
}

pub const DEFAULT_VERIFICATION_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_LOG_MAX_LINES: usize = 400;
pub const DEFAULT_LOG_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct CoreOptions {
    pub coordinator_pid: u32,
    pub started_at_ms: u64,
    pub cancel: CancelSettings,
    pub event_bus_capacity: usize,
    /// Toolchain resolution overrides for the RN/Expo adapter (SDK/JDK/verifier paths).
    pub toolchain: ToolchainOverrides,
    /// Per-verifier execution timeout.
    pub verification_timeout: Duration,
    pub log_max_lines: usize,
    pub log_max_bytes: usize,
    /// Extra secret values to redact from build logs (env secrets are added automatically).
    pub log_secrets: Vec<String>,
    /// Optional verified-artifact cache; `None` disables cache wiring.
    pub cache: Option<Arc<Cache>>,
    /// Effective Gradle invocation policy (default tuned parity profile).
    pub gradle_tuning: GradleTuning,
}

impl Default for CoreOptions {
    fn default() -> Self {
        CoreOptions {
            coordinator_pid: std::process::id(),
            started_at_ms: now_ms(),
            cancel: CancelSettings::default(),
            event_bus_capacity: 64,
            toolchain: ToolchainOverrides::default(),
            verification_timeout: Duration::from_secs(DEFAULT_VERIFICATION_TIMEOUT_SECS),
            log_max_lines: DEFAULT_LOG_MAX_LINES,
            log_max_bytes: DEFAULT_LOG_MAX_BYTES,
            log_secrets: Vec::new(),
            cache: None,
            gradle_tuning: GradleTuning::default(),
        }
    }
}

struct Activity {
    last_activity_ms: AtomicU64,
}

impl Activity {
    fn new(start_ms: u64) -> Self {
        Activity {
            last_activity_ms: AtomicU64::new(start_ms),
        }
    }

    fn touch(&self, now_ms: u64) {
        self.last_activity_ms.fetch_max(now_ms, Ordering::SeqCst);
    }

    fn last_ms(&self) -> u64 {
        self.last_activity_ms.load(Ordering::SeqCst)
    }
}

struct PolicySlot {
    engine: Box<dyn PolicyEngine>,
    healthy: bool,
    /// Name of an external policy worker when one is active/reported.
    external_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CancelCleanup {
    pub confirmed: bool,
    pub processes: Vec<ProcessReconciliation>,
}

pub struct Core {
    journal: Arc<Journal>,
    governor: Arc<Governor>,
    events: Arc<EventBus>,
    telemetry: Mutex<Option<TelemetrySnapshot>>,
    policy: Mutex<PolicySlot>,
    activity: Activity,
    started_at_ms: u64,
    coordinator_pid: u32,
    cancel: CancelSettings,
    ops_lock: Mutex<()>,
    engine: Mutex<Option<Weak<Engine>>>,
    logs: Mutex<LogStore>,
    toolchain: ToolchainOverrides,
    verification_timeout: Duration,
    log_secrets: Vec<String>,
    cache: Option<Arc<Cache>>,
    gradle_tuning: GradleTuning,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionView {
    pub id: String,
    pub workspace_id: String,
    pub state: SessionState,
    pub generation: u64,
    pub created_at: u64,
    pub updated_at: u64,
    pub request_id: Option<String>,
    pub spec: Value,
}

impl From<SessionRecord> for SessionView {
    fn from(record: SessionRecord) -> Self {
        SessionView {
            id: record.id,
            workspace_id: record.workspace_id,
            state: record.state,
            generation: record.generation,
            created_at: record.created_at,
            updated_at: record.updated_at,
            request_id: record.request_id,
            spec: record.spec,
        }
    }
}

fn state_err(err: StateError) -> RpcError {
    RpcError::new(err.code(), err.to_string())
}

fn adapter_err(err: AdapterError) -> RpcError {
    RpcError::new(err.code(), err.to_string())
}

fn governor_err(err: GovernorError) -> RpcError {
    let data = match &err {
        GovernorError::StaleSnapshot { provided, current } => {
            Some(json!({"provided": provided, "current": current}))
        }
        _ => None,
    };
    let mut rpc = RpcError::new(err.code(), err.to_string());
    if let Some(data) = data {
        rpc = rpc.with_data(data);
    }
    rpc
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(codes::REQUEST_INVALID, message)
}

fn not_found(session_id: &str) -> RpcError {
    RpcError::new(
        codes::SESSION_NOT_FOUND,
        format!("session {session_id} not found"),
    )
}

fn require_string(params: &Value, key: &str) -> Result<String, RpcError> {
    match params.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::String(_)) => Err(invalid(format!("param {key:?} must not be empty"))),
        Some(_) => Err(invalid(format!("param {key:?} must be a string"))),
        None => Err(invalid(format!("missing required string param {key:?}"))),
    }
}

fn optional_string(
    params: &Value,
    key: &str,
    max_bytes: usize,
) -> Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if s.len() > max_bytes {
                return Err(invalid(format!(
                    "param {key:?} exceeds {max_bytes} bytes"
                )));
            }
            if s.chars().any(|c| c.is_control()) {
                return Err(invalid(format!(
                    "param {key:?} must not contain control characters"
                )));
            }
            Ok(Some(s.clone()))
        }
        Some(_) => Err(invalid(format!("param {key:?} must be a string"))),
    }
}

fn reject_unknown_params(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    if let Some(map) = params.as_object() {
        for key in map.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(invalid(format!("unknown param {key:?}")));
            }
        }
    }
    Ok(())
}

fn optional_u64(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            invalid(format!("param {key:?} must be an unsigned integer"))
        }),
    }
}

fn optional_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("param {key:?} must be a boolean"))),
    }
}

fn optional_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let n = value.as_u64().ok_or_else(|| {
                invalid(format!("param {key:?} must be an unsigned integer"))
            })?;
            u32::try_from(n).map(Some).map_err(|_| {
                invalid(format!("param {key:?} exceeds u32 range"))
            })
        }
    }
}

impl Core {
    pub fn new(
        journal: Arc<Journal>,
        governor: Arc<Governor>,
        telemetry: Option<TelemetrySnapshot>,
        options: CoreOptions,
    ) -> Core {
        let mut log_secrets = redact::secret_values_from_env();
        log_secrets.extend(options.log_secrets.iter().cloned());
        log_secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        log_secrets.dedup();
        Core {
            journal,
            governor,
            events: Arc::new(EventBus::new(options.event_bus_capacity.max(1))),
            telemetry: Mutex::new(telemetry),
            policy: Mutex::new(PolicySlot {
                engine: Box::new(RustFallbackPolicy),
                healthy: true,
                external_name: None,
            }),
            activity: Activity::new(options.started_at_ms),
            started_at_ms: options.started_at_ms,
            coordinator_pid: options.coordinator_pid,
            cancel: options.cancel,
            ops_lock: Mutex::new(()),
            engine: Mutex::new(None),
            logs: Mutex::new(LogStore::new(
                options.log_max_lines,
                options.log_max_bytes,
                64,
            )),
            toolchain: options.toolchain,
            verification_timeout: options.verification_timeout,
            log_secrets,
            cache: options.cache,
            gradle_tuning: options.gradle_tuning,
        }
    }

    pub fn journal(&self) -> &Arc<Journal> {
        &self.journal
    }

    pub fn governor(&self) -> &Arc<Governor> {
        &self.governor
    }

    pub fn cache(&self) -> Option<Arc<Cache>> {
        self.cache.clone()
    }

    pub fn gradle_tuning(&self) -> &GradleTuning {
        &self.gradle_tuning
    }

    fn cache_report(&self) -> Value {
        let Some(cache) = &self.cache else {
            return json!({
                "enabled": false,
                "entries": 0,
                "total_bytes": 0,
                "max_bytes": 0,
                "root": null,
            });
        };
        match cache.stats() {
            Ok(stats) => json!({
                "enabled": true,
                "entries": stats.entries,
                "total_bytes": stats.total_bytes,
                "max_bytes": stats.max_bytes,
                "root": cache.root().display().to_string(),
            }),
            Err(e) => json!({
                "enabled": true,
                "entries": null,
                "total_bytes": null,
                "max_bytes": cache.max_bytes(),
                "root": cache.root().display().to_string(),
                "error": e.to_string(),
            }),
        }
    }

    pub fn touch_activity(&self, now_ms: u64) {
        self.activity.touch(now_ms);
    }

    pub fn last_activity_ms(&self) -> u64 {
        self.activity.last_ms()
    }

    /// True when there are no active sessions and the idle grace elapsed since
    /// the last request/activity. A journal error fails closed (never shut down
    /// on unknown state).
    pub fn idle_expired(&self, now_ms: u64, idle_grace_ms: u64) -> bool {
        let active = match self.journal.count_active_sessions() {
            Ok(n) => n,
            Err(_) => return false,
        };
        active == 0 && now_ms.saturating_sub(self.activity.last_ms()) >= idle_grace_ms
    }

    pub(crate) fn lock_ops(&self) -> MutexGuard<'_, ()> {
        self.ops_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn attach_engine(&self, engine: &Arc<Engine>) {
        *self.engine.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(engine));
    }

    pub(crate) fn engine_handle(&self) -> Option<Arc<Engine>> {
        self.engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|weak| weak.upgrade())
    }

    pub(crate) fn wake_engine(&self) {
        if let Some(engine) = self.engine_handle() {
            engine.wake();
        }
    }

    pub(crate) fn cancel_settings(&self) -> CancelSettings {
        self.cancel
    }

    pub(crate) fn toolchain_overrides(&self) -> &ToolchainOverrides {
        &self.toolchain
    }

    pub(crate) fn verification_timeout(&self) -> Duration {
        self.verification_timeout
    }

    pub fn policy_name(&self) -> String {
        let slot = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        slot.external_name
            .clone()
            .unwrap_or_else(|| slot.engine.name().to_string())
    }

    pub fn policy_healthy(&self) -> bool {
        self.policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .healthy
    }

    /// Models policy worker health: when unhealthy, admission is closed until
    /// recovery or explicit fallback re-enable.
    pub fn set_policy_healthy(&self, healthy: bool) {
        self.policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .healthy = healthy;
        self.wake_engine();
    }

    /// Reports an external policy worker's name and health (scheduler use).
    pub fn set_external_policy_state(&self, name: Option<String>, healthy: bool) {
        let mut slot = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        slot.external_name = name;
        slot.healthy = healthy;
        drop(slot);
        self.wake_engine();
    }

    /// Boundary hook for installing a Blood policy worker implementation (or
    /// the explicit Rust fallback). Clears any external worker label.
    pub fn install_policy_engine(&self, engine: Box<dyn PolicyEngine>) {
        let mut slot = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        slot.engine = engine;
        slot.healthy = true;
        slot.external_name = None;
        drop(slot);
        self.wake_engine();
    }

    /// Asks the configured in-process policy engine for proposals against a
    /// fresh immutable snapshot and no candidates (kept for diagnostics/tests).
    pub fn plan_with_policy(&self) -> Result<Vec<PolicyProposal>, RpcError> {
        let snapshot = self.governor.snapshot();
        self.propose_with_installed_policy(&snapshot, &[])
    }

    pub(crate) fn propose_with_installed_policy(
        &self,
        snapshot: &hope_governor::GovernorSnapshot,
        candidates: &[PolicyCandidate],
    ) -> Result<Vec<PolicyProposal>, RpcError> {
        let slot = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.healthy {
            return Err(RpcError::new(
                codes::POLICY_UNAVAILABLE,
                "policy engine is unhealthy; admission closed until recovery or explicit safe fallback",
            ));
        }
        slot.engine.propose(snapshot, candidates).map_err(|e| {
            RpcError::new(
                codes::POLICY_UNAVAILABLE,
                format!("policy engine {} failed: {}", slot.engine.name(), e.message),
            )
        })
    }

    pub(crate) fn publish_record(&self, record: EventRecord) {
        self.events.publish(Event::new(
            record.session_id,
            record.seq,
            record.kind,
            record.payload,
        ));
    }

    /// Records a policy proposal rejection as a global diagnostic event.
    pub(crate) fn record_policy_rejection(&self, rejection: &ProposalRejection) {
        let _guard = self.lock_ops();
        let payload = json!({
            "candidate_id": rejection.candidate_id,
            "session_id": rejection.session_id,
            "code": rejection.code,
            "reason": rejection.reason,
            "source": rejection.source,
        });
        if let Ok(event) = self
            .journal
            .append_event(None, "policy.proposal_rejected", &payload, now_ms())
        {
            self.publish_record(event);
        }
    }

    /// Appends a sanitized bounded log line for a session's build.
    pub(crate) fn append_log(&self, session_id: &str, line: &str) {
        let sanitized = redact::sanitize_log_line(line, &self.log_secrets);
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        guard.append(session_id, sanitized);
    }

    /// Returns the bounded log view for a session (empty when none recorded).
    pub fn log_view(&self, session_id: &str) -> LogView {
        self.logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .view(session_id)
    }

    /// Feeds a pressure sample into the governor and publishes
    /// `governor.pressure_changed` when the state transitions.
    pub fn observe_pressure(&self, sample: PressureSample) -> Result<PressureUpdate, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let update = self.governor.observe(sample);
        if update.changed {
            let payload =
                serde_json::to_value(&update).map_err(|e| RpcError::new(codes::INTERNAL, e.to_string()))?;
            let record = self
                .journal
                .append_event(None, "governor.pressure_changed", &payload, now_ms())
                .map_err(state_err)?;
            self.publish_record(record);
            drop(_guard);
            self.wake_engine();
        }
        Ok(update)
    }

    /// Stores the latest telemetry snapshot, updates disk headroom, and feeds
    /// pressure observation.
    pub fn record_telemetry(&self, snapshot: TelemetrySnapshot) -> Result<PressureUpdate, RpcError> {
        let sample = PressureSample::from_telemetry(&snapshot);
        self.governor.update_disk_available(snapshot.disk.available_bytes);
        {
            let mut guard = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(snapshot);
        }
        self.observe_pressure(sample)
    }

    /// Applies a policy proposal with Rust retaining final admission
    /// authority: validates session state, workspace lock, live snapshot
    /// generation, then reserves atomically in the governor and journals the
    /// reservation + QUEUED -> RESERVED transition.
    pub fn apply_policy_proposal(&self, proposal: PolicyProposal) -> Result<Value, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        if !self.policy_healthy() {
            return Err(RpcError::new(
                codes::POLICY_UNAVAILABLE,
                "policy engine is unhealthy; admission closed until recovery or explicit safe fallback",
            ));
        }
        if proposal.candidate_id.is_empty() || proposal.session_id.is_empty() {
            return Err(invalid(
                "proposal candidate_id and session_id must not be empty",
            ));
        }
        let session = self
            .journal
            .get_session(&proposal.session_id)
            .map_err(state_err)?
            .ok_or_else(|| not_found(&proposal.session_id))?;
        if session.state != SessionState::Queued {
            return Err(RpcError::new(
                codes::INVALID_STATE,
                format!(
                    "proposal targets session {} in state {}; only QUEUED sessions are admissible",
                    session.id, session.state
                ),
            ));
        }
        if let Some(other) = self
            .journal
            .active_session_in_workspace(&session.workspace_id, Some(&session.id))
            .map_err(state_err)?
        {
            return Err(RpcError::new(
                codes::WORKSPACE_BUSY,
                format!(
                    "workspace {} already has active session {}",
                    session.workspace_id, other.id
                ),
            )
            .with_data(json!({"session_id": other.id})));
        }

        let request = ReservationRequest {
            job_id: session.id.clone(),
            memory_bytes: proposal.memory_bytes,
            cpu_units: proposal.cpu_units,
            disk_bytes: proposal.disk_bytes,
        };
        let gov_reservation = self
            .governor
            .try_reserve(request, proposal.snapshot_generation)
            .map_err(governor_err)?;

        let journal_reservation_id = ids::reservation_id();
        let outcome = match self.journal.reserve_session(
            NewReservation {
                id: journal_reservation_id.clone(),
                session_id: session.id.clone(),
                memory_bytes: proposal.memory_bytes,
                cpu_units: proposal.cpu_units,
            },
            now,
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                // Roll back the governor reservation if the journal write fails.
                let _ = self.governor.release(&gov_reservation.id);
                return Err(state_err(err));
            }
        };
        for event in outcome.events {
            self.publish_record(event);
        }
        let snapshot = self.governor.snapshot();
        Ok(json!({
            "candidate_id": proposal.candidate_id,
            "session": SessionView::from(outcome.session),
            "reservation": {
                "id": outcome.reservation.id,
                "session_id": outcome.reservation.session_id,
                "memory_bytes": outcome.reservation.memory_bytes,
                "cpu_units": outcome.reservation.cpu_units,
                "state": outcome.reservation.state,
                "heavy": gov_reservation.heavy,
            },
            "governor": snapshot,
        }))
    }

    // ---- request handlers ----

    fn handle_hello(&self) -> Result<Value, RpcError> {
        Ok(json!({
            "server": "hope-coordinator",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol_version": PROTOCOL_VERSION,
            "coordinator_pid": self.coordinator_pid,
            "capabilities": [
                "session.control",
                "governor.snapshot",
                "governor.set",
                "toolchain.report",
                "cache.stats",
                "cache.clear",
                "events.subscribe",
                "report.get",
                "policy.rust-fallback",
                "policy.worker",
                "adapter.rn-expo",
                "adapter.flutter",
                "adapter.kotlin",
                "artifact.verify",
                "project.plan",
                "session.set_priority",
                "events.prune",
                "recovery.cleanup",
                "cache.gc",
                "governor.reset"
            ],
            "policy": {
                "engine": self.policy_name(),
                "healthy": self.policy_healthy(),
            }
        }))
    }

    fn handle_submit(&self, request: &Request) -> Result<Value, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        let params = &request.params;

        let workspace_raw = require_string(params, "workspace")?;
        let artifact = require_string(params, "artifact")?;
        if artifact != "apk" && artifact != "aab" {
            return Err(invalid("artifact must be \"apk\" or \"aab\""));
        }
        let priority = match optional_string(params, "priority", 16)? {
            Some(value) => value,
            None => "normal".to_string(),
        };
        if !["low", "normal", "high", "critical"].contains(&priority.as_str()) {
            return Err(invalid(
                "priority must be one of: low, normal, high, critical",
            ));
        }
        let framework = optional_string(params, "framework", MAX_LABEL_BYTES)?;
        let variant = optional_string(params, "variant", MAX_LABEL_BYTES)?;
        let flavor = optional_string(params, "flavor", MAX_LABEL_BYTES)?;
        let mode = optional_string(params, "mode", MAX_LABEL_BYTES)?;
        let auto_cancel_on_critical = optional_bool(params, "auto_cancel_on_critical")?;
        let toolchain = optional_string(params, "toolchain_fingerprint", MAX_LABEL_BYTES)?;

        let raw_path = Path::new(&workspace_raw);
        if !raw_path.is_absolute() {
            return Err(invalid("workspace must be an absolute path"));
        }
        let canonical = fs::canonicalize(raw_path).map_err(|e| {
            RpcError::new(
                codes::UNSUPPORTED_PROJECT,
                format!("workspace path is not accessible: {e}"),
            )
        })?;
        let metadata = fs::metadata(&canonical).map_err(|e| {
            RpcError::new(
                codes::UNSUPPORTED_PROJECT,
                format!("workspace metadata unavailable: {e}"),
            )
        })?;
        if !metadata.is_dir() {
            return Err(RpcError::new(
                codes::UNSUPPORTED_PROJECT,
                "workspace must be a directory",
            ));
        }
        let cpath = CString::new(canonical.as_os_str().as_bytes())
            .map_err(|_| invalid("workspace path contains NUL"))?;
        let access = unsafe { libc::access(cpath.as_ptr(), libc::R_OK | libc::W_OK | libc::X_OK) };
        if access != 0 {
            return Err(RpcError::new(
                codes::UNSUPPORTED_PROJECT,
                "workspace is not readable/writable by the coordinator user",
            ));
        }
        let workspace_id = canonical.to_string_lossy().into_owned();

        // Duplicate request ids return the existing session (durable, survives
        // coordinator restarts and IPC idempotency cache eviction).
        if let Some(existing) = self
            .journal
            .find_session_by_request_id(&request.request_id)
            .map_err(state_err)?
        {
            return Ok(json!({
                "session": SessionView::from(existing),
                "deduplicated": true,
            }));
        }
        if let Some(active) = self
            .journal
            .active_session_in_workspace(&workspace_id, None)
            .map_err(state_err)?
        {
            return Err(RpcError::new(
                codes::WORKSPACE_BUSY,
                format!(
                    "workspace {workspace_id} already has an active session {} ({})",
                    active.id, active.state
                ),
            )
            .with_data(json!({"session_id": active.id, "workspace": workspace_id})));
        }

        // Adapter validation (read-only): RN/Expo detection, toolchain
        // resolution and Gradle plan. Unsupported projects/variants and
        // missing toolchains fail before any session is created.
        let project = detect_project(&canonical, framework.as_deref()).map_err(adapter_err)?;
        let resolved_toolchain =
            resolve_toolchain(&canonical, &self.toolchain).map_err(adapter_err)?;
        let mut plan = plan_build(
            &project,
            &PlanRequest {
                artifact: artifact.clone(),
                variant: variant.clone(),
                flavor: flavor.clone(),
            },
            &resolved_toolchain,
        )
        .map_err(adapter_err)?;
        apply_gradle_tuning(&mut plan, &self.gradle_tuning);

        let mut spec = Map::new();
        spec.insert("workspace".into(), json!(workspace_id));
        spec.insert("artifact".into(), json!(artifact));
        spec.insert("priority".into(), json!(priority));
        spec.insert("framework".into(), json!(project.framework));
        spec.insert("variant".into(), json!(plan.variant));
        if let Some(f) = &plan.flavor {
            spec.insert("flavor".into(), json!(f));
        }
        spec.insert("adapter".into(), json!(plan.adapter));
        spec.insert("adapter_version".into(), json!(plan.adapter_version));
        spec.insert("task".into(), json!(plan.task));
        spec.insert("profile_fingerprint".into(), json!(plan.fingerprint));
        spec.insert("resource_profile_key".into(), json!(plan.resource_profile_key()));
        if let Some(tuning) = &plan.gradle_tuning {
            spec.insert("gradle_tuning".into(), serde_json::to_value(tuning).unwrap_or(Value::Null));
        }
        if let Some(app_id) = &plan.application_id {
            spec.insert("application_id".into(), json!(app_id));
        }
        if !plan.abis.is_empty() {
            spec.insert("abis".into(), json!(plan.abis));
        }
        if let Some(v) = mode {
            spec.insert("mode".into(), json!(v));
        }
        if auto_cancel_on_critical == Some(true) {
            spec.insert("auto_cancel_on_critical".into(), json!(true));
        }
        if let Some(v) = toolchain {
            spec.insert("toolchain_fingerprint".into(), json!(v));
        }

        let new_session = NewSession {
            id: ids::session_id(),
            workspace_id,
            request_id: Some(request.request_id.clone()),
            spec: Value::Object(spec),
            now_ms: now,
        };
        match self
            .journal
            .register_session(new_session)
            .map_err(state_err)?
        {
            RegisterOutcome::Created { session, events } => {
                for event in events {
                    self.publish_record(event);
                }
                self.wake_engine();
                Ok(json!({
                    "session": SessionView::from(session),
                    "deduplicated": false,
                }))
            }
            RegisterOutcome::Existing(existing) => Ok(json!({
                "session": SessionView::from(existing),
                "deduplicated": true,
            })),
        }
    }

    fn handle_project_plan(&self, request: &Request) -> Result<Value, RpcError> {
        reject_unknown_params(
            &request.params,
            &["workspace", "artifact", "variant", "flavor", "framework"],
        )?;
        let workspace_raw = require_string(&request.params, "workspace")?;
        let artifact = match optional_string(&request.params, "artifact", 16)? {
            Some(v) => v,
            None => "apk".to_string(),
        };
        if artifact != "apk" && artifact != "aab" {
            return Err(invalid("artifact must be \"apk\" or \"aab\""));
        }
        let variant = optional_string(&request.params, "variant", MAX_LABEL_BYTES)?;
        let flavor = optional_string(&request.params, "flavor", MAX_LABEL_BYTES)?;
        let framework = optional_string(&request.params, "framework", MAX_LABEL_BYTES)?;
        let raw_path = Path::new(&workspace_raw);
        if !raw_path.is_absolute() {
            return Err(invalid("workspace must be an absolute path"));
        }
        let canonical = fs::canonicalize(raw_path).map_err(|e| {
            RpcError::new(
                codes::UNSUPPORTED_PROJECT,
                format!("workspace path is not accessible: {e}"),
            )
        })?;
        if !canonical.is_dir() {
            return Err(RpcError::new(
                codes::UNSUPPORTED_PROJECT,
                "workspace must be a directory",
            ));
        }
        let project = detect_project(&canonical, framework.as_deref()).map_err(adapter_err)?;
        let resolved_toolchain =
            resolve_toolchain(&canonical, &self.toolchain).map_err(adapter_err)?;
        let mut plan = plan_build(
            &project,
            &PlanRequest {
                artifact: artifact.clone(),
                variant: variant.clone(),
                flavor: flavor.clone(),
            },
            &resolved_toolchain,
        )
        .map_err(adapter_err)?;
        apply_gradle_tuning(&mut plan, &self.gradle_tuning);
        Ok(json!({
            "kind": "plan",
            "project": {
                "framework": project.framework,
                "adapter": project.adapter,
                "workspace": canonical,
            },
            "plan": plan,
        }))
    }

    fn handle_artifact_verify(&self, request: &Request) -> Result<Value, RpcError> {
        reject_unknown_params(&request.params, &["path"])?;
        let path_raw = require_string(&request.params, "path")?;
        let path = Path::new(&path_raw);
        if !path.is_absolute() {
            return Err(invalid("path must be an absolute path"));
        }
        let overrides = self.toolchain_overrides();
        let config = VerificationConfig {
            apksigner: overrides.apksigner.clone(),
            jarsigner: overrides.jarsigner.clone(),
            android_sdk: overrides.android_sdk.clone(),
            jdk_home: overrides.jdk_home.clone(),
            aapt2: None,
            bundletool: None,
            expected_application_id: None,
            timeout: self.verification_timeout(),
        };
        match verify_path(path, &config) {
            Ok(artifact) => Ok(json!({
                "verified": true,
                "artifact": artifact,
            })),
            Err(err) => Err(RpcError::new(err.code(), err.to_string())),
        }
    }

    fn handle_list(&self, request: &Request) -> Result<Value, RpcError> {
        let params = &request.params;
        let state = match optional_string(params, "state", 32)? {
            Some(value) if !value.is_empty() => Some(SessionState::parse(&value).ok_or_else(|| {
                invalid(format!("unknown session state {value:?}"))
            })?),
            _ => None,
        };
        let workspace = optional_string(params, "workspace", 4096)?;
        let limit = match params.get("limit") {
            None | Some(Value::Null) => 100usize,
            Some(value) => value
                .as_u64()
                .ok_or_else(|| invalid("param \"limit\" must be a non-negative integer"))?
                .clamp(1, 500) as usize,
        };
        let sessions = self
            .journal
            .list_sessions(&ListOptions {
                state,
                workspace_id: workspace,
                limit,
            })
            .map_err(state_err)?;
        let views: Vec<SessionView> = sessions.into_iter().map(SessionView::from).collect();
        Ok(json!({ "sessions": views }))
    }

    fn handle_status(&self, request: &Request) -> Result<Value, RpcError> {
        let session_id = require_string(&request.params, "session_id")?;
        let session = self
            .journal
            .get_session(&session_id)
            .map_err(state_err)?
            .ok_or_else(|| not_found(&session_id))?;
        let events = self
            .journal
            .events_for_session(&session_id, 100)
            .map_err(state_err)?;
        let reservation = self
            .journal
            .active_reservation_for_session(&session_id)
            .map_err(state_err)?;
        let logs = self.log_view(&session_id);
        Ok(json!({
            "session": SessionView::from(session),
            "events": events,
            "reservation": reservation,
            "logs": logs,
        }))
    }

    fn handle_pause(&self, request: &Request) -> Result<Value, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        let session_id = require_string(&request.params, "session_id")?;
        let session = self
            .journal
            .get_session(&session_id)
            .map_err(state_err)?
            .ok_or_else(|| not_found(&session_id))?;
        if session.state == SessionState::Paused {
            return Ok(json!({"session": SessionView::from(session), "changed": false}));
        }
        if session.state != SessionState::Queued {
            return Err(RpcError::new(
                codes::INVALID_STATE,
                format!(
                    "only QUEUED sessions can be paused (session {} is {}); PAUSED means no new admission, not SIGSTOP",
                    session.id, session.state
                ),
            ));
        }
        let (updated, event) = self
            .journal
            .transition_session(
                &session_id,
                SessionState::Paused,
                "session.state_changed",
                json!({"reason": "user_pause"}),
                now,
            )
            .map_err(state_err)?;
        self.publish_record(event);
        Ok(json!({"session": SessionView::from(updated), "changed": true}))
    }

    fn handle_resume(&self, request: &Request) -> Result<Value, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        let session_id = require_string(&request.params, "session_id")?;
        let session = self
            .journal
            .get_session(&session_id)
            .map_err(state_err)?
            .ok_or_else(|| not_found(&session_id))?;
        if session.state != SessionState::Paused {
            return Err(RpcError::new(
                codes::INVALID_STATE,
                format!(
                    "session {} is not paused (state {})",
                    session.id, session.state
                ),
            ));
        }
        let (updated, event) = self
            .journal
            .transition_session(
                &session_id,
                SessionState::Queued,
                "session.state_changed",
                json!({"reason": "user_resume"}),
                now,
            )
            .map_err(state_err)?;
        self.publish_record(event);
        Ok(json!({"session": SessionView::from(updated), "changed": true}))
    }

    pub(crate) fn release_reservation_for_session(
        &self,
        session_id: &str,
        reason: &str,
        now: u64,
    ) -> Result<(), RpcError> {
        let Some(reservation) = self
            .journal
            .active_reservation_for_session(session_id)
            .map_err(state_err)?
        else {
            return Ok(());
        };
        match self.governor.release_by_job(session_id) {
            Ok(_)
            | Err(GovernorError::UnknownReservation { .. })
            | Err(GovernorError::AlreadyReleased { .. }) => {}
            Err(err) => return Err(governor_err(err)),
        }
        let (_record, event) = self
            .journal
            .release_reservation(&reservation.id, reason, now)
            .map_err(state_err)?;
        self.publish_record(event);
        Ok(())
    }

    pub(crate) fn cancel_cleanup_options(&self) -> RecoveryOptions {
        RecoveryOptions {
            terminate_verified: true,
            graceful: self.cancel.graceful,
            kill_wait: self.cancel.kill_wait,
        }
    }

    fn handle_cancel(&self, request: &Request) -> Result<Value, RpcError> {
        let now = now_ms();
        let session_id = require_string(&request.params, "session_id")?;

        // Engine-managed builds: the build worker is the single owner of the
        // process handle. Transition to CANCELLING, ask the worker to cancel,
        // and wait (bounded) for it to finalize cleanup/terminal state.
        let engine_build: Option<Arc<BuildHandle>> = {
            let _guard = self.lock_ops();
            let session = self
                .journal
                .get_session(&session_id)
                .map_err(state_err)?
                .ok_or_else(|| not_found(&session_id))?;
            if session.state == SessionState::Cancelled {
                return Ok(json!({"session": SessionView::from(session), "cleanup": Value::Null}));
            }
            if session.state.is_terminal() {
                return Err(RpcError::new(
                    codes::INVALID_STATE,
                    format!(
                        "session {} is already terminal ({})",
                        session.id, session.state
                    ),
                ));
            }
            let active = self
                .engine_handle()
                .and_then(|engine| engine.active_build(&session_id));
            match active {
                Some(build)
                    if matches!(
                        session.state,
                        SessionState::Reserved
                            | SessionState::Running
                            | SessionState::Verifying
                            | SessionState::Cancelling
                    ) =>
                {
                    if matches!(session.state, SessionState::Running | SessionState::Verifying) {
                        let (_updated, event) = self
                            .journal
                            .transition_session(
                                &session_id,
                                SessionState::Cancelling,
                                "session.state_changed",
                                json!({"reason": "user_cancel"}),
                                now,
                            )
                            .map_err(state_err)?;
                        self.publish_record(event);
                    }
                    build.request_cancel();
                    Some(build)
                }
                _ => None,
            }
        };

        if let Some(build) = engine_build {
            let wait = self.cancel.graceful + self.cancel.kill_wait + Duration::from_secs(5);
            let _finished = build.wait_done(wait);
            let after = self
                .journal
                .get_session(&session_id)
                .map_err(state_err)?
                .ok_or_else(|| not_found(&session_id))?;
            if after.state == SessionState::Succeeded {
                return Err(RpcError::new(
                    codes::INVALID_STATE,
                    "session completed before cancellation took effect",
                ));
            }
            if after.state.is_terminal() {
                let cleanup = build.cleanup();
                let cleanup_value = match cleanup {
                    Some(cleanup) => serde_json::to_value(cleanup)
                        .map_err(|e| RpcError::new(codes::INTERNAL, e.to_string()))?,
                    None => Value::Null,
                };
                return Ok(json!({
                    "session": SessionView::from(after),
                    "cleanup": cleanup_value,
                }));
            }
            // Worker stopped without finalizing (e.g. cancel raced with its
            // startup): fall through to the synchronous path.
        }

        let _guard = self.lock_ops();
        self.cancel_locked(&session_id, now)
    }

    /// Synchronous cancellation for sessions not owned by a live build worker.
    fn cancel_locked(&self, session_id: &str, now: u64) -> Result<Value, RpcError> {
        let session = self
            .journal
            .get_session(session_id)
            .map_err(state_err)?
            .ok_or_else(|| not_found(session_id))?;
        if session.state == SessionState::Cancelled {
            return Ok(json!({"session": SessionView::from(session), "cleanup": Value::Null}));
        }
        if session.state.is_terminal() {
            return Err(RpcError::new(
                codes::INVALID_STATE,
                format!(
                    "session {} is already terminal ({})",
                    session.id, session.state
                ),
            ));
        }

        let options = self.cancel_cleanup_options();
        let has_live_process_rows = self
            .journal
            .processes_for_session(session_id)
            .map_err(state_err)?
            .iter()
            .any(|row| row.state == "pending" || row.state == "running");

        match session.state {
            SessionState::Running | SessionState::Verifying | SessionState::Cancelling => {
                if session.state != SessionState::Cancelling {
                    let (_updated, event) = self
                        .journal
                        .transition_session(
                            session_id,
                            SessionState::Cancelling,
                            "session.state_changed",
                            json!({"reason": "user_cancel"}),
                            now,
                        )
                        .map_err(state_err)?;
                    self.publish_record(event);
                }
                // Cleanup before reservation release, per SPEC execution order.
                let (processes, events) = reconcile_session_processes(
                    &self.journal,
                    session_id,
                    now,
                    &options,
                )
                .map_err(state_err)?;
                for event in events {
                    self.publish_record(event);
                }
                let confirmed = processes.iter().all(|p| p.confirmed);
                self.release_reservation_for_session(session_id, "cancelled", now)?;
                let (to, reason) = if confirmed {
                    (SessionState::Cancelled, "user_cancel")
                } else {
                    (SessionState::Failed, "cleanup_unconfirmed")
                };
                let (updated, event) = self
                    .journal
                    .transition_session(
                        session_id,
                        to,
                        "session.state_changed",
                        json!({"reason": reason}),
                        now,
                    )
                    .map_err(state_err)?;
                self.publish_record(event);
                Ok(json!({
                    "session": SessionView::from(updated),
                    "cleanup": CancelCleanup { confirmed, processes },
                }))
            }
            _ => {
                // Submitted / Validating / Queued / Paused / Reserved
                let mut cleanup: Option<CancelCleanup> = None;
                let mut confirmed = true;
                if has_live_process_rows {
                    let (processes, events) = reconcile_session_processes(
                        &self.journal,
                        session_id,
                        now,
                        &options,
                    )
                    .map_err(state_err)?;
                    for event in events {
                        self.publish_record(event);
                    }
                    confirmed = processes.iter().all(|p| p.confirmed);
                    cleanup = Some(CancelCleanup { confirmed, processes });
                }
                self.release_reservation_for_session(session_id, "cancelled", now)?;
                let (to, reason) = if confirmed {
                    (SessionState::Cancelled, "user_cancel")
                } else {
                    (SessionState::Failed, "cleanup_unconfirmed")
                };
                let (updated, event) = self
                    .journal
                    .transition_session(
                        session_id,
                        to,
                        "session.state_changed",
                        json!({"reason": reason}),
                        now,
                    )
                    .map_err(state_err)?;
                self.publish_record(event);
                let cleanup_value = match cleanup {
                    Some(cleanup) => serde_json::to_value(cleanup)
                        .map_err(|e| RpcError::new(codes::INTERNAL, e.to_string()))?,
                    None => Value::Null,
                };
                Ok(json!({
                    "session": SessionView::from(updated),
                    "cleanup": cleanup_value,
                }))
            }
        }
    }

    /// Opt-in Critical-pressure policy: request cancellation only for RUNNING/
    /// VERIFYING low-priority sessions whose spec opted in. High/normal and
    /// non-opted-in sessions are never touched; owned process cleanup remains
    /// with the build worker and unconfirmed cleanup finalizes FAILED.
    pub fn auto_cancel_low_sessions(&self, now: u64, grace_ms: u64) -> Vec<String> {
        let _guard = self.lock_ops();
        let Ok(sessions) = self.journal.list_sessions(&ListOptions {
            state: None,
            workspace_id: None,
            limit: 1000,
        }) else {
            return Vec::new();
        };
        let Some(engine) = self.engine_handle() else {
            return Vec::new();
        };
        let mut cancelled = Vec::new();
        for session in sessions {
            if !matches!(session.state, SessionState::Running | SessionState::Verifying) {
                continue;
            }
            if session.spec.get("priority").and_then(|v| v.as_str()) != Some("low") {
                continue;
            }
            if session
                .spec
                .get("auto_cancel_on_critical")
                .and_then(|v| v.as_bool())
                != Some(true)
            {
                continue;
            }
            let Some(build) = engine.active_build(&session.id) else {
                continue;
            };
            let payload = json!({
                "reason": "pressure_autocancel",
                "priority": "low",
                "grace_ms": grace_ms,
                "pressure": "critical",
            });
            match self.journal.transition_session(
                &session.id,
                SessionState::Cancelling,
                "session.state_changed",
                json!({"reason": "pressure_autocancel"}),
                now,
            ) {
                Ok((_updated, event)) => self.publish_record(event),
                Err(_) => continue,
            }
            if let Ok(event) = self
                .journal
                .append_event(Some(&session.id), "session.auto_cancel_requested", &payload, now)
            {
                self.publish_record(event);
            }
            build.request_cancel_with_reason("pressure_autocancel");
            cancelled.push(session.id);
        }
        cancelled
    }

    fn handle_governor_snapshot(&self) -> Result<Value, RpcError> {
        let telemetry = self
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(json!({
            "governor": self.governor.snapshot(),
            "telemetry": telemetry,
            "policy": {
                "engine": self.policy_name(),
                "healthy": self.policy_healthy(),
            }
        }))
    }

    fn handle_governor_set(&self, request: &Request) -> Result<Value, RpcError> {
        let params = &request.params;
        reject_unknown_params(
            params,
            &[
                "max_memory_bytes",
                "cpu_cap_units",
                "safety_reserve_bytes",
                "disk_reserve_bytes",
            ],
        )?;
        let update = GovernorPolicyUpdate {
            memory_cap_bytes: optional_u64(params, "max_memory_bytes")?,
            cpu_cap_units: optional_u32(params, "cpu_cap_units")?,
            safety_reserve_bytes: optional_u64(params, "safety_reserve_bytes")?,
            disk_reserve_bytes: optional_u64(params, "disk_reserve_bytes")?,
        };
        if update.is_empty() {
            return Err(invalid(
                "governor.set requires at least one of max_memory_bytes, cpu_cap_units, safety_reserve_bytes, disk_reserve_bytes",
            ));
        }
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.governor.snapshot();
        let outcome = self
            .governor
            .apply_policy_update(&update)
            .map_err(governor_err)?;
        if outcome.changed {
            let payload = json!({
                "changed": true,
                "requested": {
                    "max_memory_bytes": update.memory_cap_bytes,
                    "cpu_cap_units": update.cpu_cap_units,
                    "safety_reserve_bytes": update.safety_reserve_bytes,
                    "disk_reserve_bytes": update.disk_reserve_bytes,
                },
                "previous_generation": before.generation,
                "generation": outcome.snapshot.generation,
                "memory_cap_bytes": outcome.snapshot.capacity.memory_cap_bytes,
                "cpu_cap_units": outcome.snapshot.capacity.cpu_cap_units,
                "memory_capacity_bytes": outcome.snapshot.capacity.memory_bytes,
                "cpu_capacity_units": outcome.snapshot.capacity.cpu_units,
                "disk_capacity_bytes": outcome.snapshot.disk_capacity_bytes,
                "reserved_memory_bytes": outcome.snapshot.reserved_memory_bytes,
                "reserved_cpu_units": outcome.snapshot.reserved_cpu_units,
            });
            let record = self
                .journal
                .append_event(None, "governor.policy_changed", &payload, now_ms())
                .map_err(state_err)?;
            self.publish_record(record);
        }
        drop(_guard);
        if outcome.changed {
            self.wake_engine();
        }
        Ok(json!({
            "governor": outcome.snapshot,
            "changed": outcome.changed,
            "policy": {
                "engine": self.policy_name(),
                "healthy": self.policy_healthy(),
            }
        }))
    }

    fn handle_session_set_priority(&self, request: &Request) -> Result<Value, RpcError> {
        reject_unknown_params(&request.params, &["session_id", "priority"])?;
        let session_id = require_string(&request.params, "session_id")?;
        let priority = require_string(&request.params, "priority")?;
        if !["low", "normal", "high", "critical"].contains(&priority.as_str()) {
            return Err(invalid(
                "priority must be one of: low, normal, high, critical",
            ));
        }
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        let (session, event) = self
            .journal
            .update_session_priority(&session_id, &priority, now)
            .map_err(state_err)?;
        self.publish_record(event);
        self.wake_engine();
        Ok(json!({"changed": true, "session": SessionView::from(session)}))
    }

    fn handle_events_prune(&self, request: &Request) -> Result<Value, RpcError> {
        reject_unknown_params(&request.params, &["older_than_ms"])?;
        let older_than_ms = match request.params.get("older_than_ms") {
            Some(v) => v
                .as_u64()
                .ok_or_else(|| invalid("param \"older_than_ms\" must be a non-negative integer"))?,
            None => return Err(invalid("missing required param \"older_than_ms\"")),
        };
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let removed = self
            .journal
            .prune_events(older_than_ms)
            .map_err(state_err)?;
        Ok(json!({
            "pruned": true,
            "older_than_ms": older_than_ms,
            "events_removed": removed,
        }))
    }

    fn handle_recovery_cleanup(&self) -> Result<Value, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let active = self
            .journal
            .count_active_sessions()
            .map_err(state_err)?;
        if active > 0 {
            return Err(RpcError::new(
                codes::INVALID_STATE,
                format!("refusing recovery.cleanup while {active} active session(s) exist"),
            ));
        }
        let report = hope_state::recovery::recover(
            &self.journal,
            now_ms(),
            &self.cancel_cleanup_options(),
        )
        .map_err(state_err)?;
        Ok(json!({"cleanup": report}))
    }

    fn handle_cache_gc(&self) -> Result<Value, RpcError> {
        let Some(cache) = &self.cache else {
            return Ok(json!({
                "enabled": false,
                "ran": false,
                "report": Value::Null,
                "stats": self.cache_report(),
            }));
        };
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let pressure = self.governor.snapshot().pressure;
        let report = cache
            .enforce_capacity(pressure, now_ms(), 64)
            .map_err(|e| RpcError::new(e.code(), format!("cache gc failed: {e}")))?;
        Ok(json!({
            "enabled": true,
            "ran": true,
            "report": report,
            "stats": self.cache_report(),
        }))
    }

    fn handle_governor_reset(&self) -> Result<Value, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.governor.snapshot();
        let outcome = self.governor.reset_policy().map_err(governor_err)?;
        if outcome.changed {
            let payload = json!({
                "changed": true,
                "reset": true,
                "previous_generation": before.generation,
                "generation": outcome.snapshot.generation,
            });
            let record = self
                .journal
                .append_event(None, "governor.policy_reset", &payload, now_ms())
                .map_err(state_err)?;
            self.publish_record(record);
        }
        drop(_guard);
        if outcome.changed {
            self.wake_engine();
        }
        Ok(json!({
            "governor": outcome.snapshot,
            "changed": outcome.changed,
            "policy": {"engine": self.policy_name(), "healthy": self.policy_healthy()},
        }))
    }

    fn handle_cache_stats(&self) -> Result<Value, RpcError> {
        Ok(self.cache_report())
    }

    fn handle_cache_clear(&self) -> Result<Value, RpcError> {
        let Some(cache) = &self.cache else {
            return Ok(json!({
                "enabled": false,
                "cleared": false,
                "entries_removed": 0,
                "bytes_freed": 0,
                "skipped_leased": [],
                "stats": self.cache_report(),
            }));
        };
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let report = cache.clear(now_ms()).map_err(|e| {
            RpcError::new(e.code(), format!("cache clear failed: {e}"))
        })?;
        Ok(json!({
            "enabled": true,
            "cleared": true,
            "entries_removed": report.evicted.len(),
            "bytes_freed": report.bytes_freed,
            "skipped_leased": report.skipped_leased,
            "stats": self.cache_report(),
        }))
    }

    fn handle_report_get(&self, request: &Request) -> Result<Value, RpcError> {
        let now = now_ms();
        let session_id = optional_string(&request.params, "session_id", 128)?;
        if let Some(session_id) = session_id {
            if session_id.is_empty() {
                return Err(invalid("session_id must not be empty"));
            }
            let session = self
                .journal
                .get_session(&session_id)
                .map_err(state_err)?
                .ok_or_else(|| not_found(&session_id))?;
            let events = self
                .journal
                .events_for_session(&session_id, 200)
                .map_err(state_err)?;
            let reservation = self
                .journal
                .active_reservation_for_session(&session_id)
                .map_err(state_err)?;
            let logs = self.log_view(&session_id);
            return Ok(json!({
                "kind": "session",
                "generated_at": now,
                "session": SessionView::from(session),
                "events": events,
                "reservation": reservation,
                "logs": logs,
            }));
        }
        let sessions = self
            .journal
            .list_sessions(&ListOptions {
                state: None,
                workspace_id: None,
                limit: 1000,
            })
            .map_err(state_err)?;
        let mut by_state = Map::new();
        let mut active = 0usize;
        for session in &sessions {
            if !session.state.is_terminal() {
                active += 1;
            }
            let key = session.state.as_str().to_string();
            let entry = by_state.entry(key).or_insert_with(|| json!(0));
            if let Some(count) = entry.as_u64() {
                *entry = json!(count + 1);
            }
        }
        let telemetry = self
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(json!({
            "kind": "summary",
            "generated_at": now,
            "coordinator_pid": self.coordinator_pid,
            "uptime_ms": now.saturating_sub(self.started_at_ms),
            "sessions": {
                "total": sessions.len(),
                "active": active,
                "by_state": by_state,
            },
            "governor": self.governor.snapshot(),
            "telemetry": telemetry,
            "latest_event_seq": self.journal.latest_event_seq().map_err(state_err)?,
            "policy": {
                "engine": self.policy_name(),
                "healthy": self.policy_healthy(),
            },
            "cache": self.cache_report(),
            "cancel": {
                "graceful_ms": self.cancel.graceful.as_millis() as u64,
                "kill_wait_ms": self.cancel.kill_wait.as_millis() as u64,
            }
        }))
    }

    fn build_subscribe_snapshot(
        &self,
        session_filter: Option<&str>,
        latest_seq: u64,
    ) -> Result<Value, RpcError> {
        let mut sessions = self
            .journal
            .list_sessions(&ListOptions {
                state: None,
                workspace_id: None,
                limit: SUBSCRIBE_SNAPSHOT_SESSION_LIMIT,
            })
            .map_err(state_err)?;
        if let Some(session_id) = session_filter {
            sessions.retain(|s| s.id == session_id);
        }
        let views: Vec<SessionView> = sessions.into_iter().map(SessionView::from).collect();
        Ok(json!({
            "sessions": views,
            "governor": self.governor.snapshot(),
            "latest_seq": latest_seq,
        }))
    }

    fn handle_subscribe(&self, request: &Request) -> Result<StreamReply, RpcError> {
        let _guard = self.ops_lock.lock().unwrap_or_else(|e| e.into_inner());
        let params = &request.params;
        let last_seq = match params.get("last_seq") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| invalid("param \"last_seq\" must be a non-negative integer"))?,
            ),
        };
        let session_filter = match params.get("session_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() && s.len() <= 128 => Some(s.clone()),
            Some(_) => {
                return Err(invalid(
                    "param \"session_id\" must be a non-empty string up to 128 bytes",
                ))
            }
        };

        // Register the live receiver while the ops lock prevents publishers,
        // then read the backlog up to the current sequence. No gap or dup.
        let receiver = self.events.subscribe();
        let latest_seq = self.journal.latest_event_seq().map_err(state_err)?;
        let mut backlog: Vec<Event> = Vec::new();
        let mut gap = false;
        let mut snapshot: Option<Value> = None;
        match last_seq {
            None => {
                snapshot = Some(self.build_subscribe_snapshot(session_filter.as_deref(), latest_seq)?);
            }
            Some(last) => {
                if last > latest_seq {
                    gap = true;
                    snapshot =
                        Some(self.build_subscribe_snapshot(session_filter.as_deref(), latest_seq)?);
                } else {
                    let page = self
                        .journal
                        .events_after(last, session_filter.as_deref(), REPLAY_LIMIT)
                        .map_err(state_err)?;
                    if page.truncated {
                        gap = true;
                        snapshot = Some(
                            self.build_subscribe_snapshot(session_filter.as_deref(), latest_seq)?,
                        );
                    } else {
                        backlog = page
                            .events
                            .into_iter()
                            .map(|record| {
                                Event::new(
                                    record.session_id,
                                    record.seq,
                                    record.kind,
                                    record.payload,
                                )
                            })
                            .collect();
                    }
                }
            }
        }

        let result = json!({
            "subscribed": true,
            "latest_seq": latest_seq,
            "gap": gap,
            "snapshot": snapshot,
        });
        let filter: Option<EventFilter> = session_filter.map(|session_id| {
            let filter: EventFilter = Box::new(move |event: &Event| {
                event.session_id.as_deref() == Some(session_id.as_str())
            });
            filter
        });
        Ok(StreamReply {
            result,
            backlog,
            receiver,
            filter,
        })
    }

    fn dispatch(&self, request: Request) -> HandlerOutcome {
        match request.method.as_str() {
            METHOD_HELLO => HandlerOutcome::Reply(self.handle_hello()),
            METHOD_SESSION_SUBMIT => HandlerOutcome::Reply(self.handle_submit(&request)),
            METHOD_SESSION_LIST => HandlerOutcome::Reply(self.handle_list(&request)),
            METHOD_SESSION_STATUS => HandlerOutcome::Reply(self.handle_status(&request)),
            METHOD_SESSION_PAUSE => HandlerOutcome::Reply(self.handle_pause(&request)),
            METHOD_SESSION_RESUME => HandlerOutcome::Reply(self.handle_resume(&request)),
            METHOD_SESSION_CANCEL => HandlerOutcome::Reply(self.handle_cancel(&request)),
            METHOD_GOVERNOR_SNAPSHOT => HandlerOutcome::Reply(self.handle_governor_snapshot()),
            METHOD_GOVERNOR_SET => HandlerOutcome::Reply(self.handle_governor_set(&request)),
            METHOD_TOOLCHAIN_REPORT => HandlerOutcome::Reply(Ok(crate::doctor::report(&self.toolchain))),
            METHOD_CACHE_STATS => HandlerOutcome::Reply(self.handle_cache_stats()),
            METHOD_CACHE_CLEAR => HandlerOutcome::Reply(self.handle_cache_clear()),
            METHOD_REPORT_GET => HandlerOutcome::Reply(self.handle_report_get(&request)),
            METHOD_EVENTS_SUBSCRIBE => HandlerOutcome::Stream(self.handle_subscribe(&request)),
            METHOD_PROJECT_PLAN => HandlerOutcome::Reply(self.handle_project_plan(&request)),
            METHOD_ARTIFACT_VERIFY => HandlerOutcome::Reply(self.handle_artifact_verify(&request)),
            METHOD_SESSION_SET_PRIORITY => HandlerOutcome::Reply(self.handle_session_set_priority(&request)),
            METHOD_EVENTS_PRUNE => HandlerOutcome::Reply(self.handle_events_prune(&request)),
            METHOD_RECOVERY_CLEANUP => HandlerOutcome::Reply(self.handle_recovery_cleanup()),
            METHOD_CACHE_GC => HandlerOutcome::Reply(self.handle_cache_gc()),
            METHOD_GOVERNOR_RESET => HandlerOutcome::Reply(self.handle_governor_reset()),
            other => HandlerOutcome::Reply(Err(RpcError::new(
                codes::UNKNOWN_METHOD,
                format!("unknown method {other:?}"),
            ))),
        }
    }
}

impl Handler for Core {
    fn handle(&self, request: Request) -> HandlerOutcome {
        let now = now_ms();
        self.touch_activity(now);
        self.dispatch(request)
    }
}
