//! In-process handler tests for the coordinator core: session validation,
//! dedupe/workspace lock, state controls, policy admission boundary, pressure
//! gating, cancellation with real processes, subscribe replay/gap/filter/slow
//! subscribers, and idle expiry.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use hope_adapters::ToolchainOverrides;
use hope_coordinator::core::{CancelSettings, Core, CoreOptions};
use hope_coordinator::{PolicyEngine, PolicyError, PolicyProposal, RustFallbackPolicy};
use hope_governor::{
    CapacityInputs, Governor, GovernorConfig, GovernorSnapshot, PressureSample,
};
use hope_ipc::{codes, Event, Handler, HandlerOutcome, Request, RpcError, StreamReply};
use hope_process::{live_identity, OwnedProcess, ProcessIdentity, SpawnSpec, StdioMode};
use hope_state::{
    encode_group_identity, EventRecord, Journal, SessionState,
};
use hope_telemetry::{
    CpuTelemetry, DiskTelemetry, MemoryPressureLevel, MemoryTelemetry, TelemetryCapabilities,
    TelemetrySnapshot,
};

struct TestCore {
    _state_dir: tempfile::TempDir,
    ws_root: tempfile::TempDir,
    journal: Arc<Journal>,
    governor: Arc<Governor>,
    core: Arc<Core>,
}

fn make_core_with(memory_cap: Option<u64>, safety_reserve: u64, cpu: Option<u32>, bus: usize) -> TestCore {
    let state_dir = tempfile::tempdir().unwrap();
    let ws_root = tempfile::tempdir().unwrap();
    let journal = Arc::new(Journal::open(&state_dir.path().join("journal.db")).unwrap());
    let config = GovernorConfig {
        memory_cap_bytes: memory_cap,
        safety_reserve_bytes: safety_reserve,
        cpu_cap_units: None,
        disk_reserve_bytes: 0,
        heavy_memory_percent: 25,
        ..GovernorConfig::default()
    };
    let inputs = CapacityInputs {
        physical_memory_bytes: None,
        non_build_demand_bytes: 0,
        cpu_units: cpu,
        disk_available_bytes: Some(100_000_000),
    };
    let governor = Arc::new(Governor::new(config, inputs));
    let fake_toolchain = repo_root().join("fixtures/fake-toolchain");
    let core = Arc::new(Core::new(
        journal.clone(),
        governor.clone(),
        None,
        CoreOptions {
            coordinator_pid: 4242,
            started_at_ms: 1_000,
            cancel: CancelSettings {
                graceful: Duration::from_millis(300),
                kill_wait: Duration::from_millis(1_500),
            },
            event_bus_capacity: bus,
            toolchain: ToolchainOverrides {
                android_sdk: Some(fake_toolchain.join("fake-sdk")),
                jdk_home: Some(fake_toolchain.join("fake-jdk")),
                apksigner: None,
                jarsigner: None,
                flutter: None,
            },
            verification_timeout: Duration::from_secs(10),
            ..CoreOptions::default()
        },
    ));
    TestCore {
        _state_dir: state_dir,
        ws_root,
        journal,
        governor,
        core,
    }
}

fn make_core() -> TestCore {
    make_core_with(Some(1_000_000), 0, Some(4), 32)
}

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .unwrap()
}

/// Recursively copies a fixture project (preserving executable bits).
pub fn copy_fixture_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = fs::symlink_metadata(&src).unwrap();
        if meta.is_dir() {
            copy_fixture_dir(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dst, fs::Permissions::from_mode(meta.permissions().mode()))
                .unwrap();
        }
    }
}

impl TestCore {
    /// Materializes a writable copy of the RN/Expo fixture project.
    fn workspace(&self, name: &str) -> String {
        let path = self.ws_root.path().join(name);
        copy_fixture_dir(&repo_root().join("fixtures/rn-expo-app"), &path);
        fs::canonicalize(path).unwrap().to_string_lossy().into_owned()
    }

    fn call(&self, id: &str, method: &str, params: Value) -> Result<Value, RpcError> {
        call(&self.core, id, method, params)
    }

    fn subscribe(&self, id: &str, params: Value) -> Result<StreamReply, RpcError> {
        match self.core.handle(Request::new(id, "events.subscribe", params)) {
            HandlerOutcome::Stream(result) => result,
            HandlerOutcome::Reply(other) => panic!("expected Stream outcome, got {other:?}"),
        }
    }

    fn submit(&self, id: &str, workspace: &str) -> Value {
        let result = self
            .call(
                id,
                "session.submit",
                json!({"workspace": workspace, "artifact": "apk"}),
            )
            .unwrap();
        result["session"].clone()
    }
}

fn call(core: &Core, id: &str, method: &str, params: Value) -> Result<Value, RpcError> {
    match core.handle(Request::new(id, method, params)) {
        HandlerOutcome::Reply(result) => result,
        HandlerOutcome::Stream(Ok(reply)) => Ok(reply.result),
        HandlerOutcome::Stream(Err(err)) => Err(err),
    }
}

fn session_id_of(session: &Value) -> String {
    session["id"].as_str().expect("session id").to_string()
}

fn telemetry_snapshot(
    total: u64,
    available: u64,
    pressure: MemoryPressureLevel,
    swap_used: u64,
    disk_available: u64,
) -> TelemetrySnapshot {
    TelemetrySnapshot {
        sampled_at_ms: 5_000,
        capabilities: TelemetryCapabilities {
            platform: "test".into(),
            memory: true,
            memory_pressure: true,
            swap: true,
            cpu: true,
            disk: true,
            notes: vec![],
        },
        memory: MemoryTelemetry {
            total_bytes: Some(total),
            available_bytes: Some(available),
            swap_used_bytes: Some(swap_used),
            swap_total_bytes: Some(swap_used.max(1)),
            pressure_level: Some(pressure),
            ..MemoryTelemetry::default()
        },
        cpu: CpuTelemetry {
            logical_cores: Some(8),
            ..CpuTelemetry::default()
        },
        disk: DiskTelemetry {
            path: "/".into(),
            filesystem: Some("apfs".into()),
            total_bytes: Some(100_000_000),
            available_bytes: Some(disk_available),
        },
        unknown_fields: vec![],
    }
}

