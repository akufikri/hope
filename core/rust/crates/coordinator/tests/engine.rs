//! Execution pipeline tests: real fixture project + fake Gradle wrapper +
//! fake apksigner/jarsigner through `Core` + `Engine` (no Android SDK needed).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use hope_adapters::{apply_gradle_tuning, detect_rn_expo, plan_build, resolve_toolchain, GradleTuning, PlanRequest, ToolchainOverrides};
use hope_coordinator::core::{CancelSettings, Core, CoreOptions};
use hope_coordinator::engine::{Engine, EngineOptions};
use hope_coordinator::{PolicyCandidate, PolicyEngine, RustFallbackPolicy};
use hope_governor::{CapacityInputs, Governor, GovernorConfig, PressureSample, PressureState, ReservationRequest};
use hope_telemetry::MemoryPressureLevel;
use hope_ipc::{codes, Handler, HandlerOutcome, Request, RpcError};
use hope_process::live_identity;
use hope_state::{Journal, SessionRecord, SessionState};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .unwrap()
}

fn fake_toolchain() -> PathBuf {
    repo_root().join("fixtures/fake-toolchain")
}

fn overrides() -> ToolchainOverrides {
    ToolchainOverrides {
        android_sdk: Some(fake_toolchain().join("fake-sdk")),
        jdk_home: Some(fake_toolchain().join("fake-jdk")),
        apksigner: None,
        jarsigner: None,
        flutter: Some(fake_toolchain().join("fake-flutter")),
    }
}

fn worker_script(name: &str) -> PathBuf {
    repo_root().join("fixtures/policy-workers").join(name)
}

pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = fs::symlink_metadata(&src).unwrap();
        if meta.is_dir() {
            copy_dir(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
            fs::set_permissions(&dst, fs::Permissions::from_mode(meta.permissions().mode()))
                .unwrap();
        }
    }
}

struct Harness {
    _state_dir: tempfile::TempDir,
    ws_root: tempfile::TempDir,
    journal: Arc<Journal>,
    governor: Arc<Governor>,
    core: Arc<Core>,
    engine: Mutex<Option<Arc<Engine>>>,
}

impl Harness {
    fn new(memory_cap: u64, cpu_units: Option<u32>, toolchain: ToolchainOverrides) -> Harness {
        let state_dir = tempfile::tempdir().unwrap();
        let ws_root = tempfile::tempdir().unwrap();
        let journal = Arc::new(Journal::open(&state_dir.path().join("journal.db")).unwrap());
        let gov_config = GovernorConfig {
            memory_cap_bytes: Some(memory_cap),
            safety_reserve_bytes: 0,
            cpu_cap_units: None,
            disk_reserve_bytes: 0,
            heavy_memory_percent: 25,
            ..GovernorConfig::default()
        };
        let inputs = CapacityInputs {
            physical_memory_bytes: None,
            non_build_demand_bytes: 0,
            cpu_units,
            disk_available_bytes: Some(10 * 1024 * 1024 * 1024),
        };
        let governor = Arc::new(Governor::new(gov_config, inputs));
        let core = Arc::new(Core::new(
            journal.clone(),
            governor.clone(),
            None,
            CoreOptions {
                coordinator_pid: 4242,
                started_at_ms: hope_telemetry::now_ms(),
                cancel: CancelSettings {
                    graceful: Duration::from_millis(300),
                    kill_wait: Duration::from_millis(1_500),
                },
                event_bus_capacity: 128,
                toolchain,
                verification_timeout: Duration::from_secs(5),
                log_max_lines: 400,
                log_max_bytes: 64 * 1024,
                log_secrets: vec!["supersecret-token-value".to_string()],
                cache: None,
                gradle_tuning: hope_adapters::GradleTuning::default(),
            },
        ));
        Harness {
            _state_dir: state_dir,
            ws_root,
            journal,
            governor,
            core,
            engine: Mutex::new(None),
        }
    }

    fn default_harness() -> Harness {
        Harness::new(4 * 1024 * 1024 * 1024, Some(8), overrides())
    }

    fn start_engine(&self, options: EngineOptions) -> Arc<Engine> {
        let engine = Engine::start(self.core.clone(), options);
        *self.engine.lock().unwrap() = Some(engine.clone());
        engine
    }

    fn workspace(&self, name: &str) -> String {
        let path = self.ws_root.path().join(name);
        copy_dir(&repo_root().join("fixtures/rn-expo-app"), &path);
        fs::canonicalize(path).unwrap().to_string_lossy().into_owned()
    }

    fn workspace_with_marker(&self, name: &str, marker: &str) -> String {
        let ws = self.workspace(name);
        fs::write(Path::new(&ws).join(marker), b"marker").unwrap();
        ws
    }

    fn call(&self, id: &str, method: &str, params: Value) -> Result<Value, RpcError> {
        match self.core.handle(Request::new(id, method, params)) {
            HandlerOutcome::Reply(result) => result,
            HandlerOutcome::Stream(Ok(reply)) => Ok(reply.result),
            HandlerOutcome::Stream(Err(err)) => Err(err),
        }
    }

