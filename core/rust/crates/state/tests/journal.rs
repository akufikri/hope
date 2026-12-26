//! Journal, migration, state machine and recovery tests (H03/H06/H07 state).

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use serde_json::json;

use hope_process::{live_identity, ProcessIdentity, SpawnSpec, StdioMode};
use hope_state::fsutil::{ensure_private_dir, ensure_private_file};
use hope_state::recovery::{outcome, recover, RecoveryOptions};
use hope_state::{
    decode_group_identity, encode_group_identity, EventRecord, Journal, JournalMode, JournalOptions,
    ListOptions, NewReservation, NewSession, RegisterOutcome, SessionState, StateError,
};

fn new_session(id: &str, workspace: &str, request_id: Option<&str>) -> NewSession {
    NewSession {
        id: id.to_string(),
        workspace_id: workspace.to_string(),
        request_id: request_id.map(|s| s.to_string()),
        spec: json!({"artifact": "apk", "priority": "normal"}),
        now_ms: 1_000,
    }
}

fn queued_journal() -> (tempfile::TempDir, Journal) {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
    (dir, journal)
}

fn register(journal: &Journal, id: &str, workspace: &str) -> hope_state::SessionRecord {
    match journal
        .register_session(new_session(id, workspace, None))
        .unwrap()
    {
        RegisterOutcome::Created { session, .. } => session,
        RegisterOutcome::Existing(s) => panic!("unexpected existing session {}", s.id),
    }
}

#[test]
fn schema_tables_columns_and_migration_version() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let path = state_dir.join("journal.db");
    let journal = Journal::open(&path).unwrap();
    assert_eq!(journal.schema_version(), 1);
    let expected_wal = hope_state::fsutil::is_local_filesystem(&state_dir);
    assert_eq!(
        journal.journal_mode(),
        if expected_wal {
            JournalMode::Wal
        } else {
            JournalMode::Delete
        }
    );
    // Private permissions: dir 0700, db file 0600.
    assert_eq!(
        std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(journal);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let required: &[(&str, &[&str])] = &[
        (
            "sessions",
            &[
                "id",
                "workspace_id",
                "state",
                "created_at",
                "updated_at",
                "generation",
            ],
        ),
        ("events", &["session_id", "seq", "type", "payload_redacted"]),
        (
            "reservations",
            &["id", "session_id", "memory_bytes", "cpu_units", "state"],
        ),
        (
            "processes",
            &["session_id", "pid", "start_identity", "group_identity"],
        ),
        (
            "profiles",
            &[
                "fingerprint",
                "sample_count",
                "peak_estimate",
                "duration_estimate",
            ],
        ),
        ("cache_entries", &["key", "digest", "size", "last_access"]),
        ("leases", &["key", "session_id", "expires_at"]),
    ];
    for (table, columns) in required {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing table {table}");
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for column in *columns {
            assert!(
                names.iter().any(|n| n == column),
                "table {table} missing column {column} (has {names:?})"
            );
        }
    }
    // unique(session_id, seq) index exists on events.
    let unique_index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_index_list('events') WHERE \"unique\" = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(unique_index >= 1, "events must have a UNIQUE index");
    drop(conn);

    // Reopen: idempotent, data survives.
    let journal = Journal::open(&path).unwrap();
    assert_eq!(journal.schema_version(), 1);
    drop(journal);
}

#[test]
fn fresh_empty_file_migrates_and_newer_schema_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    ensure_private_dir(dir.path()).unwrap();
    let fresh = dir.path().join("fresh.db");
    ensure_private_file(&fresh).unwrap();
    let journal = Journal::open(&fresh).unwrap();
    assert_eq!(journal.schema_version(), 1);
    drop(journal);

    let future = dir.path().join("future.db");
    ensure_private_file(&future).unwrap();
    {
        let conn = rusqlite::Connection::open(&future).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
    }
    match Journal::open(&future) {
        Err(StateError::UnsupportedSchemaVersion { found, supported }) => {
            assert_eq!(found, 99);
            assert_eq!(supported, 1);
        }
        Err(other) => panic!("expected UnsupportedSchemaVersion, got {other:?}"),
        Ok(_) => panic!("expected UnsupportedSchemaVersion, but open succeeded"),
    }
}