fn collect_events(receiver: &std::sync::mpsc::Receiver<Event>, wait: Duration) -> Vec<Event> {
    let deadline = Instant::now() + wait;
    let mut out = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match receiver.recv_timeout(deadline - now) {
            Ok(event) => out.push(event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    out
}

#[test]
fn submit_validation_dedupe_list_status_and_session_controls() {
    let t = make_core();

    // hello advertises protocol and policy boundary.
    let hello = t.call("hello-1", "hello", json!({})).unwrap();
    assert_eq!(hello["protocol_version"], 1);
    assert_eq!(hello["server"], "hope-coordinator");
    assert_eq!(hello["policy"]["engine"], "rust-fallback");
    assert_eq!(hello["policy"]["healthy"], true);
    assert!(hello["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "events.subscribe"));

    // Param validation.
    assert_eq!(
        t.call("v1", "session.submit", json!({})).unwrap_err().code,
        codes::REQUEST_INVALID
    );
    let ws_a = t.workspace("a");
    let ws_b = t.workspace("b");
    let relative = Path::new("relative/does-not-need-to-exist");
    assert_eq!(
        t.call("v2", "session.submit", json!({"workspace": relative, "artifact": "apk"}))
            .unwrap_err()
            .code,
        codes::REQUEST_INVALID
    );
    let missing = t.ws_root.path().join("does-not-exist");
    assert_eq!(
        t.call("v3", "session.submit", json!({"workspace": missing, "artifact": "apk"}))
            .unwrap_err()
            .code,
        codes::UNSUPPORTED_PROJECT
    );
    let file_path = t.ws_root.path().join("file.txt");
    fs::write(&file_path, b"x").unwrap();
    assert_eq!(
        t.call("v4", "session.submit", json!({"workspace": file_path, "artifact": "apk"}))
            .unwrap_err()
            .code,
        codes::UNSUPPORTED_PROJECT
    );
    assert_eq!(
        t.call("v5", "session.submit", json!({"workspace": ws_a, "artifact": "zip"}))
            .unwrap_err()
            .code,
        codes::REQUEST_INVALID
    );
    assert_eq!(
        t.call(
            "v6",
            "session.submit",
            json!({"workspace": ws_a, "artifact": "apk", "priority": "urgent"})
        )
        .unwrap_err()
        .code,
        codes::REQUEST_INVALID
    );

    // Valid submission.
    let created = t
        .call(
            "req-a",
            "session.submit",
            json!({
                "workspace": ws_a,
                "artifact": "apk",
                "priority": "normal",
                "framework": "expo",
                "variant": "debug",
                "mode": "test",
                "toolchain_fingerprint": "tc-1"
            }),
        )
        .unwrap();
    assert_eq!(created["deduplicated"], false);
    let s1 = session_id_of(&created["session"]);
    assert_eq!(created["session"]["state"], "QUEUED");
    assert_eq!(created["session"]["generation"], 2);
    assert_eq!(created["session"]["request_id"], "req-a");
    assert_eq!(created["session"]["workspace_id"], ws_a);
    assert_eq!(created["session"]["spec"]["artifact"], "apk");
    assert_eq!(created["session"]["spec"]["framework"], "expo");
    assert_eq!(created["session"]["spec"]["toolchain_fingerprint"], "tc-1");

    // Status carries journaled events, monotonic sequences.
    let status = t.call("st-1", "session.status", json!({"session_id": s1})).unwrap();
    assert_eq!(status["session"]["id"], s1);
    assert!(status["reservation"].is_null());
    let events = status["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["type"], "session.created");
    assert_eq!(events[1]["type"], "session.state_changed");
    assert_eq!(events[1]["payload"]["from"], "SUBMITTED");
    assert_eq!(events[1]["payload"]["to"], "VALIDATING");
    assert_eq!(events[2]["payload"]["to"], "QUEUED");
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));

    // Duplicate request id returns the existing session even with new params.
    let dup = t
        .call(
            "req-a",
            "session.submit",
            json!({"workspace": ws_b, "artifact": "aab"}),
        )
        .unwrap();
    assert_eq!(dup["deduplicated"], true);
    assert_eq!(session_id_of(&dup["session"]), s1);
    let list = t.call("l0", "session.list", json!({})).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);

    // Workspace lock: a different request id on the same workspace is rejected.
    let busy = t
        .call("req-a2", "session.submit", json!({"workspace": ws_a, "artifact": "apk"}))
        .unwrap_err();
    assert_eq!(busy.code, codes::WORKSPACE_BUSY);
    assert_eq!(busy.data.unwrap()["session_id"], s1);

    // Second workspace works; listing/filtering.
    let s2 = session_id_of(&t.submit("req-b", &ws_b));
    let list = t.call("l1", "session.list", json!({})).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 2);
    let queued = t
        .call("l2", "session.list", json!({"state": "QUEUED"}))
        .unwrap();
    assert_eq!(queued["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(
        t.call("l3", "session.list", json!({"state": "RUNNING"}))
            .unwrap()["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let by_ws = t
        .call("l4", "session.list", json!({"workspace": ws_a}))
        .unwrap();
    assert_eq!(by_ws["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(by_ws["sessions"][0]["id"], s1);
    assert_eq!(
        t.call("l5", "session.list", json!({"limit": 1})).unwrap()["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        t.call("l6", "session.list", json!({"state": "BOGUS"}))
            .unwrap_err()
            .code,
        codes::REQUEST_INVALID
    );
    assert_eq!(
        t.call("l7", "session.status", json!({"session_id": "nope"}))
            .unwrap_err()
            .code,
        codes::SESSION_NOT_FOUND
    );
    assert_eq!(
        t.call("l8", "report.get", json!({"session_id": "nope"}))
            .unwrap_err()
            .code,
        codes::SESSION_NOT_FOUND
    );
    assert_eq!(
        t.call("m1", "no.such.method", json!({})).unwrap_err().code,
        codes::UNKNOWN_METHOD
    );

    // pause / resume / cancel semantics.
    let paused = t.call("p1", "session.pause", json!({"session_id": s1})).unwrap();
    assert_eq!(paused["session"]["state"], "PAUSED");
    assert_eq!(paused["changed"], true);
    assert_eq!(paused["session"]["generation"], 3);
    let paused_again = t.call("p2", "session.pause", json!({"session_id": s1})).unwrap();
    assert_eq!(paused_again["changed"], false);
    assert_eq!(paused_again["session"]["generation"], 3);
    let resumed = t.call("p3", "session.resume", json!({"session_id": s1})).unwrap();
    assert_eq!(resumed["session"]["state"], "QUEUED");
    assert_eq!(resumed["changed"], true);
    assert_eq!(
        t.call("p4", "session.resume", json!({"session_id": s1}))
            .unwrap_err()
            .code,
        codes::INVALID_STATE
    );
    t.call("p5", "session.pause", json!({"session_id": s1})).unwrap();
    let cancelled = t.call("c1", "session.cancel", json!({"session_id": s1})).unwrap();
    assert_eq!(cancelled["session"]["state"], "CANCELLED");
    assert!(cancelled["cleanup"].is_null());
    let cancelled_again = t.call("c2", "session.cancel", json!({"session_id": s1})).unwrap();
    assert_eq!(cancelled_again["session"]["state"], "CANCELLED");
    assert_eq!(
        t.call("p6", "session.resume", json!({"session_id": s1}))
            .unwrap_err()
            .code,
        codes::INVALID_STATE
    );
    assert_eq!(
        t.call("p7", "session.pause", json!({"session_id": s1}))
            .unwrap_err()
            .code,
        codes::INVALID_STATE
    );

    // Cancelling released the workspace lock.
    let s3 = session_id_of(&t.submit("req-a3", &ws_a));
    assert_ne!(s3, s1);
    assert_ne!(s3, s2);

    // governor.snapshot + report.get.
    let snap = t.call("g1", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["pressure"], "normal");
    assert_eq!(snap["governor"]["capacity"]["memory_bytes"], 1_000_000);
    assert_eq!(snap["governor"]["reserved_memory_bytes"], 0);
    assert_eq!(snap["governor"]["admission"]["heavy"], "allowed");
    assert!(snap["telemetry"].is_null());
    assert_eq!(snap["policy"]["engine"], "rust-fallback");

    let summary = t.call("r1", "report.get", json!({})).unwrap();
    assert_eq!(summary["kind"], "summary");
    assert_eq!(summary["sessions"]["total"], 3);
    assert_eq!(summary["sessions"]["active"], 2);
    assert_eq!(summary["sessions"]["by_state"]["CANCELLED"], 1);
    assert_eq!(summary["sessions"]["by_state"]["QUEUED"], 2);
    assert!(summary["latest_event_seq"].as_u64().unwrap() > 0);
    let session_report = t.call("r2", "report.get", json!({"session_id": s1})).unwrap();
    assert_eq!(session_report["kind"], "session");
    assert_eq!(session_report["session"]["id"], s1);
    let report_kinds: Vec<String> = session_report["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(report_kinds.iter().filter(|k| *k == "session.state_changed").count(), 6);
}

fn apply_proposal(
    t: &TestCore,
    candidate: &str,
    session_id: &str,
    memory: u64,
    cpu: u32,
    generation: Option<u64>,
) -> Result<Value, RpcError> {
    let generation = generation.unwrap_or_else(|| t.governor.snapshot().generation);
    t.core.apply_policy_proposal(PolicyProposal {
        snapshot_generation: generation,
        candidate_id: candidate.to_string(),
        session_id: session_id.to_string(),
        memory_bytes: memory,
        cpu_units: cpu,
        disk_bytes: 0,
    })
}

struct StaticProposalPolicy {
    session_id: String,
    memory_bytes: u64,
}

impl PolicyEngine for StaticProposalPolicy {
    fn name(&self) -> &'static str {
        "static-test-policy"
    }

    fn propose(
        &self,
        snapshot: &GovernorSnapshot,
        _candidates: &[hope_coordinator::PolicyCandidate],
    ) -> Result<Vec<PolicyProposal>, PolicyError> {
        Ok(vec![PolicyProposal {
            snapshot_generation: snapshot.generation,
            candidate_id: "static-1".into(),
            session_id: self.session_id.clone(),
            memory_bytes: self.memory_bytes,
            cpu_units: 1,
            disk_bytes: 0,
        }])
    }
}

#[test]
fn policy_admission_rejects_stale_generations_and_over_budget() {
    let t = make_core();
    let ws_a = t.workspace("a");
    let ws_b = t.workspace("b");
    let ws_c = t.workspace("c");
    let s1 = session_id_of(&t.submit("req-s1", &ws_a));
    let s2 = session_id_of(&t.submit("req-s2", &ws_b));
    let s3 = session_id_of(&t.submit("req-s3", &ws_c));
    let gen0 = t.governor.snapshot().generation;

    // Valid admission.
    let admitted = apply_proposal(&t, "cand-1", &s1, 200_000, 1, Some(gen0)).unwrap();
    assert_eq!(admitted["session"]["state"], "RESERVED");
    assert_eq!(admitted["reservation"]["state"], "active");
    assert_eq!(admitted["reservation"]["memory_bytes"], 200_000);
    assert_eq!(admitted["reservation"]["heavy"], false);
    let reservation_id = admitted["reservation"]["id"].as_str().unwrap().to_string();
    assert!(reservation_id.starts_with("rs-"));
    assert_eq!(admitted["governor"]["reserved_memory_bytes"], 200_000);
    assert_eq!(admitted["governor"]["generation"], gen0 + 1);
    assert_eq!(
        t.journal
            .active_reservation_for_session(&s1)
            .unwrap()
            .unwrap()
            .id,
        reservation_id
    );

    // Stale snapshot generation is rejected with the current generation reported.
    let current_gen = t.governor.snapshot().generation;
    let stale = apply_proposal(&t, "cand-2", &s2, 100_000, 1, Some(gen0)).unwrap_err();
    assert_eq!(stale.code, codes::STALE_SNAPSHOT);
    assert_eq!(stale.data.unwrap()["current"], current_gen);
    assert_eq!(
        t.journal.get_session(&s2).unwrap().unwrap().state,
        SessionState::Queued
    );
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 200_000);

    // Over budget: rejected with no partial reservation or events.
    let seq_before = t.journal.latest_event_seq().unwrap();
    let over = apply_proposal(&t, "cand-2b", &s2, 900_000, 1, Some(current_gen)).unwrap_err();
    assert_eq!(over.code, codes::BUDGET_INSUFFICIENT);
    assert_eq!(t.journal.latest_event_seq().unwrap(), seq_before);
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 200_000);
    assert_eq!(t.journal.active_reservations().unwrap().len(), 1);

    // Fits exactly within remaining headroom (800_000).
    let s2_admitted = apply_proposal(&t, "cand-3", &s2, 500_000, 1, None).unwrap();
    assert_eq!(s2_admitted["session"]["state"], "RESERVED");
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 700_000);

    // s3 can't fit in the remaining 300_000.
    let over3 = apply_proposal(&t, "cand-4", &s3, 400_000, 0, None).unwrap_err();
    assert_eq!(over3.code, codes::BUDGET_INSUFFICIENT);
    assert_eq!(
        t.journal.get_session(&s3).unwrap().unwrap().state,
        SessionState::Queued
    );

    // Proposal for an already reserved session is rejected.
    let again = apply_proposal(&t, "cand-5", &s2, 100_000, 1, None).unwrap_err();
    assert_eq!(again.code, codes::INVALID_STATE);
    // Unknown session.
    let missing = apply_proposal(&t, "cand-6", "s-missing", 100_000, 1, None).unwrap_err();
    assert_eq!(missing.code, codes::SESSION_NOT_FOUND);
    // Invalid demand (zero memory) is rejected by the governor and rolled back.
    let zero = apply_proposal(&t, "cand-7", &s3, 0, 0, None).unwrap_err();
    assert_eq!(zero.code, codes::REQUEST_INVALID);
    assert_eq!(
        t.journal.get_session(&s3).unwrap().unwrap().state,
        SessionState::Queued
    );
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 700_000);

    // Cancelling a RESERVED session releases the reservation in governor + journal.
    let cancelled = t
        .call("cancel-s1", "session.cancel", json!({"session_id": s1}))
        .unwrap();
    assert_eq!(cancelled["session"]["state"], "CANCELLED");
    assert!(cancelled["cleanup"].is_null());
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 500_000);
    let active = t.journal.active_reservations().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].session_id, s2);
    let status = t.call("status-s1", "session.status", json!({"session_id": s1})).unwrap();
    assert!(status["reservation"].is_null());
    let released_events: Vec<&Value> = status["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "reservation.released")
        .collect();
    assert_eq!(released_events.len(), 1);
    assert_eq!(released_events[0]["payload"]["reason"], "cancelled");

    // Cancel s2 too -> ledger back to zero.
    t.call("cancel-s2", "session.cancel", json!({"session_id": s2}))
        .unwrap();
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 0);
    assert!(t.journal.active_reservations().unwrap().is_empty());
    assert_eq!(t.governor.snapshot().admission.light, "allowed");

    // Policy worker health closes admission until explicit fallback recovery.
    t.core.set_policy_healthy(false);
    let plan_err = t.core.plan_with_policy().unwrap_err();
    assert_eq!(plan_err.code, codes::POLICY_UNAVAILABLE);
    let blocked = apply_proposal(&t, "cand-8", &s3, 100_000, 1, None).unwrap_err();
    assert_eq!(blocked.code, codes::POLICY_UNAVAILABLE);
    t.core.set_policy_healthy(true);
    // Rust-only fallback is conservative: it proposes nothing.
    assert!(t.core.plan_with_policy().unwrap().is_empty());
    let rust_fallback = RustFallbackPolicy;
    assert!(rust_fallback
        .propose(&t.governor.snapshot(), &[])
        .unwrap()
        .is_empty());

    // Boundary hook: an installed engine proposes, Rust still validates the generation.
    t.core.install_policy_engine(Box::new(StaticProposalPolicy {
        session_id: s3.clone(),
        memory_bytes: 100_000,
    }));
    assert_eq!(t.core.policy_name(), "static-test-policy");
    let proposals = t.core.plan_with_policy().unwrap();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].snapshot_generation, t.governor.snapshot().generation);
    let applied = t.core.apply_policy_proposal(proposals[0].clone()).unwrap();
    assert_eq!(applied["session"]["state"], "RESERVED");
    assert_eq!(applied["candidate_id"], "static-1");
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 100_000);

    let ws_d = t.workspace("d");
    let s4 = session_id_of(&t.submit("req-s4", &ws_d));
    t.core.install_policy_engine(Box::new(StaticProposalPolicy {
        session_id: s4.clone(),
        memory_bytes: 50_000,
    }));
    let proposals = t.core.plan_with_policy().unwrap();
    let applied = t.core.apply_policy_proposal(proposals[0].clone()).unwrap();
    assert_eq!(applied["session"]["state"], "RESERVED");
}