    fn submit(&self, id: &str, workspace: &str, artifact: &str) -> Result<Value, RpcError> {
        self.call(
            id,
            "session.submit",
            json!({"workspace": workspace, "artifact": artifact, "priority": "normal"}),
        )
    }

    fn submit_ok(&self, id: &str, workspace: &str, artifact: &str) -> String {
        let value = self.submit(id, workspace, artifact).unwrap();
        value["session"]["id"].as_str().unwrap().to_string()
    }

    fn wait_terminal(&self, session_id: &str, timeout: Duration) -> SessionRecord {
        let deadline = Instant::now() + timeout;
        loop {
            let session = self.journal.get_session(session_id).unwrap().unwrap();
            if session.state.is_terminal() {
                return session;
            }
            if Instant::now() >= deadline {
                let events = self.journal.events_for_session(session_id, 100).unwrap();
                let logs = self.core.log_view(session_id);
                panic!(
                    "session {session_id} did not reach a terminal state; state={} events={:?} logs={:?}",
                    session.state, events, logs.lines
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn events(&self, session_id: &str) -> Vec<hope_state::EventRecord> {
        self.journal
            .events_for_session(session_id, 500)
            .unwrap()
    }

    fn state_transitions(events: &[hope_state::EventRecord]) -> Vec<(String, String)> {
        events
            .iter()
            .filter(|e| e.kind == "session.state_changed")
            .map(|e| {
                (
                    e.payload["from"].as_str().unwrap_or("").to_string(),
                    e.payload["to"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    }

    fn stop_engine(&self) {
        if let Some(engine) = self.engine.lock().unwrap().take() {
            engine.shutdown();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop_engine();
    }
}

fn source_digest(ws: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for rel in [
        "package.json",
        "android/settings.gradle",
        "android/build.gradle",
        "android/app/build.gradle",
        "android/gradlew",
    ] {
        out.push((rel.to_string(), fs::read(ws.join(rel)).unwrap()));
    }
    out
}

#[test]
fn fallback_engine_builds_verifies_apk_and_reports_success() {
    let h = Harness::default_harness();
    h.start_engine(EngineOptions::default());
    let ws = h.workspace("apk-app");
    let before = source_digest(Path::new(&ws));

    let sid = h.submit_ok("build-apk", &ws, "apk");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Succeeded, "session: {session:?}");
    assert_eq!(session.spec["adapter"], "rn-expo");

    let events = h.events(&sid);
    let transitions = Harness::state_transitions(&events);
    let tos: Vec<&str> = transitions.iter().map(|(_, to)| to.as_str()).collect();
    assert!(tos.contains(&"RESERVED"), "transitions: {transitions:?}");
    assert!(tos.contains(&"RUNNING"), "transitions: {transitions:?}");
    assert!(tos.contains(&"VERIFYING"), "transitions: {transitions:?}");
    assert_eq!(tos.last(), Some(&"SUCCEEDED"), "transitions: {transitions:?}");
    assert_eq!(
        transitions
            .iter()
            .filter(|(from, _)| from == "VERIFYING")
            .map(|(_, to)| to.as_str())
            .collect::<Vec<_>>(),
        vec!["SUCCEEDED"],
        "success must happen after verification"
    );
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    for expected in [
        "reservation.created",
        "process.started",
        "process.exited",
        "artifact.verification",
        "reservation.released",
    ] {
        assert!(kinds.contains(&expected), "missing {expected}: {kinds:?}");
    }
    let verification = events
        .iter()
        .find(|e| e.kind == "artifact.verification")
        .unwrap();
    assert_eq!(verification.payload["verified"], true);
    let verified = &verification.payload["artifacts"][0];
    assert_eq!(verified["verifier"], "apksigner");
    let artifact_path = PathBuf::from(verified["path"].as_str().unwrap());
    assert!(artifact_path.is_file());
    assert!(
        artifact_path.starts_with(Path::new(&ws).join("android/app/build/outputs/apk/release")),
        "artifact path: {}",
        artifact_path.display()
    );
    assert!(fs::read_to_string(&artifact_path)
        .unwrap()
        .starts_with("PK-VALID-APK"));

    // Terminal event carries the verified artifacts.
    let succeeded = events
        .iter()
        .find(|e| e.kind == "session.state_changed" && e.payload["to"] == "SUCCEEDED")
        .unwrap();
    assert_eq!(
        succeeded.payload["artifacts"][0]["path"],
        artifact_path.display().to_string()
    );
    assert_eq!(succeeded.payload["cleanup_confirmed"], true);
    assert!(succeeded.payload["peak_rss_bytes"].as_u64().unwrap() > 0);

    // Reservation ledger is clean.
    let snap = h.governor.snapshot();
    assert_eq!(snap.reserved_memory_bytes, 0);
    assert_eq!(snap.active_reservations, 0);
    assert!(h.journal.active_reservations().unwrap().is_empty());

    // Profile recorded for future estimates.
    let fingerprint = session.spec["resource_profile_key"].as_str().unwrap();
    let profile = h.journal.get_profile(fingerprint).unwrap().unwrap();
    assert_eq!(profile.sample_count, 1);
    assert!(profile.peak_estimate >= 16 * 1024 * 1024);
    assert!(profile.duration_estimate > 0);

    // Source files are untouched (only build outputs were written).
    assert_eq!(before, source_digest(Path::new(&ws)));

    // Bounded logs contain Gradle output.
    let logs = h.core.log_view(&sid);
    assert!(!logs.lines.is_empty());
    assert!(logs
        .lines
        .iter()
        .any(|l| l.contains("fixture gradlew task=assembleRelease")));
    assert!(logs.lines.iter().any(|l| l.contains("BUILD SUCCESSFUL")));
    assert!(logs.bytes <= 64 * 1024);

    // report.get includes state, events and logs.
    let report = h.call("report", "report.get", json!({"session_id": sid})).unwrap();
    assert_eq!(report["kind"], "session");
    assert_eq!(report["session"]["state"], "SUCCEEDED");
    assert!(report["logs"]["lines"].as_array().unwrap().len() > 0);
}

#[test]
fn fallback_engine_builds_and_verifies_aab_with_jarsigner() {
    let h = Harness::default_harness();
    h.start_engine(EngineOptions::default());
    let ws = h.workspace("aab-app");
    let sid = h.submit_ok("build-aab", &ws, "aab");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Succeeded);
    let events = h.events(&sid);
    let verification = events
        .iter()
        .find(|e| e.kind == "artifact.verification")
        .unwrap();
    assert_eq!(verification.payload["verified"], true);
    let artifact = &verification.payload["artifacts"][0];
    assert_eq!(artifact["verifier"], "jarsigner");
    let path = PathBuf::from(artifact["path"].as_str().unwrap());
    assert!(path.extension().unwrap().eq_ignore_ascii_case("aab"));
    assert!(path.starts_with(Path::new(&ws).join("android/app/build/outputs/bundle/release")));
    assert!(fs::read_to_string(&path).unwrap().starts_with("AAB-VERIFIED"));
}

#[test]
fn build_failure_marks_failed_and_releases_reservation() {
    let h = Harness::default_harness();
    h.start_engine(EngineOptions::default());
    let ws = h.workspace_with_marker("failing", ".fixture-fail");
    let sid = h.submit_ok("build-fail", &ws, "apk");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Failed);
    let events = h.events(&sid);
    let failed = events
        .iter()
        .find(|e| e.kind == "session.state_changed" && e.payload["to"] == "FAILED")
        .expect("FAILED transition");
    assert_eq!(failed.payload["error_code"], "HOPE_BUILD_FAILED");
    assert_eq!(failed.payload["exit_code"], 1);
    assert!(events
        .iter()
        .all(|e| !(e.kind == "session.state_changed" && e.payload["to"] == "SUCCEEDED")));
    assert!(events.iter().all(|e| e.kind != "artifact.verification"));
    assert!(h.governor.snapshot().reserved_memory_bytes == 0);
    assert!(h.journal.active_reservations().unwrap().is_empty());
    let logs = h.core.log_view(&sid);
    assert!(logs.lines.iter().any(|l| l.contains("FAILURE: Build failed")));
    assert!(!Path::new(&ws)
        .join("android/app/build/outputs/apk/release/app-release.apk")
        .exists());
}

#[test]
fn verification_failure_never_reports_success() {
    let h = Harness::default_harness();
    h.start_engine(EngineOptions::default());

    // Unsigned/marker-rejected APK.
    let ws = h.workspace_with_marker("unsigned-apk", ".fixture-unsigned");
    let sid = h.submit_ok("build-unsigned", &ws, "apk");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Failed);
    let events = h.events(&sid);
    let transitions = Harness::state_transitions(&events);
    assert!(transitions.contains(&("RUNNING".into(), "VERIFYING".into())));
    assert!(transitions.contains(&("VERIFYING".into(), "FAILED".into())));
    assert!(
        !transitions.iter().any(|(_, to)| to == "SUCCEEDED"),
        "failed verification must never report success: {transitions:?}"
    );
    let failed = events
        .iter()
        .find(|e| e.kind == "session.state_changed" && e.payload["to"] == "FAILED")
        .unwrap();
    assert_eq!(failed.payload["error_code"], "HOPE_VERIFY_FAILED");
    assert!(
        failed.payload["message"].as_str().unwrap().contains("DOES NOT VERIFY"),
        "message: {}",
        failed.payload["message"]
    );
    let verification = events
        .iter()
        .find(|e| e.kind == "artifact.verification")
        .unwrap();
    assert_eq!(verification.payload["verified"], false);
    assert_eq!(verification.payload["code"], "HOPE_VERIFY_FAILED");
    // Artifact was produced but not verified; reservation released.
    assert!(Path::new(&ws)
        .join("android/app/build/outputs/apk/release/app-release.apk")
        .is_file());
    assert_eq!(h.governor.snapshot().reserved_memory_bytes, 0);
    assert!(h.journal.active_reservations().unwrap().is_empty());

    // Corrupt AAB rejected by jarsigner.
    let ws_aab = h.workspace_with_marker("unsigned-aab", ".fixture-unsigned");
    let sid_aab = h.submit_ok("build-unsigned-aab", &ws_aab, "aab");
    let session_aab = h.wait_terminal(&sid_aab, Duration::from_secs(20));
    assert_eq!(session_aab.state, SessionState::Failed);
    let failed_aab = h
        .events(&sid_aab)
        .into_iter()
        .find(|e| e.kind == "session.state_changed" && e.payload["to"] == "FAILED")
        .unwrap();
    assert_eq!(failed_aab.payload["error_code"], "HOPE_VERIFY_FAILED");
    assert!(failed_aab.payload["message"]
        .as_str()
        .unwrap()
        .contains("unsigned"));

    // Build exits 0 without producing an artifact.
    let ws_empty = h.workspace_with_marker("no-artifact", ".fixture-no-artifact");
    let sid_empty = h.submit_ok("build-no-artifact", &ws_empty, "apk");
    let session_empty = h.wait_terminal(&sid_empty, Duration::from_secs(20));
    assert_eq!(session_empty.state, SessionState::Failed);
    let events_empty = h.events(&sid_empty);
    let failed_empty = events_empty
        .iter()
        .find(|e| e.kind == "session.state_changed" && e.payload["to"] == "FAILED")
        .unwrap();
    assert_eq!(failed_empty.payload["error_code"], "HOPE_BUILD_FAILED");
    assert!(failed_empty.payload["message"]
        .as_str()
        .unwrap()
        .contains("no artifact"));
    assert!(events_empty.iter().any(|e| e.kind == "artifact.discovery"));
    assert!(events_empty
        .iter()
        .all(|e| !(e.kind == "session.state_changed" && e.payload["to"] == "SUCCEEDED")));
    assert_eq!(h.governor.snapshot().reserved_memory_bytes, 0);
}

#[test]
fn submit_validates_adapter_and_toolchain_before_queuing() {
    // Unsupported project (not RN/Expo / no android dir).
    let h = Harness::default_harness();
    let empty = tempfile::tempdir().unwrap();
    let err = h
        .submit("bad-project", empty.path().to_str().unwrap(), "apk")
        .unwrap_err();
    assert_eq!(err.code, codes::UNSUPPORTED_PROJECT);
    let list = h.call("l", "session.list", json!({})).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);

    // Missing toolchain fails with HOPE_TOOLCHAIN_MISSING before any session.
    let missing = ToolchainOverrides {
        android_sdk: Some(PathBuf::from("/nonexistent/hope-sdk")),
        jdk_home: Some(PathBuf::from("/nonexistent/hope-jdk")),
        apksigner: None,
        jarsigner: None,
        flutter: None,
    };
    let h2 = Harness::new(4 * 1024 * 1024 * 1024, Some(8), missing);
    let ws = h2.workspace("proj");
    let err = h2.submit("missing-tc", &ws, "apk").unwrap_err();
    assert_eq!(err.code, codes::TOOLCHAIN_MISSING);
    let list = h2.call("l", "session.list", json!({})).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
}

#[test]
fn cancel_running_fixture_build_terminates_process_tree() {
    let h = Harness::default_harness();
    h.start_engine(EngineOptions::default());
    let ws = h.workspace_with_marker("slow-build", ".fixture-slow");
    let sid = h.submit_ok("build-cancel", &ws, "apk");

    // Wait until the build is RUNNING and the fake Gradle has emitted its
    // "sleeping" line (so the shell + sleep child are alive).
    let deadline = Instant::now() + Duration::from_secs(10);
    let pid: i32;
    loop {
        let session = h.journal.get_session(&sid).unwrap().unwrap();
        let logs = h.core.log_view(&sid);
        let sleeping = logs
            .lines
            .iter()
            .any(|l| l.contains("sleeping fixture build"));
        let started = h
            .events(&sid)
            .into_iter()
            .find(|e| e.kind == "process.started")
            .and_then(|e| e.payload["pid"].as_i64());
        if session.state == SessionState::Running && sleeping {
            if let Some(started_pid) = started {
                pid = started_pid as i32;
                break;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "build did not reach running+sleeping: state={} logs={:?}",
                session.state, logs.lines
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(live_identity(pid).is_some(), "build process should be running");

    let started_cancel = Instant::now();
    let result = h.call("c-cancel", "session.cancel", json!({"session_id": sid})).unwrap();
    assert!(
        started_cancel.elapsed() < Duration::from_secs(6),
        "cancellation must be bounded"
    );
    assert_eq!(result["session"]["state"], "CANCELLED");
    assert_eq!(result["cleanup"]["confirmed"], true);
    assert_eq!(result["cleanup"]["processes"][0]["outcome"], "terminated");
    assert_eq!(result["cleanup"]["processes"][0]["pid"], pid);
    assert!(live_identity(pid).is_none(), "build process must be dead");

    let events = h.events(&sid);
    let transitions = Harness::state_transitions(&events);
    assert!(transitions.contains(&("RUNNING".into(), "CANCELLING".into())));
    assert!(transitions.contains(&("CANCELLING".into(), "CANCELLED".into())));
    assert!(!transitions.iter().any(|(_, to)| to == "SUCCEEDED"));
    let process_exited = events
        .iter()
        .find(|e| e.kind == "process.exited" && e.payload["cancelled"] == true)
        .expect("cancelled process.exited event");
    assert_eq!(process_exited.payload["cleanup_confirmed"], true);
    assert!(h
        .journal
        .processes_for_session(&sid)
        .unwrap()
        .iter()
        .all(|row| row.state == "terminated"));
    assert_eq!(h.governor.snapshot().reserved_memory_bytes, 0);
    assert!(h.journal.active_reservations().unwrap().is_empty());

    // Second cancel is an idempotent no-op.
    let again = h.call("c-cancel-2", "session.cancel", json!({"session_id": sid})).unwrap();
    assert_eq!(again["session"]["state"], "CANCELLED");
    assert!(again["cleanup"].is_null());
    // No artifact from the cancelled build.
    assert!(!Path::new(&ws)
        .join("android/app/build/outputs/apk/release/app-release.apk")
        .exists());
}

#[test]
fn fallback_admits_queued_sessions_in_priority_order_using_known_profiles() {
    let h = Harness::default_harness();
    let ws_low = h.workspace("low");
    let ws_normal = h.workspace("normal");
    let ws_high = h.workspace("high");

    // Seed a small known profile for the fixture build shape so several builds
    // can be admitted together (unknown demand would run alone).
    let project = detect_rn_expo(Path::new(&ws_high), None).unwrap();
    let toolchain = resolve_toolchain(Path::new(&ws_high), &overrides()).unwrap();
    let mut plan = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    apply_gradle_tuning(&mut plan, &GradleTuning::default());
    h.journal
        .upsert_profile(&plan.resource_profile_key(), 100 * 1024 * 1024, 100)
        .unwrap();

    // Submit in reverse priority order BEFORE the engine starts.
    let low_id = h
        .call(
            "p-low",
            "session.submit",
            json!({"workspace": ws_low, "artifact": "apk", "priority": "low"}),
        )
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let normal_id = h
        .submit("p-normal", &ws_normal, "apk")
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let high_id = h
        .call(
            "p-high",
            "session.submit",
            json!({"workspace": ws_high, "artifact": "apk", "priority": "high"}),
        )
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    h.start_engine(EngineOptions::default());
    for id in [&low_id, &normal_id, &high_id] {
        let session = h.wait_terminal(id, Duration::from_secs(25));
        assert_eq!(session.state, SessionState::Succeeded, "session {id}: {session:?}");
    }
    // RESERVED transition sequence follows priority: high, normal, low.
    let reserved_seq = |sid: &str| -> u64 {
        h.events(sid)
            .into_iter()
            .find(|e| e.kind == "session.state_changed" && e.payload["to"] == "RESERVED")
            .unwrap_or_else(|| panic!("no RESERVED event for {sid}"))
            .seq
    };
    let high_seq = reserved_seq(&high_id);
    let normal_seq = reserved_seq(&normal_id);
    let low_seq = reserved_seq(&low_id);
    assert!(
        high_seq < normal_seq && normal_seq < low_seq,
        "priority order violated: high={high_seq} normal={normal_seq} low={low_seq}"
    );
}

#[test]
fn rust_fallback_policy_is_conservative_about_unknown_demand() {
    let h = Harness::new(1024 * 1024 * 1024, Some(4), overrides());
    let snapshot = h.governor.snapshot();
    let unknown = PolicyCandidate::new("s-1", "normal", 0, 100 * 1024 * 1024, 1, 0, false);
    let known = PolicyCandidate::new("s-2", "normal", 1, 100 * 1024 * 1024, 1, 0, true);
    // Unknown demand is admitted when idle but ends the batch (runs alone).
    let proposals = RustFallbackPolicy
        .propose(&snapshot, &[unknown.clone(), known.clone()])
        .unwrap();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].session_id, "s-1");
    // With an active reservation unknown demand is skipped, known profiles fit.
    let r = h
        .governor
        .try_reserve(
            ReservationRequest::new("holder", 50 * 1024 * 1024, 0),
            snapshot.generation,
        )
        .unwrap();
    let snapshot = h.governor.snapshot();
    let proposals = RustFallbackPolicy
        .propose(&snapshot, &[unknown, known])
        .unwrap();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].session_id, "s-2");
    h.governor.release(&r.id).unwrap();
}

// ---- policy worker tests ----

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F, what: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn worker_options(script: &str, fallback: bool, retries: u32) -> EngineOptions {
    EngineOptions {
        policy_worker: Some(worker_script(script)),
        fallback_on_worker_failure: fallback,
        policy_timeout: Duration::from_secs(2),
        policy_max_retries: retries,
        policy_retry_backoff: Duration::from_millis(60),
        poll_interval: Duration::from_millis(20),
        critical_autocancel_grace: Duration::ZERO,
    }
}

#[test]
fn policy_worker_drives_admission_and_build() {
    let h = Harness::default_harness();
    h.start_engine(worker_options("valid_worker.py", false, 0));
    wait_until(
        Duration::from_secs(5),
        || h.core.policy_name() == "fixture-policy" && h.core.policy_healthy(),
        "valid policy worker hello",
    );
    let hello = h.call("hello", "hello", json!({})).unwrap();
    assert_eq!(hello["policy"]["engine"], "fixture-policy");
    assert_eq!(hello["policy"]["healthy"], true);

    let ws = h.workspace("worker-app");
    let sid = h.submit_ok("worker-build", &ws, "apk");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Succeeded);
    let events = h.events(&sid);
    assert!(Harness::state_transitions(&events).contains(&("RUNNING".into(), "VERIFYING".into())));
    let global: Vec<hope_state::EventRecord> = h
        .journal
        .events_after(0, None, 200)
        .unwrap()
        .events
        .into_iter()
        .filter(|e| e.session_id.is_none())
        .collect();
    assert!(global
        .iter()
        .any(|e| e.kind == "policy.worker_ready" && e.payload["worker"] == "fixture-policy"));
    assert_eq!(h.governor.snapshot().reserved_memory_bytes, 0);
}

#[test]
fn policy_worker_stale_proposal_is_rejected_by_governor_then_retried() {
    let h = Harness::default_harness();
    // Bump the governor generation so a stale generation exists (< current).
    let snap = h.governor.snapshot();
    let bump = h
        .governor
        .try_reserve(ReservationRequest::new("pre-bump", 1024, 0), snap.generation)
        .unwrap();
    h.governor.release(&bump.id).unwrap();
    assert!(h.governor.snapshot().generation >= 2);

    h.start_engine(worker_options("stale_worker.py", false, 0));
    wait_until(
        Duration::from_secs(5),
        || h.core.policy_name() == "fixture-stale-policy" && h.core.policy_healthy(),
        "stale policy worker hello",
    );
    let ws = h.workspace("stale-app");
    let sid = h.submit_ok("stale-build", &ws, "apk");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Succeeded);

    let events = h.events(&sid);
    let reservations: Vec<&hope_state::EventRecord> = events
        .iter()
        .filter(|e| e.kind == "session.state_changed" && e.payload["to"] == "RESERVED")
        .collect();
    assert_eq!(reservations.len(), 1, "stale proposal must not reserve/rescue twice");

    let global = h.journal.events_after(0, None, 300).unwrap().events;
    let rejection = global
        .iter()
        .find(|e| e.kind == "policy.proposal_rejected")
        .expect("policy.proposal_rejected event");
    assert_eq!(rejection.payload["code"], "HOPE_STALE_SNAPSHOT");
    assert_eq!(rejection.payload["session_id"], sid);
    assert_eq!(rejection.payload["candidate_id"], "stale-1");
    assert!(
        rejection.seq < reservations[0].seq,
        "stale rejection must precede the successful RESERVED transition"
    );
}

#[test]
fn policy_worker_crash_closes_admission_until_explicit_fallback() {
    // Without fallback: retries are exhausted and admission stays closed.
    let h = Harness::default_harness();
    h.start_engine(worker_options("crash_worker.py", false, 1));
    let ws = h.workspace("crash-no-fallback");
    let sid = h.submit_ok("crash-req", &ws, "apk");
    wait_until(
        Duration::from_secs(10),
        || {
            let failed_events = h
                .journal
                .events_after(0, None, 500)
                .map(|page| {
                    page.events
                        .iter()
                        .filter(|e| e.kind == "policy.worker_failed")
                        .count()
                })
                .unwrap_or(0);
            failed_events >= 2 && !h.core.policy_healthy()
        },
        "policy worker retries exhausted and admission closed",
    );
    std::thread::sleep(Duration::from_millis(400));
    let session = h.journal.get_session(&sid).unwrap().unwrap();
    assert_eq!(
        session.state,
        SessionState::Queued,
        "admission must stay closed while the policy worker is down"
    );
    assert!(!h.core.policy_healthy(), "no automatic fallback without explicit flag");
    let events = h.events(&sid);
    assert!(events.iter().all(|e| e.payload["to"] != "RUNNING"));
    assert!(events.iter().all(|e| e.payload["to"] != "RESERVED"));
    let snap = h.call("gov", "governor.snapshot", json!({})).unwrap();
    assert_eq!(snap["policy"]["engine"], "fixture-crash-policy");
    assert_eq!(snap["policy"]["healthy"], false);
    let global = h.journal.events_after(0, None, 300).unwrap().events;
    assert!(global.iter().any(|e| e.kind == "policy.worker_failed"));
    assert!(global.iter().all(|e| e.kind != "policy.fallback_activated"));
    assert!(!Path::new(&ws)
        .join("android/app/build/outputs/apk/release/app-release.apk")
        .exists());
    // A later worker retry must not happen after exhaustion.
    assert_eq!(
        global.iter().filter(|e| e.kind == "policy.worker_failed").count(),
        2
    );
    h.stop_engine();

    // With explicit fallback: Rust fallback activates and the build succeeds.
    let h2 = Harness::default_harness();
    h2.start_engine(worker_options("crash_worker.py", true, 1));
    let ws2 = h2.workspace("crash-with-fallback");
    let sid2 = h2.submit_ok("crash-fallback-req", &ws2, "apk");
    let session2 = h2.wait_terminal(&sid2, Duration::from_secs(20));
    assert_eq!(session2.state, SessionState::Succeeded);
    let global2 = h2.journal.events_after(0, None, 300).unwrap().events;
    assert!(global2.iter().any(|e| e.kind == "policy.worker_failed"));
    assert!(global2
        .iter()
        .any(|e| e.kind == "policy.fallback_activated"));
    let hello2 = h2.call("hello", "hello", json!({})).unwrap();
    assert_eq!(hello2["policy"]["engine"], "rust-fallback");
    assert_eq!(hello2["policy"]["healthy"], true);
}

#[test]
fn policy_worker_hello_timeout_closes_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("hung-worker");
    fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let h = Harness::default_harness();
    let options = EngineOptions {
        policy_worker: Some(script),
        fallback_on_worker_failure: false,
        policy_timeout: Duration::from_millis(150),
        policy_max_retries: 0,
        policy_retry_backoff: Duration::from_millis(50),
        poll_interval: Duration::from_millis(20),
        critical_autocancel_grace: Duration::ZERO,
    };
    h.start_engine(options);
    wait_until(
        Duration::from_secs(6),
        || !h.core.policy_healthy(),
        "hung worker timeout to close admission",
    );
    let global = h.journal.events_after(0, None, 100).unwrap().events;
    let failure = global
        .iter()
        .find(|e| e.kind == "policy.worker_failed")
        .expect("policy.worker_failed event");
    assert!(
        failure.payload["reason"].as_str().unwrap().contains("timed out"),
        "reason: {}",
        failure.payload["reason"]
    );
    let ws = h.workspace("hung-worker-app");
    let sid = h.submit_ok("hung-req", &ws, "apk");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        h.journal.get_session(&sid).unwrap().unwrap().state,
        SessionState::Queued
    );
}