#[test]
fn wal_can_be_disabled_and_in_memory_mode_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-wal.db");
    let journal = Journal::open_with(&path, JournalOptions { prefer_wal: false }).unwrap();
    assert_eq!(journal.journal_mode(), JournalMode::Delete);
    let memory = Journal::open_in_memory().unwrap();
    assert_eq!(memory.journal_mode(), JournalMode::Memory);
    assert_eq!(memory.schema_version(), 1);
}

#[test]
fn private_dir_helper_refuses_symlinks_and_tightens_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
    ensure_private_dir(&real).unwrap();
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(ensure_private_dir(&link).is_err(), "symlink must be refused");

    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(ensure_private_dir(&file).is_err(), "file must be refused");
}

#[test]
fn session_state_machine_table_is_enforced() {
    use SessionState::*;
    // Terminal states have no outgoing transitions.
    for terminal in [Succeeded, Failed, Cancelled] {
        assert!(terminal.is_terminal());
        for to in [
            Submitted, Validating, Queued, Paused, Reserved, Running, Verifying, Succeeded,
            Failed, Cancelling, Cancelled,
        ] {
            assert!(
                !SessionState::can_transition(terminal, to),
                "terminal {terminal} must not transition to {to}"
            );
        }
    }
    // PAUSED is "no new admission", not SIGSTOP.
    assert!(!SessionState::can_transition(Running, Paused));
    assert!(!SessionState::can_transition(Paused, Running));
    assert!(SessionState::can_transition(Queued, Paused));
    assert!(SessionState::can_transition(Paused, Queued));
    assert!(SessionState::can_transition(Queued, Reserved));
    assert!(SessionState::can_transition(Reserved, Running));
    assert!(SessionState::can_transition(Running, Verifying));
    assert!(SessionState::can_transition(Verifying, Succeeded));
    assert!(SessionState::can_transition(Running, Cancelling));
    assert!(SessionState::can_transition(Cancelling, Cancelled));
    assert!(!SessionState::can_transition(Running, Succeeded));
    assert!(!SessionState::can_transition(Queued, Running));
    assert!(!SessionState::can_transition(Reserved, Verifying));
    // Every non-terminal state can be marked FAILED by recovery/interrupts.
    for state in [
        Submitted, Validating, Queued, Paused, Reserved, Running, Verifying, Cancelling,
    ] {
        assert!(SessionState::can_transition(state, Failed));
        assert!(!state.is_terminal());
    }
}

#[test]
fn register_session_is_idempotent_by_request_id_and_records_events() {
    let (_dir, journal) = queued_journal();

    let first = journal
        .register_session(new_session("s-1", "/proj/a", Some("req-1")))
        .unwrap();
    let (session, events) = match first {
        RegisterOutcome::Created { session, events } => (session, events),
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(session.state, SessionState::Queued);
    assert_eq!(session.generation, 2);
    assert_eq!(session.request_id.as_deref(), Some("req-1"));
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].kind, "session.created");
    assert_eq!(events[1].kind, "session.state_changed");
    assert_eq!(events[1].payload["from"], "SUBMITTED");
    assert_eq!(events[1].payload["to"], "VALIDATING");
    assert_eq!(events[2].payload["from"], "VALIDATING");
    assert_eq!(events[2].payload["to"], "QUEUED");
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3]);

    // Duplicate request id returns the existing session, no new events.
    let dup = journal
        .register_session(new_session("s-other", "/proj/other", Some("req-1")))
        .unwrap();
    match dup {
        RegisterOutcome::Existing(existing) => {
            assert_eq!(existing.id, "s-1");
            assert_eq!(existing.workspace_id, "/proj/a");
        }
        other => panic!("expected Existing, got {other:?}"),
    }
    assert_eq!(journal.latest_event_seq().unwrap(), 3);
    assert_eq!(journal.list_sessions(&ListOptions::new()).unwrap().len(), 1);

    // Same workspace lookup and filtering.
    let active = journal
        .active_session_in_workspace("/proj/a", None)
        .unwrap()
        .expect("active session in workspace");
    assert_eq!(active.id, "s-1");
    assert!(journal
        .active_session_in_workspace("/proj/a", Some("s-1"))
        .unwrap()
        .is_none());
    assert!(journal
        .active_session_in_workspace("/proj/unknown", None)
        .unwrap()
        .is_none());
    assert_eq!(journal.count_active_sessions().unwrap(), 1);

    let filtered = journal
        .list_sessions(&ListOptions {
            state: Some(SessionState::Queued),
            workspace_id: Some("/proj/a".into()),
            limit: 10,
        })
        .unwrap();
    assert_eq!(filtered.len(), 1);
    let none = journal
        .list_sessions(&ListOptions {
            state: Some(SessionState::Running),
            workspace_id: None,
            limit: 10,
        })
        .unwrap();
    assert!(none.is_empty());
}