#[test]
fn pressure_states_gate_admission_by_class_and_emit_events() {
    let t = make_core();
    let reply = t.subscribe("sub-1", json!({})).unwrap();
    assert_eq!(reply.result["subscribed"], true);
    let receiver = reply.receiver;

    // Normal sample: no transition, no event.
    let normal = PressureSample {
        os_level: Some(MemoryPressureLevel::Normal),
        available_bytes: Some(80),
        total_bytes: Some(100),
        swap_used_bytes: Some(0),
    };
    let u = t.core.observe_pressure(normal.clone()).unwrap();
    assert!(!u.changed);
    assert!(!u.unknown);
    assert_eq!(u.state.as_str(), "normal");
    let gen_after_normal = u.generation;
    assert_eq!(receiver.try_recv().is_err(), true);

    // Two consecutive critical samples escalate Normal -> Critical.
    let critical = PressureSample {
        os_level: Some(MemoryPressureLevel::Critical),
        available_bytes: Some(80),
        total_bytes: Some(100),
        swap_used_bytes: Some(0),
    };
    let u1 = t.core.observe_pressure(critical.clone()).unwrap();
    assert!(!u1.changed);
    assert_eq!(u1.state.as_str(), "normal");
    let u2 = t.core.observe_pressure(critical).unwrap();
    assert!(u2.changed);
    assert_eq!(u2.previous.as_str(), "normal");
    assert_eq!(u2.state.as_str(), "critical");
    assert!(u2.generation > gen_after_normal);
    let event = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(event.kind, "governor.pressure_changed");
    assert!(event.session_id.is_none());
    assert_eq!(event.payload["state"], "critical");
    assert_eq!(event.payload["previous"], "normal");
    assert_eq!(event.payload["generation"], u2.generation);
    let journal_global = t.journal.events_after(0, None, 100).unwrap();
    assert_eq!(
        journal_global
            .events
            .iter()
            .filter(|e| e.kind == "governor.pressure_changed")
            .count(),
        1
    );
    assert_eq!(journal_global.events.last().unwrap().seq, event.sequence);

    // Critical closes all admission.
    let snap = t.call("g1", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["pressure"], "critical");
    assert_eq!(snap["governor"]["admission"]["light"], "closed");
    assert_eq!(snap["governor"]["admission"]["heavy"], "closed");
    assert_eq!(snap["governor"]["admission"]["maintenance_deferred"], true);
    let ws_a = t.workspace("a");
    let s_crit = session_id_of(&t.submit("req-crit", &ws_a));
    let blocked = apply_proposal(&t, "c1", &s_crit, 1_000, 0, None).unwrap_err();
    assert_eq!(blocked.code, codes::PRESSURE_WAIT);
    assert_eq!(
        t.journal.get_session(&s_crit).unwrap().unwrap().state,
        SessionState::Queued
    );

    // Drain the session.submit events published while Critical was active.
    while receiver.try_recv().is_ok() {}
    // 10 stable normal samples step down one level to High (with an event).
    for i in 0..9 {
        let u = t.core.observe_pressure(normal.clone()).unwrap();
        assert_eq!(u.state.as_str(), "critical", "sample {i}");
        assert!(!u.changed);
    }
    let u = t.core.observe_pressure(normal.clone()).unwrap();
    assert!(u.changed);
    assert_eq!(u.state.as_str(), "high");
    let event = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(event.payload["state"], "high");
    assert_eq!(event.payload["previous"], "critical");

    let snap = t.call("g2", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["pressure"], "high");
    assert_eq!(snap["governor"]["admission"]["heavy"], "closed");
    assert_eq!(snap["governor"]["admission"]["light"], "allowed");
    assert_eq!(snap["governor"]["admission"]["maintenance_deferred"], true);
    // Heavy (300_000 > 25% of 1_000_000) blocked in High; light allowed.
    let heavy_blocked = apply_proposal(&t, "c2", &s_crit, 300_000, 1, None).unwrap_err();
    assert_eq!(heavy_blocked.code, codes::PRESSURE_WAIT);
    let light_ok = apply_proposal(&t, "c3", &s_crit, 100_000, 0, None).unwrap();
    assert_eq!(light_ok["session"]["state"], "RESERVED");

    // 10 stable normal samples -> Elevated.
    for _ in 0..10 {
        t.core.observe_pressure(normal.clone()).unwrap();
    }
    let snap = t.call("g3", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["pressure"], "elevated");
    assert_eq!(snap["governor"]["admission"]["heavy"], "reduced");
    assert_eq!(snap["governor"]["admission"]["maintenance_deferred"], false);

    let ws_b = t.workspace("b");
    let ws_c = t.workspace("c");
    let ws_d = t.workspace("d");
    let s_b = session_id_of(&t.submit("req-b", &ws_b));
    let s_c = session_id_of(&t.submit("req-c", &ws_c));
    let s_d = session_id_of(&t.submit("req-d", &ws_d));
    // Elevated allows one heavy admission while none is active...
    let first_heavy = apply_proposal(&t, "c4", &s_b, 300_000, 1, None).unwrap();
    assert_eq!(first_heavy["reservation"]["heavy"], true);
    // ...but a second heavy is reduced away.
    let second_heavy = apply_proposal(&t, "c5", &s_c, 260_000, 1, None).unwrap_err();
    assert_eq!(second_heavy.code, codes::PRESSURE_WAIT);
    // Light work still fits if budget allows (600k reserved, 400k free).
    let light_c = apply_proposal(&t, "c6", &s_c, 50_000, 0, None).unwrap();
    assert_eq!(light_c["reservation"]["heavy"], false);
    // Under Elevated a demand above the heavy threshold is reduced away.
    let heavy_blocked_d = apply_proposal(&t, "c7", &s_d, 400_000, 0, None).unwrap_err();
    assert_eq!(heavy_blocked_d.code, codes::PRESSURE_WAIT);

    // 10 more normal samples -> Normal.
    for _ in 0..10 {
        t.core.observe_pressure(normal.clone()).unwrap();
    }
    let snap = t.call("g4", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["pressure"], "normal");
    assert_eq!(snap["governor"]["admission"]["heavy"], "allowed");

    // Disk telemetry updates headroom/Capacity; latest telemetry is exposed.
    let telemetry = telemetry_snapshot(100, 80, MemoryPressureLevel::Normal, 0, 5_000_000);
    let update = t.core.record_telemetry(telemetry.clone()).unwrap();
    assert!(!update.changed);
    let snap = t.call("g5", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["governor"]["disk_available_bytes"], 5_000_000);
    assert_eq!(snap["governor"]["disk_capacity_bytes"], 5_000_000);
    assert_eq!(snap["telemetry"]["sampled_at_ms"], 5_000);
    assert_eq!(snap["telemetry"]["capabilities"]["platform"], "test");

    // Unknown sensors leave state unchanged and are reported as unknown.
    let gen_before = t.governor.snapshot().generation;
    let unknown = PressureSample {
        os_level: None,
        available_bytes: None,
        total_bytes: None,
        swap_used_bytes: None,
    };
    let u = t.core.observe_pressure(unknown).unwrap();
    assert!(u.unknown);
    assert!(!u.changed);
    assert_eq!(u.state.as_str(), "normal");
    assert_eq!(t.governor.snapshot().generation, gen_before);
}