#[test]
fn build_logs_are_bounded_and_redact_known_secret_values() {
    let h = Harness::default_harness();
    h.start_engine(EngineOptions::default());
    let ws = h.workspace_with_marker("spam", ".fixture-spam");
    fs::write(Path::new(&ws).join(".fixture-secret"), b"secret").unwrap();
    let sid = h.submit_ok("spam-build", &ws, "apk");
    let session = h.wait_terminal(&sid, Duration::from_secs(20));
    assert_eq!(session.state, SessionState::Succeeded);
    let logs = h.core.log_view(&sid);
    assert!(logs.truncated, "1000+ spam lines must be truncated");
    assert!(logs.total_lines >= 1000);
    assert!(logs.lines.len() <= 400, "lines={}", logs.lines.len());
    assert!(logs.bytes <= 64 * 1024, "bytes={}", logs.bytes);
    // The known secret value never appears in stored logs, even if present.
    assert!(logs
        .lines
        .iter()
        .all(|l| !l.contains("supersecret-token-value")));
}

fn submit_opts(h: &Harness, id: &str, ws: &str, priority: &str, auto_cancel: bool) -> String {
    let value = h
        .call(
            id,
            "session.submit",
            json!({
                "workspace": ws,
                "artifact": "apk",
                "priority": priority,
                "auto_cancel_on_critical": auto_cancel,
            }),
        )
        .unwrap();
    value["session"]["id"].as_str().unwrap().to_string()
}