#[test]
fn transitions_bump_generation_and_reject_invalid_ones() {
    let (_dir, journal) = queued_journal();
    register(&journal, "s-1", "/proj/a");

    let (paused, ev) = journal
        .transition_session("s-1", SessionState::Paused, "session.state_changed", json!({}), 2_000)
        .unwrap();
    assert_eq!(paused.state, SessionState::Paused);
    assert_eq!(paused.generation, 3);
    assert_eq!(paused.updated_at, 2_000);
    assert_eq!(ev.seq, 4);
    assert_eq!(ev.payload["from"], "QUEUED");
    assert_eq!(ev.payload["to"], "PAUSED");
    assert_eq!(ev.payload["generation"], 3);

    // PAUSED is not a stepping stone to execution.
    let err = journal
        .transition_session("s-1", SessionState::Running, "session.state_changed", json!({}), 3_000)
        .unwrap_err();
    assert!(matches!(
        err,
        StateError::InvalidTransition {
            from: SessionState::Paused,
            to: SessionState::Running,
            ..
        }
    ));
    assert_eq!(err.code(), "HOPE_INVALID_STATE");
    // Failed transition did not persist anything.
    let after = journal.get_session("s-1").unwrap().unwrap();
    assert_eq!(after.state, SessionState::Paused);
    assert_eq!(after.generation, 3);
    assert_eq!(journal.latest_event_seq().unwrap(), 4);

    let (queued, _) = journal
        .transition_session("s-1", SessionState::Queued, "session.state_changed", json!({}), 3_000)
        .unwrap();
    assert_eq!(queued.generation, 4);
    let (cancelled, ev) = journal
        .transition_session(
            "s-1",
            SessionState::Cancelled,
            "session.state_changed",
            json!({"reason": "user_cancel"}),
            4_000,
        )
        .unwrap();
    assert_eq!(cancelled.state, SessionState::Cancelled);
    assert_eq!(cancelled.generation, 5);
    assert_eq!(ev.payload["reason"], "user_cancel");
    assert_eq!(journal.count_active_sessions().unwrap(), 0);
    assert!(journal
        .active_session_in_workspace("/proj/a", None)
        .unwrap()
        .is_none());

    // Terminal states cannot transition further.
    let err = journal
        .transition_session(
            "s-1",
            SessionState::Failed,
            "session.state_changed",
            json!({}),
            5_000,
        )
        .unwrap_err();
    assert!(matches!(err, StateError::InvalidTransition { .. }));

    // Unknown session id.
    let err = journal
        .transition_session("nope", SessionState::Queued, "session.state_changed", json!({}), 1)
        .unwrap_err();
    assert_eq!(err.code(), "HOPE_SESSION_NOT_FOUND");
    assert!(journal.get_session("nope").unwrap().is_none());

    let events = journal.events_for_session("s-1", 100).unwrap();
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq must be monotonic: {seqs:?}");
}