#[test]
fn cancel_running_session_terminates_verified_process_and_releases_reservation() {
    let t = make_core_with(Some(5_000_000), 0, Some(4), 32);
    let ws = t.workspace("run");

    // ---- verified owned process is terminated, reservation released ----
    let s1 = session_id_of(&t.submit("req-run", &ws));
    apply_proposal(&t, "cand-run", &s1, 200_000, 1, None).unwrap();
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 200_000);
    let owned = OwnedProcess::spawn(
        &SpawnSpec::new("/bin/sleep")
            .arg("30")
            .stdout(StdioMode::Null),
    )
    .unwrap();
    let identity = owned.identity().clone();
    let row = t.journal.record_process_pending(&s1, hope_telemetry::now_ms()).unwrap();
    t.journal
        .record_process_spawned(
            row.id,
            identity.pid,
            &identity.encode(),
            &encode_group_identity(owned.pgid()),
            hope_telemetry::now_ms(),
        )
        .unwrap();
    t.journal
        .transition_session(
            &s1,
            SessionState::Running,
            "session.state_changed",
            json!({}),
            hope_telemetry::now_ms(),
        )
        .unwrap();
    // Journal has the running transition; the event stream baseline starts here.
    let baseline = t.journal.latest_event_seq().unwrap();
    let reply = t
        .subscribe("sub-run", json!({"last_seq": baseline}))
        .unwrap();
    assert_eq!(reply.result["gap"], false);

    let started = Instant::now();
    let cancelled = t.call("cancel-run", "session.cancel", json!({"session_id": s1})).unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(cancelled["session"]["state"], "CANCELLED");
    assert_eq!(cancelled["cleanup"]["confirmed"], true);
    assert_eq!(cancelled["cleanup"]["processes"][0]["outcome"], "terminated");
    assert_eq!(cancelled["cleanup"]["processes"][0]["pid"], identity.pid);
    assert!(live_identity(identity.pid).is_none(), "owned process must be dead");
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 0);
    assert!(t.journal.active_reservations().unwrap().is_empty());
    assert_eq!(
        t.journal.get_session(&s1).unwrap().unwrap().state,
        SessionState::Cancelled
    );

    // Published events and journaled events match, monotonic and complete.
    let published = collect_events(&reply.receiver, Duration::from_millis(300));
    let journaled: Vec<EventRecord> = t
        .journal
        .events_after(baseline, None, 100)
        .unwrap()
        .events;
    assert_eq!(published.len(), journaled.len());
    for (event, record) in published.iter().zip(journaled.iter()) {
        assert_eq!(event.sequence, record.seq);
        assert_eq!(event.kind, record.kind);
    }
    let kinds: Vec<&str> = published.iter().map(|e| e.kind.as_str()).collect();
    assert!(kinds.contains(&"session.state_changed"));
    assert!(kinds.contains(&"process.reconciliation"));
    assert!(kinds.contains(&"reservation.released"));
    let transitions: Vec<(&str, &str)> = published
        .iter()
        .filter(|e| e.kind == "session.state_changed")
        .map(|e| {
            (
                e.payload["from"].as_str().unwrap(),
                e.payload["to"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        transitions,
        vec![("RUNNING", "CANCELLING"), ("CANCELLING", "CANCELLED")]
    );
    // Cancelling again is idempotent.
    let again = t.call("cancel-run-2", "session.cancel", json!({"session_id": s1})).unwrap();
    assert_eq!(again["session"]["state"], "CANCELLED");
    assert!(again["cleanup"].is_null());
    drop(owned);

    // ---- spawn/journal gap: pending row without pid -> cleanup unconfirmed ----
    let ws2 = t.workspace("gap");
    let s2 = session_id_of(&t.submit("req-gap", &ws2));
    apply_proposal(&t, "cand-gap", &s2, 100_000, 0, None).unwrap();
    t.journal
        .transition_session(
            &s2,
            SessionState::Running,
            "session.state_changed",
            json!({}),
            hope_telemetry::now_ms(),
        )
        .unwrap();
    t.journal.record_process_pending(&s2, hope_telemetry::now_ms()).unwrap();
    let cancelled = t.call("cancel-gap", "session.cancel", json!({"session_id": s2})).unwrap();
    assert_eq!(cancelled["session"]["state"], "FAILED");
    assert_eq!(cancelled["cleanup"]["confirmed"], false);
    assert_eq!(cancelled["cleanup"]["processes"][0]["outcome"], "pending_spawn_gap");
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 0);
    assert!(t.journal.active_reservations().unwrap().is_empty());
    let events = t.call("st-gap", "session.status", json!({"session_id": s2})).unwrap();
    assert!(events["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "session.state_changed"
            && e["payload"]["to"] == "FAILED"
            && e["payload"]["reason"] == "cleanup_unconfirmed"));

    // ---- PID reuse: identity mismatch is reported, unrelated process survives ----
    let ws3 = t.workspace("reuse");
    let s3 = session_id_of(&t.submit("req-reuse", &ws3));
    apply_proposal(&t, "cand-reuse", &s3, 100_000, 0, None).unwrap();
    let unrelated = OwnedProcess::spawn(
        &SpawnSpec::new("/bin/sleep")
            .arg("30")
            .stdout(StdioMode::Null),
    )
    .unwrap();
    let actual = unrelated.identity().clone();
    let fake = ProcessIdentity::new(actual.pid, actual.start_time_us.wrapping_add(77));
    let row = t.journal.record_process_pending(&s3, hope_telemetry::now_ms()).unwrap();
    t.journal
        .record_process_spawned(
            row.id,
            actual.pid,
            &fake.encode(),
            &encode_group_identity(unrelated.pgid()),
            hope_telemetry::now_ms(),
        )
        .unwrap();
    t.journal
        .transition_session(
            &s3,
            SessionState::Running,
            "session.state_changed",
            json!({}),
            hope_telemetry::now_ms(),
        )
        .unwrap();
    let cancelled = t.call("cancel-reuse", "session.cancel", json!({"session_id": s3})).unwrap();
    assert_eq!(cancelled["session"]["state"], "CANCELLED");
    assert_eq!(cancelled["cleanup"]["confirmed"], true);
    assert_eq!(cancelled["cleanup"]["processes"][0]["outcome"], "identity_mismatch");
    assert_eq!(
        live_identity(actual.pid),
        Some(actual.clone()),
        "unrelated process must not be signalled"
    );
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 0);
    drop(unrelated);
    assert!(live_identity(actual.pid).is_none());
}