fn drive_pressure(core: &Core, level: MemoryPressureLevel, target: PressureState) {
    let sample = PressureSample {
        os_level: Some(level),
        available_bytes: None,
        total_bytes: None,
        swap_used_bytes: None,
    };
    for _ in 0..40 {
        let update = core.observe_pressure(sample.clone()).unwrap();
        if update.state == target {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "pressure did not reach {target:?}; current {:?}",
        core.governor().snapshot().pressure
    );
}

fn wait_running(h: &Harness, sid: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let session = h.journal.get_session(sid).unwrap().unwrap();
        if session.state == SessionState::Running {
            return;
        }
        if session.state.is_terminal() {
            let events = h.events(sid);
            panic!("session {sid} became {}; events={:?} logs={:?}", session.state, events.iter().map(|e| (&e.kind, &e.payload)).collect::<Vec<_>>(), h.core.log_view(sid).lines);
        }
        if Instant::now() >= deadline {
            let events = h.events(sid);
            panic!("session {sid} did not reach RUNNING (state={}); events={:?}", session.state, events.iter().map(|e| (&e.kind, &e.payload)).collect::<Vec<_>>());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn critical_pressure_autocancels_only_opted_in_low_priority_after_grace() {
    let h = Harness::new(16 * 1024 * 1024 * 1024, Some(8), overrides());
    let ws_low = h.workspace_with_marker("low-opt", ".fixture-slow");
    let ws_plain = h.workspace_with_marker("low-plain", ".fixture-slow");
    let ws_normal = h.workspace_with_marker("normal-opt", ".fixture-slow");
    let ws_high = h.workspace_with_marker("high-opt", ".fixture-slow");
    // Seed a small known profile so all four slow builds can run concurrently.
    let project = detect_rn_expo(Path::new(&ws_high), None).unwrap();
    let toolchain = resolve_toolchain(Path::new(&ws_high), &overrides()).unwrap();
    let mut plan = plan_build(
        &project,
        &PlanRequest { artifact: "apk".into(), variant: None, flavor: None },
        &toolchain,
    )
    .unwrap();
    apply_gradle_tuning(&mut plan, &GradleTuning::default());
    h.journal
        .upsert_profile(&plan.resource_profile_key(), 100 * 1024 * 1024, 100)
        .unwrap();
    let mut options = EngineOptions::default();
    options.critical_autocancel_grace = Duration::from_millis(200);
    h.start_engine(options);
    let low = submit_opts(&h, "low-opt", &ws_low, "low", true);
    let low_plain = submit_opts(&h, "low-plain", &ws_plain, "low", false);
    let normal = submit_opts(&h, "normal-opt", &ws_normal, "normal", true);
    let high = submit_opts(&h, "high-opt", &ws_high, "high", true);
    for sid in [&low, &low_plain, &normal, &high] {
        wait_running(&h, sid);
    }

    drive_pressure(&h.core, MemoryPressureLevel::Critical, PressureState::Critical);
    // Before grace expires nothing is cancelled.
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        h.journal.get_session(&low).unwrap().unwrap().state,
        SessionState::Running,
        "grace period must elapse before auto-cancel"
    );

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let session = h.journal.get_session(&low).unwrap().unwrap();
        if session.state.is_terminal() {
            break;
        }
        if Instant::now() >= deadline {
            panic!("opted-in low session was not auto-cancelled: {session:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let session = h.journal.get_session(&low).unwrap().unwrap();
    assert_eq!(session.state, SessionState::Cancelled, "session={session:?}");
    let events = h.events(&low);
    assert!(
        events
            .iter()
            .any(|e| e.kind == "session.auto_cancel_requested"
                && e.payload["reason"] == "pressure_autocancel"),
        "auto-cancel request event missing: {:?}",
        events.iter().map(|e| &e.kind).collect::<Vec<_>>()
    );
    let transitions = Harness::state_transitions(&events);
    assert!(
        transitions.contains(&("RUNNING".into(), "CANCELLING".into())),
        "transitions: {transitions:?}"
    );
    assert!(
        transitions.contains(&("CANCELLING".into(), "CANCELLED".into())),
        "transitions: {transitions:?}"
    );
    let process_exited = events
        .iter()
        .find(|e| e.kind == "process.exited" && e.payload["cancelled"] == true)
        .expect("cancelled process.exited event");
    assert_eq!(process_exited.payload["cleanup_confirmed"], true);
    assert!(!events.iter().any(|e| e.kind == "artifact.verification"));

    // Other sessions remain RUNNING: non-opted-in low, opted-in normal, opted-in high.
    for sid in [&low_plain, &normal, &high] {
        let state = h.journal.get_session(sid).unwrap().unwrap().state;
        assert_eq!(state, SessionState::Running, "sid={sid} must not be auto-cancelled");
    }
    // No orphaned auto-cancelled build process remains.
    let global = h.journal.events_after(0, None, 500).unwrap().events;
    assert!(global
        .iter()
        .any(|e| e.kind == "governor.pressure_autocancel"));
}

#[test]
fn critical_pressure_recovery_before_grace_cancels_nothing() {
    let h = Harness::default_harness();
    let mut options = EngineOptions::default();
    options.critical_autocancel_grace = Duration::from_millis(600);
    h.start_engine(options);
    let ws = h.workspace_with_marker("recover", ".fixture-slow");
    let sid = submit_opts(&h, "recover-opt", &ws, "low", true);
    wait_running(&h, &sid);

    drive_pressure(&h.core, MemoryPressureLevel::Critical, PressureState::Critical);
    std::thread::sleep(Duration::from_millis(120));
    drive_pressure(&h.core, MemoryPressureLevel::Normal, PressureState::Normal);
    std::thread::sleep(Duration::from_millis(800));
    let state = h.journal.get_session(&sid).unwrap().unwrap().state;
    assert_eq!(state, SessionState::Running, "recovery before grace must cancel nothing");

    // Opt-in pressure flag disabled (zero grace) also never cancels.
    h.stop_engine();
    let h2 = Harness::default_harness();
    h2.start_engine(EngineOptions::default());
    let ws2 = h2.workspace_with_marker("disabled", ".fixture-slow");
    let sid2 = submit_opts(&h2, "disabled-opt", &ws2, "low", true);
    wait_running(&h2, &sid2);
    drive_pressure(&h2.core, MemoryPressureLevel::Critical, PressureState::Critical);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        h2.journal.get_session(&sid2).unwrap().unwrap().state,
        SessionState::Running,
        "auto-cancel must stay disabled when grace is 0"
    );
}