#[test]
fn events_are_monotonic_bounded_and_retainable() {
    let (_dir, journal) = queued_journal();
    register(&journal, "s-1", "/proj/a"); // seq 1..3
    let ev = journal
        .append_event(None, "governor.pressure_changed", &json!({"state": "high"}), 1_100)
        .unwrap();
    assert_eq!(ev.seq, 4);
    assert!(ev.session_id.is_none());

    let page = journal.events_after(0, None, 100).unwrap();
    assert!(!page.truncated);
    assert_eq!(page.events.len(), 4);
    let page = journal.events_after(2, None, 100).unwrap();
    assert_eq!(page.events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 4]);
    let page = journal.events_after(0, Some("s-1"), 100).unwrap();
    assert_eq!(page.events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    let page = journal.events_after(0, None, 2).unwrap();
    assert!(page.truncated);
    assert_eq!(page.events.len(), 2);

    // Foreign key: events must reference an existing session when session_id is set.
    let err = journal
        .append_event(Some("missing-session"), "x", &json!({}), 1_200)
        .unwrap_err();
    assert!(matches!(err, StateError::Sqlite(_)), "FK must reject unknown session: {err:?}");

    // Retention removes old events but AUTOINCREMENT never reuses seq numbers.
    let max_seq = journal.latest_event_seq().unwrap();
    let removed = journal.prune_events(1_500).unwrap();
    assert_eq!(removed, 4);
    assert_eq!(journal.latest_event_seq().unwrap(), 0);
    let next = journal
        .append_event(None, "after.retention", &json!({}), 3_000)
        .unwrap();
    assert!(next.seq > max_seq, "seq must not be reused after prune: {} <= {}", next.seq, max_seq);
    let all = journal.events_after(0, None, 100).unwrap();
    assert_eq!(all.events.len(), 1);
}