#[test]
fn subscribe_replay_gap_filter_and_slow_subscriber() {
    let t = make_core();
    let ws_a = t.workspace("a");
    let ws_b = t.workspace("b");
    let ws_c = t.workspace("c");

    // Fresh subscribe: snapshot, no replay.
    let first = t.subscribe("sub-0", json!({})).unwrap();
    assert_eq!(first.result["subscribed"], true);
    assert_eq!(first.result["gap"], false);
    assert_eq!(first.result["latest_seq"], 0);
    assert_eq!(first.result["snapshot"]["sessions"].as_array().unwrap().len(), 0);
    assert!(first.backlog.is_empty());
    let live = first.receiver;

    let s_a = session_id_of(&t.submit("req-a", &ws_a)); // events seq 1..3
    let received = collect_events(&live, Duration::from_millis(200));
    assert_eq!(received.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(received.iter().all(|e| e.session_id.as_deref() == Some(s_a.as_str())));

    // Replay from last_seq = 2: only event 3 from backlog, then live events.
    let replayed = t.subscribe("sub-1", json!({"last_seq": 2})).unwrap();
    assert_eq!(replayed.result["gap"], false);
    assert!(replayed.result["snapshot"].is_null());
    assert_eq!(replayed.result["latest_seq"], 3);
    assert_eq!(replayed.backlog.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![3]);
    let _s_b = session_id_of(&t.submit("req-b", &ws_b)); // events seq 4..6
    let live_b = collect_events(&replayed.receiver, Duration::from_millis(200));
    assert_eq!(live_b.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![4, 5, 6]);

    // Filtered subscription: backlog and live events limited to one session.
    let filtered = t
        .subscribe("sub-2", json!({"last_seq": 0, "session_id": s_a}))
        .unwrap();
    assert_eq!(filtered.result["gap"], false);
    assert_eq!(
        filtered.backlog.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(filtered.backlog.iter().all(|e| e.session_id.as_deref() == Some(s_a.as_str())));
    let filter = filtered.filter.as_ref().expect("filter installed");
    let _s_c = session_id_of(&t.submit("req-c", &ws_c)); // events seq 7..9
    // The bus delivers everything to the receiver; the filter drops other sessions.
    let unfiltered_live = collect_events(&filtered.receiver, Duration::from_millis(200));
    assert_eq!(unfiltered_live.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![7, 8, 9]);
    assert!(unfiltered_live.iter().all(|e| !filter(e)), "other session filtered out");
    // The original unfiltered live subscriber saw every session's events in order.
    let live_rest = collect_events(&live, Duration::from_millis(100));
    assert_eq!(
        live_rest.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![4, 5, 6, 7, 8, 9]
    );
    // A session-scoped event for s_a passes the filter.
    t.call("pause-a", "session.pause", json!({"session_id": s_a})).unwrap();
    let s_a_events: Vec<Event> = collect_events(&filtered.receiver, Duration::from_millis(200));
    assert!(!s_a_events.is_empty());
    assert!(s_a_events.iter().all(filter));
    assert!(s_a_events.iter().all(|e| e.session_id.as_deref() == Some(s_a.as_str())));

    // Invalid subscribe params.
    assert_eq!(
        t.subscribe("sub-bad1", json!({"last_seq": "x"})).unwrap_err().code,
        codes::REQUEST_INVALID
    );
    assert_eq!(
        t.subscribe("sub-bad2", json!({"session_id": 5})).unwrap_err().code,
        codes::REQUEST_INVALID
    );
    assert_eq!(
        t.subscribe("sub-bad3", json!({"session_id": ""})).unwrap_err().code,
        codes::REQUEST_INVALID
    );

    // Gap detection: > REPLAY_LIMIT events after last_seq => snapshot instead of backlog.
    let start_seq = t.journal.latest_event_seq().unwrap();
    for i in 0..600u64 {
        t.journal
            .append_event(Some(&s_a), "test.tick", &json!({"i": i}), 50_000 + i)
            .unwrap();
    }
    let latest = t.journal.latest_event_seq().unwrap();
    assert_eq!(latest, start_seq + 600);
    let gap = t.subscribe("sub-gap", json!({"last_seq": start_seq})).unwrap();
    assert_eq!(gap.result["gap"], true);
    assert!(gap.backlog.is_empty(), "gap replay must use snapshot, not partial backlog");
    let snapshot = &gap.result["snapshot"];
    assert_eq!(snapshot["latest_seq"], latest);
    assert_eq!(snapshot["sessions"].as_array().unwrap().len(), 3);
    assert!(snapshot["governor"]["generation"].is_u64());
    // Filtered snapshot only includes the requested session.
    let gap_filtered = t
        .subscribe("sub-gap-f", json!({"last_seq": start_seq, "session_id": s_a}))
        .unwrap();
    assert_eq!(gap_filtered.result["gap"], true);
    assert_eq!(
        gap_filtered.result["snapshot"]["sessions"].as_array().unwrap().len(),
        1
    );
    // Replay near the tail succeeds without a gap.
    let tail = t.subscribe("sub-tail", json!({"last_seq": latest - 5})).unwrap();
    assert_eq!(tail.result["gap"], false);
    assert_eq!(
        tail.backlog.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![latest - 4, latest - 3, latest - 2, latest - 1, latest]
    );
    // Client ahead of the journal gets a resync snapshot.
    let ahead = t.subscribe("sub-ahead", json!({"last_seq": latest + 100})).unwrap();
    assert_eq!(ahead.result["gap"], true);
    assert!(ahead.result["snapshot"].is_object());

    // ---- slow subscriber: tiny bounded queue, never blocks the publisher ----
    let slow_core = make_core_with(Some(1_000_000), 0, Some(4), 2);
    let slow = slow_core.subscribe("slow-0", json!({})).unwrap();
    let started = Instant::now();
    let w1 = slow_core.workspace("w1");
    let w2 = slow_core.workspace("w2");
    let w3 = slow_core.workspace("w3");
    for (i, ws) in [w1, w2, w3].iter().enumerate() {
        let session = slow_core.submit(&format!("slow-req-{i}"), ws);
        assert_eq!(session["state"], "QUEUED");
    }
    assert!(started.elapsed() < Duration::from_secs(2), "publishing must not block");
    let got: Vec<Event> = slow.receiver.try_iter().collect();
    assert!(got.len() <= 2, "bounded queue holds at most 2 events, got {}", got.len());
    assert_eq!(
        slow.receiver.try_recv().unwrap_err(),
        TryRecvError::Disconnected,
        "lagging subscriber must be disconnected"
    );
    // New subscribers still work after a lagging one was dropped.
    let fresh = slow_core.subscribe("slow-new", json!({})).unwrap();
    assert_eq!(fresh.result["subscribed"], true);
    assert_eq!(fresh.result["snapshot"]["sessions"].as_array().unwrap().len(), 3);
}

#[test]
fn idle_expiry_requires_no_active_sessions_and_respects_activity() {
    let t = make_core();
    let start = hope_telemetry::now_ms();
    // Reset activity to the test's reference instant.
    t.core.touch_activity(start);
    // No sessions yet; the grace timer runs from the last activity.
    assert!(!t.core.idle_expired(start + 100, 500));
    assert!(t.core.idle_expired(start + 10_000, 500));

    let ws = t.workspace("idle");
    let session = t.submit("req-idle", &ws); // touches activity to ~now
    let after_submit = t.core.last_activity_ms();
    assert!(after_submit >= start);
    assert!(!t.core.idle_expired(after_submit + 100_000, 500), "active session blocks idle shutdown");

    let sid = session_id_of(&session);
    t.call("cancel-idle", "session.cancel", json!({"session_id": sid})).unwrap();
    let after_cancel = t.core.last_activity_ms();
    assert!(!t.core.idle_expired(after_cancel + 100, 500));
    assert!(t.core.idle_expired(after_cancel + 500, 500));

    // New activity resets the timer.
    t.core.touch_activity(after_cancel + 10_000);
    assert!(!t.core.idle_expired(after_cancel + 10_400, 500));
    assert!(t.core.idle_expired(after_cancel + 10_500, 500));
}

#[test]
fn governor_set_reconfigures_capacity_preserves_reservations_and_rejects_unsafe_changes() {
    let t = make_core();
    let ws_a = t.workspace("gset-a");
    let ws_b = t.workspace("gset-b");
    let s1 = session_id_of(&t.submit("gset-submit-1", &ws_a));
    let s2 = session_id_of(&t.submit("gset-submit-2", &ws_b));
    let gen0 = t.governor.snapshot().generation;
    apply_proposal(&t, "gset-cand-1", &s1, 200_000, 2, Some(gen0)).unwrap();
    let gen1 = t.governor.snapshot().generation;
    let seq_before = t.journal.latest_event_seq().unwrap();

    // Explicit update: lower memory cap, cap CPU to 2, keep active reservation.
    let out = t
        .call(
            "gset-1",
            "governor.set",
            json!({
                "max_memory_bytes": 800_000,
                "cpu_cap_units": 2,
                "safety_reserve_bytes": 0,
                "disk_reserve_bytes": 1_000
            }),
        )
        .unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(out["governor"]["capacity"]["memory_bytes"], 800_000);
    assert_eq!(out["governor"]["capacity"]["memory_cap_bytes"], 800_000);
    assert_eq!(out["governor"]["capacity"]["cpu_units"], 2);
    assert_eq!(out["governor"]["reserved_memory_bytes"], 200_000);
    assert_eq!(out["governor"]["reserved_cpu_units"], 2);
    assert_eq!(out["governor"]["available_memory_bytes"], 600_000);
    assert_eq!(out["governor"]["available_cpu_units"], 0);
    assert_eq!(out["governor"]["generation"], gen1 + 1);
    assert_eq!(out["policy"]["engine"], "rust-fallback");
    assert_eq!(out["policy"]["healthy"], true);
    assert_eq!(
        t.journal
            .active_reservation_for_session(&s1)
            .unwrap()
            .unwrap()
            .memory_bytes,
        200_000
    );
    let events = t
        .journal
        .events_after(seq_before, None, 100)
        .unwrap()
        .events;
    let changed_event = events
        .iter()
        .find(|e| e.kind == "governor.policy_changed")
        .expect("governor.policy_changed event");
    assert_eq!(changed_event.session_id, None);
    assert_eq!(changed_event.payload["changed"], true);
    assert_eq!(changed_event.payload["memory_capacity_bytes"], 800_000);
    assert_eq!(changed_event.payload["reserved_memory_bytes"], 200_000);
    assert_eq!(changed_event.payload["generation"], gen1 + 1);

    // No-op set reports changed=false and does not bump generation.
    let noop = t
        .call(
            "gset-2",
            "governor.set",
            json!({"max_memory_bytes": 800_000, "cpu_cap_units": 2}),
        )
        .unwrap();
    assert_eq!(noop["changed"], false);
    assert_eq!(noop["governor"]["generation"], gen1 + 1);
    assert_eq!(
        t.journal
            .events_after(seq_before + 1, None, 100)
            .unwrap()
            .events
            .iter()
            .filter(|e| e.kind == "governor.policy_changed")
            .count(),
        0,
        "no-op governor.set must not emit governor.policy_changed"
    );

    // New proposal using the pre-update generation is stale and has current data.
    let stale = apply_proposal(&t, "gset-cand-2", &s2, 10_000, 0, Some(gen1)).unwrap_err();
    assert_eq!(stale.code, codes::STALE_SNAPSHOT);
    assert_eq!(stale.data.unwrap()["current"], gen1 + 1);

    // New admissions use the updated capacity: over-budget proposals are
    // rejected, while a fitting candidate is admitted using the new generation.
    let updated_gen = gen1 + 1;
    let over = apply_proposal(&t, "gset-cand-over", &s2, 700_000, 1, Some(updated_gen))
        .unwrap_err();
    assert_eq!(over.code, codes::BUDGET_INSUFFICIENT);
    assert_eq!(t.governor.snapshot().reserved_memory_bytes, 200_000);
    let admitted = apply_proposal(&t, "gset-cand-fit", &s2, 100_000, 0, Some(updated_gen))
        .unwrap();
    assert_eq!(admitted["session"]["state"], "RESERVED");
    assert_eq!(admitted["reservation"]["memory_bytes"], 100_000);
    assert_eq!(admitted["governor"]["capacity"]["memory_bytes"], 800_000);
    assert_eq!(admitted["governor"]["reserved_memory_bytes"], 300_000);
    assert_eq!(admitted["governor"]["available_memory_bytes"], 500_000);
    let gen_after_admit = admitted["governor"]["generation"].as_u64().unwrap();

    // Lowering capacity below active reservations is rejected without state change.
    let seq_before_reject = t.journal.latest_event_seq().unwrap();
    let err = t
        .call(
            "gset-3",
            "governor.set",
            json!({"max_memory_bytes": 250_000}),
        )
        .unwrap_err();
    assert_eq!(err.code, codes::REQUEST_INVALID);
    assert!(err.message.contains("revoke active reservations"), "{}", err.message);
    let after = t.governor.snapshot();
    assert_eq!(after.generation, gen_after_admit);
    assert_eq!(after.capacity.memory_bytes, Some(800_000));
    assert_eq!(after.reserved_memory_bytes, 300_000);
    assert_eq!(t.journal.latest_event_seq().unwrap(), seq_before_reject);

    // CPU cap below reserved CPU is rejected without changing policy.
    let err = t
        .call("gset-4", "governor.set", json!({"cpu_cap_units": 1}))
        .unwrap_err();
    assert_eq!(err.code, codes::REQUEST_INVALID);
    assert_eq!(t.governor.snapshot().capacity.cpu_units, Some(2));

    // Parameter validation: empty, wrong types, out of range.
    for (id, params) in [
        ("gset-5", json!({})),
        ("gset-6", json!({"max_memory_bytes": "4GiB"})),
        ("gset-7", json!({"max_memory_bytes": -1})),
        ("gset-8", json!({"cpu_cap_units": 4_294_967_296u64})),
        ("gset-9", json!({"cpu_cap_units": 0})),
        ("gset-10", json!({"safety_reserve_bytes": null, "disk_reserve_bytes": null})),
        ("gset-11", json!({"max_memory_bytes": 800_000, "bogus": 1})),
    ] {
        let err = t.call(id, "governor.set", params).unwrap_err();
        assert_eq!(err.code, codes::REQUEST_INVALID, "case {id}");
    }
    let final_snap = t.governor.snapshot();
    assert_eq!(final_snap.capacity.memory_bytes, Some(800_000));
    assert_eq!(final_snap.capacity.cpu_units, Some(2));
    assert_eq!(final_snap.reserved_memory_bytes, 300_000);
    assert_eq!(final_snap.reserved_cpu_units, 2);
}