#[test]
fn reservation_ledger_is_atomic_in_the_journal() {
    let (_dir, journal) = queued_journal();
    register(&journal, "s-1", "/proj/a");

    let outcome = journal
        .reserve_session(
            NewReservation {
                id: "res-1".into(),
                session_id: "s-1".into(),
                memory_bytes: 1024,
                cpu_units: 2,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(outcome.session.state, SessionState::Reserved);
    assert_eq!(outcome.session.generation, 3);
    assert_eq!(outcome.reservation.state, "active");
    assert_eq!(outcome.reservation.memory_bytes, 1024);
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(outcome.events[0].kind, "session.state_changed");
    assert_eq!(outcome.events[1].kind, "reservation.created");
    assert_eq!(outcome.events[1].payload["reservation_id"], "res-1");

    let active = journal.active_reservation_for_session("s-1").unwrap().unwrap();
    assert_eq!(active.id, "res-1");
    assert_eq!(journal.active_reservations().unwrap().len(), 1);

    // Cannot reserve a session that is not QUEUED.
    let err = journal
        .reserve_session(
            NewReservation {
                id: "res-2".into(),
                session_id: "s-1".into(),
                memory_bytes: 10,
                cpu_units: 0,
            },
            2_100,
        )
        .unwrap_err();
    assert!(matches!(err, StateError::InvalidTransition { .. }));

    // Release once; second release is rejected (no double release).
    let (released, ev) = journal.release_reservation("res-1", "cancelled", 3_000).unwrap();
    assert_eq!(released.state, "released");
    assert_eq!(ev.kind, "reservation.released");
    assert_eq!(ev.payload["reason"], "cancelled");
    let err = journal.release_reservation("res-1", "again", 3_100).unwrap_err();
    assert!(matches!(err, StateError::ReservationNotActive(_)));
    assert!(journal.active_reservations().unwrap().is_empty());
    assert!(journal.active_reservation_for_session("s-1").unwrap().is_none());
    assert!(matches!(
        journal.release_reservation("missing", "x", 1).unwrap_err(),
        StateError::ReservationNotFound(_)
    ));

    // A second queued session can reserve; the partial unique index enforces
    // at most one active reservation per session at the SQL level too.
    register(&journal, "s-2", "/proj/b");
    let out2 = journal
        .reserve_session(
            NewReservation {
                id: "res-3".into(),
                session_id: "s-2".into(),
                memory_bytes: 1,
                cpu_units: 0,
            },
            4_000,
        )
        .unwrap();
    assert_eq!(out2.session.state, SessionState::Reserved);
}

#[test]
fn process_rows_record_spawn_intent_then_identity() {
    let (_dir, journal) = queued_journal();
    register(&journal, "s-1", "/proj/a");
    let row = journal.record_process_pending("s-1", 1_100).unwrap();
    assert_eq!(row.state, "pending");
    assert_eq!(row.pid, 0);
    assert_eq!(row.start_identity, "");
    assert_eq!(row.group_identity, "");

    let identity = ProcessIdentity::new(4242, 999_999);
    let spawned = journal
        .record_process_spawned(
            row.id,
            4242,
            &identity.encode(),
            &encode_group_identity(4242),
            1_200,
        )
        .unwrap();
    assert_eq!(spawned.state, "running");
    assert_eq!(spawned.pid, 4242);
    assert_eq!(
        ProcessIdentity::decode(&spawned.start_identity),
        Some(identity)
    );
    assert_eq!(decode_group_identity(&spawned.group_identity), 4242);

    // Cannot update a row that is no longer pending.
    let err = journal
        .record_process_spawned(row.id, 99, "v1:99:1", "pgid=99", 1_300)
        .unwrap_err();
    assert!(matches!(err, StateError::InvalidArgument(_)));

    let updated = journal.update_process_state(row.id, "exited", 1_400).unwrap();
    assert_eq!(updated.state, "exited");
    assert_eq!(journal.processes_for_session("s-1").unwrap().len(), 1);
    assert_eq!(journal.all_processes().unwrap().len(), 1);
    assert!(matches!(
        journal.record_process_pending("missing", 1).unwrap_err(),
        StateError::SessionNotFound(_)
    ));
}

#[test]
fn profiles_cache_and_leases_roundtrip() {
    let (_dir, journal) = queued_journal();
    register(&journal, "s-1", "/proj/a");

    let p1 = journal.upsert_profile("fp-1", 500, 300).unwrap();
    assert_eq!(p1.sample_count, 1);
    assert_eq!(p1.peak_estimate, 500);
    assert_eq!(p1.duration_estimate, 300);
    let p2 = journal.upsert_profile("fp-1", 400, 800).unwrap();
    assert_eq!(p2.sample_count, 2);
    assert_eq!(p2.peak_estimate, 500, "peak estimate is conservative max");
    assert_eq!(p2.duration_estimate, 800);
    assert_eq!(journal.get_profile("fp-1").unwrap().unwrap(), p2);
    assert!(journal.get_profile("missing").unwrap().is_none());

    let entry = hope_state::CacheEntryRecord {
        key: "k1".into(),
        digest: "abcd".into(),
        size: 1234,
        last_access: 42,
    };
    journal.put_cache_entry(&entry).unwrap();
    let got: hope_state::CacheEntryRecord = journal.get_cache_entry("k1").unwrap().unwrap();
    assert_eq!(got, entry);

    journal.insert_lease("k1", "s-1", 5_000).unwrap();
    journal.insert_lease("k2", "s-1", 9_000).unwrap();
    assert_eq!(journal.active_lease_count(4_000).unwrap(), 2);
    assert_eq!(journal.active_lease_count(6_000).unwrap(), 1);
    assert_eq!(journal.active_lease_count(9_000).unwrap(), 0);
    assert_eq!(journal.purge_expired_leases(6_000).unwrap(), 1);
    assert_eq!(journal.active_lease_count(6_000).unwrap(), 1);
}

#[test]
fn recovery_marks_interrupted_releases_reservations_and_reports_spawn_gap() {
    let (_dir, journal) = queued_journal();
    register(&journal, "s-1", "/proj/a"); // QUEUED gen 2
    journal
        .reserve_session(
            NewReservation {
                id: "res-1".into(),
                session_id: "s-1".into(),
                memory_bytes: 2048,
                cpu_units: 1,
            },
            1_100,
        )
        .unwrap(); // RESERVED gen 3
    journal
        .transition_session("s-1", SessionState::Running, "session.state_changed", json!({}), 1_200)
        .unwrap(); // RUNNING gen 4
    let pending = journal.record_process_pending("s-1", 1_250).unwrap(); // spawn intent only
    journal.insert_lease("cache-key", "s-1", 2_000).unwrap();
    journal.insert_lease("cache-key-2", "s-1", 9_000).unwrap();
    let seq_before = journal.latest_event_seq().unwrap();

    let options = RecoveryOptions {
        terminate_verified: true,
        graceful: Duration::from_millis(100),
        kill_wait: Duration::from_millis(200),
    };
    let report = recover(&journal, 5_000, &options).unwrap();
    assert_eq!(report.sessions_interrupted, vec!["s-1".to_string()]);
    assert_eq!(report.reservations_released, vec!["res-1".to_string()]);
    assert_eq!(report.processes.len(), 1);
    let proc_report = &report.processes[0];
    assert_eq!(proc_report.row_id, pending.id);
    assert_eq!(proc_report.outcome, outcome::PENDING_SPAWN_GAP);
    assert!(!proc_report.confirmed);
    assert!(report.unconfirmed_cleanup);
    assert_eq!(report.expired_leases_removed, 1);
    assert!(report.events_appended >= 4);
    assert!(journal.latest_event_seq().unwrap() > seq_before);

    // Session is FAILED (interrupted), never success; reservation released.
    let session = journal.get_session("s-1").unwrap().unwrap();
    assert_eq!(session.state, SessionState::Failed);
    assert_eq!(session.generation, 5);
    assert!(journal.active_reservations().unwrap().is_empty());
    assert_eq!(
        journal
            .processes_for_session("s-1")
            .unwrap()
            .first()
            .unwrap()
            .state,
        "unconfirmed"
    );
    let events = journal.events_for_session("s-1", 100).unwrap();
    let interrupted = events
        .iter()
        .find(|e| e.kind == "session.interrupted")
        .expect("session.interrupted event");
    assert_eq!(interrupted.payload["from"], "RUNNING");
    assert_eq!(interrupted.payload["to"], "FAILED");
    assert_eq!(interrupted.payload["reason"], "coordinator_restart");
    assert!(events
        .iter()
        .any(|e| e.kind == "process.reconciliation" && e.payload["outcome"] == "pending_spawn_gap"));
    assert!(events
        .iter()
        .any(|e| e.kind == "reservation.released" && e.payload["reason"] == "recovery"));
    assert_eq!(journal.active_lease_count(5_000).unwrap(), 1);

    // Second recovery is a no-op (idempotent).
    let again = recover(&journal, 6_000, &options).unwrap();
    assert!(again.sessions_interrupted.is_empty());
    assert!(again.reservations_released.is_empty());
    assert!(again.processes.is_empty());
    assert_eq!(again.events_appended, 0);
    assert!(!again.unconfirmed_cleanup);
}

#[test]
fn recovery_terminates_verified_owned_process_and_never_signals_reused_pid() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::open(&dir.path().join("journal.db")).unwrap();

    let spec = SpawnSpec::new("/bin/sleep").arg("30");
    let owned_real = hope_process::OwnedProcess::spawn(&spec).unwrap();
    let mut owned_unrelated = hope_process::OwnedProcess::spawn(&spec).unwrap();
    let real_identity = owned_real.identity().clone();
    let unrelated_actual = owned_unrelated.identity().clone();
    let fake_identity = ProcessIdentity::new(
        unrelated_actual.pid,
        unrelated_actual.start_time_us.wrapping_add(1_234_567),
    );

    // Session A: Running with a verified owned process.
    register(&journal, "s-a", "/proj/a");
    journal
        .reserve_session(
            NewReservation {
                id: "res-a".into(),
                session_id: "s-a".into(),
                memory_bytes: 1000,
                cpu_units: 1,
            },
            1_100,
        )
        .unwrap();
    journal
        .transition_session("s-a", SessionState::Running, "session.state_changed", json!({}), 1_200)
        .unwrap();
    let row_a = journal.record_process_pending("s-a", 1_250).unwrap();
    journal
        .record_process_spawned(
            row_a.id,
            real_identity.pid,
            &real_identity.encode(),
            &encode_group_identity(owned_real.pgid()),
            1_260,
        )
        .unwrap();

    // Session B: Running with a stored identity that does not match the live pid.
    register(&journal, "s-b", "/proj/b");
    journal
        .transition_session("s-b", SessionState::Paused, "session.state_changed", json!({}), 1_100)
        .unwrap();
    journal
        .transition_session("s-b", SessionState::Queued, "session.state_changed", json!({}), 1_110)
        .unwrap();
    journal
        .reserve_session(
            NewReservation {
                id: "res-b".into(),
                session_id: "s-b".into(),
                memory_bytes: 500,
                cpu_units: 0,
            },
            1_120,
        )
        .unwrap();
    journal
        .transition_session("s-b", SessionState::Running, "session.state_changed", json!({}), 1_200)
        .unwrap();
    let row_b = journal.record_process_pending("s-b", 1_250).unwrap();
    journal
        .record_process_spawned(
            row_b.id,
            fake_identity.pid,
            &fake_identity.encode(),
            &encode_group_identity(owned_unrelated.pgid()),
            1_260,
        )
        .unwrap();

    let options = RecoveryOptions {
        terminate_verified: true,
        graceful: Duration::from_millis(300),
        kill_wait: Duration::from_millis(1500),
    };
    let report = recover(&journal, 10_000, &options).unwrap();

    // Verified owned process was terminated.
    let ra = report
        .processes
        .iter()
        .find(|p| p.session_id == "s-a")
        .unwrap();
    assert_eq!(ra.outcome, outcome::TERMINATED);
    assert!(ra.confirmed);
    assert!(live_identity(real_identity.pid).is_none(), "owned process must be dead");

    // Reused pid: identity mismatch, no signal sent, process still alive.
    let rb = report
        .processes
        .iter()
        .find(|p| p.session_id == "s-b")
        .unwrap();
    assert_eq!(rb.outcome, outcome::IDENTITY_MISMATCH);
    assert!(rb.confirmed);
    assert_eq!(
        live_identity(unrelated_actual.pid),
        Some(unrelated_actual.clone()),
        "unrelated process holding the recycled pid must not be signalled"
    );
    assert!(owned_unrelated.try_wait().unwrap().is_none());

    assert_eq!(report.sessions_interrupted.len(), 2);
    assert_eq!(report.reservations_released.len(), 2);
    assert!(!report.unconfirmed_cleanup);
    assert_eq!(
        journal.get_session("s-a").unwrap().unwrap().state,
        SessionState::Failed
    );
    assert_eq!(
        journal.get_session("s-b").unwrap().unwrap().state,
        SessionState::Failed
    );
    assert_eq!(
        journal
            .processes_for_session("s-a")
            .unwrap()
            .first()
            .unwrap()
            .state,
        "terminated"
    );
    assert_eq!(
        journal
            .processes_for_session("s-b")
            .unwrap()
            .first()
            .unwrap()
            .state,
        "stale_identity"
    );
    let events: Vec<EventRecord> = journal.events_for_session("s-a", 100).unwrap();
    assert!(events
        .iter()
        .any(|e| e.kind == "process.reconciliation" && e.payload["outcome"] == "terminated"));

    // Idempotent second pass sees nothing to do and never touches either pid.
    let again = recover(&journal, 11_000, &options).unwrap();
    assert!(again.processes.is_empty());
    assert_eq!(again.events_appended, 0);
    assert_eq!(live_identity(unrelated_actual.pid), Some(unrelated_actual));

    // Cleanup: reaping the real child and killing the unrelated test process.
    drop(owned_real);
    drop(owned_unrelated);
    assert!(live_identity(real_identity.pid).is_none());
    assert!(live_identity(unrelated_actual.pid).is_none());
}

#[test]
fn recovery_observes_without_terminating_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
    let owned = hope_process::OwnedProcess::spawn(
        &SpawnSpec::new("/bin/sleep").arg("30").stdout(StdioMode::Null),
    )
    .unwrap();
    let identity = owned.identity().clone();
    register(&journal, "s-1", "/proj/a");
    journal
        .transition_session("s-1", SessionState::Paused, "session.state_changed", json!({}), 1).unwrap();
    let row = journal.record_process_pending("s-1", 1).unwrap();
    journal
        .record_process_spawned(
            row.id,
            identity.pid,
            &identity.encode(),
            &encode_group_identity(owned.pgid()),
            2,
        )
        .unwrap();

    let options = RecoveryOptions {
        terminate_verified: false,
        graceful: Duration::from_millis(50),
        kill_wait: Duration::from_millis(50),
    };
    let report = recover(&journal, 100, &options).unwrap();
    assert_eq!(report.processes[0].outcome, outcome::VERIFIED_RUNNING);
    assert!(!report.processes[0].confirmed);
    assert!(report.unconfirmed_cleanup);
    assert!(live_identity(identity.pid).is_some(), "process left running by option");
    assert_eq!(
        journal.get_session("s-1").unwrap().unwrap().state,
        SessionState::Failed
    );
    // Row stays running for a later reconciliation pass; at least one event recorded.
    assert_eq!(
        journal.processes_for_session("s-1").unwrap()[0].state,
        "running"
    );
    drop(owned);
    assert!(live_identity(identity.pid).is_none());
}
