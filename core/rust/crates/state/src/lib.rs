//! Embedded durable state (SQLite) for the Hope coordinator.
//!
//! Schema follows `docs/DATABASE-DESIGN.md`: tables `sessions`, `events`,
//! `reservations`, `processes`, `profiles`, `cache_entries`, `leases`, with
//! foreign keys, `UNIQUE(session_id, seq)` on events, schema versioning via
//! `PRAGMA user_version`, transactions for state/reservation changes, a single
//! writer (one `Journal` holds the only `Connection` behind a mutex), and WAL
//! only after a local-filesystem validation check (otherwise rollback journal).
//!
//! Additive columns beyond the design doc: `sessions.request_id` (idempotent
//! submit), `sessions.spec_json` (sanitized build request), timestamps, and
//! `processes.id`/`state` so a spawn intent can be journaled before the OS
//! process exists and reconciled later.
//!
//! Additional columns are additive only; every column named in the design doc
//! is present with its documented name.

pub mod fsutil;
pub mod recovery;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const SCHEMA_VERSION: u32 = 1;
/// Default report/event retention proposal from `docs/DATABASE-DESIGN.md`.
pub const DEFAULT_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;

pub const SCHEMA_V1: &str = r#"
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    request_id TEXT UNIQUE,
    spec_json TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_sessions_workspace_state ON sessions(workspace_id, state);
CREATE INDEX idx_sessions_state ON sessions(state);

CREATE TABLE events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT REFERENCES sessions(id),
    type TEXT NOT NULL,
    payload_redacted TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(session_id, seq)
);
CREATE INDEX idx_events_session ON events(session_id, seq);

CREATE TABLE reservations (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    memory_bytes INTEGER NOT NULL,
    cpu_units INTEGER NOT NULL,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_reservations_one_active_per_session
    ON reservations(session_id) WHERE state = 'active';
CREATE INDEX idx_reservations_session ON reservations(session_id);

CREATE TABLE processes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    pid INTEGER NOT NULL,
    start_identity TEXT NOT NULL,
    group_identity TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX idx_processes_session ON processes(session_id);
CREATE INDEX idx_processes_state ON processes(state);

CREATE TABLE profiles (
    fingerprint TEXT PRIMARY KEY,
    sample_count INTEGER NOT NULL,
    peak_estimate INTEGER NOT NULL,
    duration_estimate INTEGER NOT NULL
);

CREATE TABLE cache_entries (
    key TEXT PRIMARY KEY,
    digest TEXT NOT NULL,
    size INTEGER NOT NULL,
    last_access INTEGER NOT NULL
);

CREATE TABLE leases (
    key TEXT NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (key, session_id)
);
"#;

#[derive(Debug)]
pub enum StateError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    UnsupportedSchemaVersion { found: u32, supported: u32 },
    PathNotPrivate { path: PathBuf, reason: String },
    SessionNotFound(String),
    ReservationNotFound(String),
    ReservationNotActive(String),
    ActiveReservationExists(String),
    ProcessRowNotFound(i64),
    InvalidTransition {
        session_id: String,
        from: SessionState,
        to: SessionState,
    },
    DuplicateRequestId(String),
    InvalidArgument(String),
    CorruptRow(String),
}

impl StateError {
    pub fn code(&self) -> &'static str {
        match self {
            StateError::SessionNotFound(_) => "HOPE_SESSION_NOT_FOUND",
            StateError::ReservationNotFound(_)
            | StateError::ReservationNotActive(_)
            | StateError::ActiveReservationExists(_)
            | StateError::InvalidTransition { .. } => "HOPE_INVALID_STATE",
            StateError::InvalidArgument(_) | StateError::DuplicateRequestId(_) => {
                "HOPE_REQUEST_INVALID"
            }
            _ => "HOPE_INTERNAL",
        }
    }
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::Io(e) => write!(f, "io error: {e}"),
            StateError::Sqlite(e) => write!(f, "sqlite error: {e}"),
            StateError::Json(e) => write!(f, "json error: {e}"),
            StateError::UnsupportedSchemaVersion { found, supported } => write!(
                f,
                "state schema version {found} is newer than supported version {supported}"
            ),
            StateError::PathNotPrivate { path, reason } => {
                write!(f, "{} is not private/safe: {reason}", path.display())
            }
            StateError::SessionNotFound(id) => write!(f, "session {id} not found"),
            StateError::ReservationNotFound(id) => write!(f, "reservation {id} not found"),
            StateError::ReservationNotActive(id) => {
                write!(f, "reservation {id} is not active")
            }
            StateError::ActiveReservationExists(session) => {
                write!(f, "session {session} already has an active reservation")
            }
            StateError::ProcessRowNotFound(id) => write!(f, "process row {id} not found"),
            StateError::InvalidTransition {
                session_id,
                from,
                to,
            } => write!(
                f,
                "invalid session state transition for {session_id}: {} -> {}",
                from.as_str(),
                to.as_str()
            ),
            StateError::DuplicateRequestId(id) => write!(f, "duplicate request id {id}"),
            StateError::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            StateError::CorruptRow(msg) => write!(f, "corrupt state row: {msg}"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<std::io::Error> for StateError {
    fn from(e: std::io::Error) -> Self {
        StateError::Io(e)
    }
}
impl From<rusqlite::Error> for StateError {
    fn from(e: rusqlite::Error) -> Self {
        StateError::Sqlite(e)
    }
}
impl From<serde_json::Error> for StateError {
    fn from(e: serde_json::Error) -> Self {
        StateError::Json(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionState {
    Submitted,
    Validating,
    Queued,
    Paused,
    Reserved,
    Running,
    Verifying,
    Succeeded,
    Failed,
    Cancelling,
    Cancelled,
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionState::Submitted => "SUBMITTED",
            SessionState::Validating => "VALIDATING",
            SessionState::Queued => "QUEUED",
            SessionState::Paused => "PAUSED",
            SessionState::Reserved => "RESERVED",
            SessionState::Running => "RUNNING",
            SessionState::Verifying => "VERIFYING",
            SessionState::Succeeded => "SUCCEEDED",
            SessionState::Failed => "FAILED",
            SessionState::Cancelling => "CANCELLING",
            SessionState::Cancelled => "CANCELLED",
        }
    }

    pub fn parse(value: &str) -> Option<SessionState> {
        Some(match value {
            "SUBMITTED" => SessionState::Submitted,
            "VALIDATING" => SessionState::Validating,
            "QUEUED" => SessionState::Queued,
            "PAUSED" => SessionState::Paused,
            "RESERVED" => SessionState::Reserved,
            "RUNNING" => SessionState::Running,
            "VERIFYING" => SessionState::Verifying,
            "SUCCEEDED" => SessionState::Succeeded,
            "FAILED" => SessionState::Failed,
            "CANCELLING" => SessionState::Cancelling,
            "CANCELLED" => SessionState::Cancelled,
            _ => return None,
        })
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            SessionState::Succeeded | SessionState::Failed | SessionState::Cancelled
        )
    }

    /// State machine from `docs/SPEC.md`. PAUSED is "no new admission", never
    /// SIGSTOP, so a running session cannot transition to PAUSED.
    pub fn can_transition(from: SessionState, to: SessionState) -> bool {
        use SessionState::*;
        match (from, to) {
            (Submitted, Validating)
            | (Submitted, Cancelled)
            | (Submitted, Failed) => true,
            (Validating, Queued) | (Validating, Failed) | (Validating, Cancelled) => true,
            (Queued, Paused) | (Queued, Reserved) | (Queued, Cancelled) | (Queued, Failed) => {
                true
            }
            (Paused, Queued) | (Paused, Cancelled) | (Paused, Failed) => true,
            (Reserved, Running) | (Reserved, Cancelled) | (Reserved, Failed) => true,
            (Running, Verifying) | (Running, Cancelling) | (Running, Failed) => true,
            (Verifying, Succeeded) | (Verifying, Failed) | (Verifying, Cancelling) => true,
            (Cancelling, Cancelled) | (Cancelling, Failed) => true,
            (Succeeded, _) | (Failed, _) | (Cancelled, _) => false,
            _ => false,
        }
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub workspace_id: String,
    pub state: SessionState,
    pub created_at: u64,
    pub updated_at: u64,
    pub generation: u64,
    pub request_id: Option<String>,
    pub spec: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: u64,
    pub session_id: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: Value,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationRecord {
    pub id: String,
    pub session_id: String,
    pub memory_bytes: u64,
    pub cpu_units: u32,
    pub state: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRow {
    pub id: i64,
    pub session_id: String,
    pub pid: i32,
    pub start_identity: String,
    pub group_identity: String,
    pub state: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRecord {
    pub fingerprint: String,
    pub sample_count: u64,
    pub peak_estimate: u64,
    pub duration_estimate: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntryRecord {
    pub key: String,
    pub digest: String,
    pub size: u64,
    pub last_access: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalMode {
    Wal,
    Delete,
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalOptions {
    /// Attempt WAL only when the containing filesystem passes validation.
    pub prefer_wal: bool,
}

impl Default for JournalOptions {
    fn default() -> Self {
        JournalOptions { prefer_wal: true }
    }
}

pub struct Journal {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    journal_mode: JournalMode,
    schema_version: u32,
}

fn to_i64_u64(value: u64, what: &str) -> Result<i64, StateError> {
    if value > i64::MAX as u64 {
        return Err(StateError::InvalidArgument(format!(
            "{what} out of range"
        )));
    }
    Ok(value as i64)
}

fn from_i64(v: i64, what: &str) -> Result<u64, StateError> {
    if v < 0 {
        return Err(StateError::CorruptRow(format!("negative {what}")));
    }
    Ok(v as u64)
}

fn to_i64_i32(value: u64, what: &str) -> Result<i64, StateError> {
    if value > i64::MAX as u64 {
        return Err(StateError::InvalidArgument(format!(
            "{what} out of range"
        )));
    }
    Ok(value as i64)
}

impl Journal {
    /// Opens (creating if needed) a private journal file, validates the
    /// filesystem before enabling WAL, and applies migrations.
    pub fn open(path: &Path) -> Result<Journal, StateError> {
        Journal::open_with(path, JournalOptions::default())
    }

    pub fn open_with(path: &Path, options: JournalOptions) -> Result<Journal, StateError> {
        if let Some(parent) = path.parent() {
            fsutil::ensure_private_dir(parent).map_err(|e| StateError::PathNotPrivate {
                path: parent.to_path_buf(),
                reason: e.to_string(),
            })?;
        }
        fsutil::open_private_file_rw(path).map_err(|e| StateError::PathNotPrivate {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        let wal_eligible = options.prefer_wal
            && fsutil::is_local_filesystem(path.parent().unwrap_or_else(|| Path::new(".")));
        let (conn, schema_version, is_wal) = configure_connection(conn, wal_eligible)?;
        Ok(Journal {
            conn: Mutex::new(conn),
            path: Some(path.to_path_buf()),
            journal_mode: if is_wal {
                JournalMode::Wal
            } else {
                JournalMode::Delete
            },
            schema_version,
        })
    }

    pub fn open_in_memory() -> Result<Journal, StateError> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mode_str: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if mode_str.to_lowercase() != "memory" {
            return Err(StateError::InvalidArgument(format!(
                "unexpected journal mode for in-memory db: {mode_str}"
            )));
        }
        let mut conn = conn;
        let version = migrate(&mut conn)?;
        Ok(Journal {
            conn: Mutex::new(conn),
            path: None,
            journal_mode: JournalMode::Memory,
            schema_version: version,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn journal_mode(&self) -> JournalMode {
        self.journal_mode
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T, StateError>) -> Result<T, StateError> {
        let conn = self.lock_conn();
        f(&conn)
    }

    fn write<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    // ---- sessions ----

    pub fn register_session(&self, new: NewSession) -> Result<RegisterOutcome, StateError> {
        if new.id.is_empty() || new.id.len() > 128 {
            return Err(StateError::InvalidArgument(
                "session id must be 1..=128 bytes".into(),
            ));
        }
        if new.workspace_id.is_empty() {
            return Err(StateError::InvalidArgument(
                "workspace_id must not be empty".into(),
            ));
        }
        let now = to_i64_u64(new.now_ms, "now_ms")?;
        let spec_text = serde_json::to_string(&new.spec)?;
        self.write(|tx| {
            if let Some(rid) = &new.request_id {
                if let Some(existing) = select_session_by_request_id(tx, rid)? {
                    return Ok(RegisterOutcome::Existing(existing));
                }
            }
            tx.execute(
                "INSERT INTO sessions (id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json)
                 VALUES (?1, ?2, ?3, ?4, ?4, 0, ?5, ?6)",
                params![
                    new.id,
                    new.workspace_id,
                    SessionState::Submitted.as_str(),
                    now,
                    new.request_id,
                    spec_text
                ],
            )?;
            let mut session = SessionRecord {
                id: new.id.clone(),
                workspace_id: new.workspace_id.clone(),
                state: SessionState::Submitted,
                created_at: new.now_ms,
                updated_at: new.now_ms,
                generation: 0,
                request_id: new.request_id.clone(),
                spec: new.spec.clone(),
            };
            let mut events = Vec::new();
            events.push(append_event_tx(
                tx,
                Some(&new.id),
                "session.created",
                &json!({
                    "workspace_id": new.workspace_id,
                    "artifact": new.spec.get("artifact"),
                    "priority": new.spec.get("priority"),
                }),
                now,
            )?);
            let (updated, ev) = transition_tx(
                tx,
                session,
                SessionState::Validating,
                "session.state_changed",
                &json!({}),
                now,
            )?;
            session = updated;
            events.push(ev);
            let (updated, ev) = transition_tx(
                tx,
                session,
                SessionState::Queued,
                "session.state_changed",
                &json!({}),
                now,
            )?;
            session = updated;
            events.push(ev);
            Ok(RegisterOutcome::Created { session, events })
        })
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, StateError> {
        self.read(|conn| select_session(conn, id))
    }

    pub fn find_session_by_request_id(
        &self,
        request_id: &str,
    ) -> Result<Option<SessionRecord>, StateError> {
        self.read(|conn| select_session_by_request_id(conn, request_id))
    }

    pub fn list_sessions(&self, options: &ListOptions) -> Result<Vec<SessionRecord>, StateError> {
        let limit = options.limit.clamp(1, 1000) as i64;
        let state = options.state.map(|s| s.as_str().to_string());
        let workspace = options.workspace_id.clone();
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json
                 FROM sessions
                 WHERE (?1 IS NULL OR state = ?1)
                   AND (?2 IS NULL OR workspace_id = ?2)
                 ORDER BY created_at ASC, id ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![state, workspace, limit], row_to_session)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        })
    }

    pub fn count_active_sessions(&self) -> Result<u64, StateError> {
        self.read(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sessions WHERE state NOT IN ('SUCCEEDED','FAILED','CANCELLED')",
                [],
                |r| r.get(0),
            )?;
            Ok(count.max(0) as u64)
        })
    }

    pub fn active_session_in_workspace(
        &self,
        workspace_id: &str,
        exclude_id: Option<&str>,
    ) -> Result<Option<SessionRecord>, StateError> {
        self.read(|conn| {
            conn.query_row(
                "SELECT id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json
                 FROM sessions
                 WHERE workspace_id = ?1
                   AND state NOT IN ('SUCCEEDED','FAILED','CANCELLED')
                   AND (?2 IS NULL OR id != ?2)
                 ORDER BY created_at ASC, id ASC
                 LIMIT 1",
                params![workspace_id, exclude_id],
                row_to_session,
            )
            .optional()?
            .transpose()
        })
    }

    pub fn transition_session(
        &self,
        id: &str,
        to: SessionState,
        event_kind: &str,
        extra: Value,
        now_ms: u64,
    ) -> Result<(SessionRecord, EventRecord), StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let session = select_session(tx, id)?.ok_or_else(|| StateError::SessionNotFound(id.to_string()))?;
            transition_tx(tx, session, to, event_kind, &extra, now)
        })
    }

    /// Updates a non-terminal session's `spec.priority`, bumps generation and
    /// appends `session.priority_changed` (durable; used by `session.set_priority`).
    pub fn update_session_priority(
        &self,
        id: &str,
        priority: &str,
        now_ms: u64,
    ) -> Result<(SessionRecord, EventRecord), StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let mut session = select_session(tx, id)?
                .ok_or_else(|| StateError::SessionNotFound(id.to_string()))?;
            if session.state.is_terminal() {
                return Err(StateError::InvalidArgument(format!(
                    "session {} is terminal ({}) and cannot be reprioritized",
                    session.id, session.state
                )));
            }
            let old = session
                .spec
                .get("priority")
                .and_then(|v| v.as_str())
                .unwrap_or("normal")
                .to_string();
            if let Value::Object(ref mut obj) = session.spec {
                obj.insert("priority".to_string(), json!(priority));
            } else {
                return Err(StateError::CorruptRow("session spec must be a JSON object".into()));
            }
            let spec_json = serde_json::to_string(&session.spec)?;
            let generation = session.generation + 1;
            let updated = tx.execute(
                "UPDATE sessions SET spec_json = ?1, generation = ?2, updated_at = ?3 WHERE id = ?4",
                params![spec_json, generation as i64, now, session.id],
            )?;
            if updated != 1 {
                return Err(StateError::SessionNotFound(session.id.clone()));
            }
            session.generation = generation;
            session.updated_at = now_ms;
            let event = append_event_tx(
                tx,
                Some(&session.id),
                "session.priority_changed",
                &json!({"from": old, "to": priority, "priority": priority}),
                now,
            )?;
            Ok((session, event))
        })
    }

    /// Atomically inserts an active reservation and moves the session from
    /// QUEUED to RESERVED (events: `session.state_changed`, `reservation.created`).
    pub fn reserve_session(
        &self,
        reservation: NewReservation,
        now_ms: u64,
    ) -> Result<ReserveOutcome, StateError> {
        if reservation.id.is_empty() || reservation.id.len() > 128 {
            return Err(StateError::InvalidArgument(
                "reservation id must be 1..=128 bytes".into(),
            ));
        }
        if reservation.memory_bytes == 0 {
            return Err(StateError::InvalidArgument(
                "memory_bytes must be greater than zero".into(),
            ));
        }
        let now = to_i64_u64(now_ms, "now_ms")?;
        let memory = to_i64_i32(reservation.memory_bytes, "memory_bytes")?;
        let cpu = reservation.cpu_units as i64;
        self.write(|tx| {
            let session = select_session(tx, &reservation.session_id)?
                .ok_or_else(|| StateError::SessionNotFound(reservation.session_id.clone()))?;
            if session.state != SessionState::Queued {
                return Err(StateError::InvalidTransition {
                    session_id: session.id.clone(),
                    from: session.state,
                    to: SessionState::Reserved,
                });
            }
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM reservations WHERE session_id = ?1 AND state = 'active' LIMIT 1",
                    params![reservation.session_id],
                    |r| r.get(0),
                )
                .optional()?;
            if existing.is_some() {
                return Err(StateError::ActiveReservationExists(
                    reservation.session_id.clone(),
                ));
            }
            tx.execute(
                "INSERT INTO reservations (id, session_id, memory_bytes, cpu_units, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?5)",
                params![reservation.id, reservation.session_id, memory, cpu, now],
            )?;
            let reservation_record = ReservationRecord {
                id: reservation.id.clone(),
                session_id: reservation.session_id.clone(),
                memory_bytes: reservation.memory_bytes,
                cpu_units: reservation.cpu_units,
                state: "active".to_string(),
                created_at: now_ms,
                updated_at: now_ms,
            };
            let (updated, state_event) = transition_tx(
                tx,
                session,
                SessionState::Reserved,
                "session.state_changed",
                &json!({"reservation_id": reservation.id}),
                now,
            )?;
            let created_event = append_event_tx(
                tx,
                Some(&reservation.session_id),
                "reservation.created",
                &json!({
                    "reservation_id": reservation.id,
                    "memory_bytes": reservation.memory_bytes,
                    "cpu_units": reservation.cpu_units,
                }),
                now,
            )?;
            Ok(ReserveOutcome {
                session: updated,
                reservation: reservation_record,
                events: vec![state_event, created_event],
            })
        })
    }

    pub fn release_reservation(
        &self,
        reservation_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<(ReservationRecord, EventRecord), StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let mut record = select_reservation(tx, reservation_id)?
                .ok_or_else(|| StateError::ReservationNotFound(reservation_id.to_string()))?;
            if record.state != "active" {
                return Err(StateError::ReservationNotActive(reservation_id.to_string()));
            }
            tx.execute(
                "UPDATE reservations SET state = 'released', updated_at = ?1 WHERE id = ?2",
                params![now, reservation_id],
            )?;
            record.state = "released".to_string();
            record.updated_at = now_ms;
            let event = append_event_tx(
                tx,
                Some(&record.session_id),
                "reservation.released",
                &json!({"reservation_id": record.id, "reason": reason}),
                now,
            )?;
            Ok((record, event))
        })
    }

    pub fn active_reservation_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<ReservationRecord>, StateError> {
        self.read(|conn| {
            conn.query_row(
                "SELECT id, session_id, memory_bytes, cpu_units, state, created_at, updated_at
                 FROM reservations WHERE session_id = ?1 AND state = 'active' ORDER BY created_at ASC LIMIT 1",
                params![session_id],
                row_to_reservation,
            )
            .optional()?
            .transpose()
        })
    }

    pub fn active_reservations(&self) -> Result<Vec<ReservationRecord>, StateError> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, memory_bytes, cpu_units, state, created_at, updated_at
                 FROM reservations WHERE state = 'active' ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([], row_to_reservation)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        })
    }

    pub fn reservation(&self, id: &str) -> Result<Option<ReservationRecord>, StateError> {
        self.read(|conn| select_reservation(conn, id))
    }

    // ---- processes ----

    /// Journals spawn intent BEFORE the OS process exists. The row has pid 0
    /// and empty identities so a crash between journal and spawn is detectable.
    pub fn record_process_pending(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<ProcessRow, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            if select_session(tx, session_id)?.is_none() {
                return Err(StateError::SessionNotFound(session_id.to_string()));
            }
            tx.execute(
                "INSERT INTO processes (session_id, pid, start_identity, group_identity, state, created_at, updated_at)
                 VALUES (?1, 0, '', '', 'pending', ?2, ?2)",
                params![session_id, now],
            )?;
            let id = tx.last_insert_rowid();
            let row = select_process(tx, id)?
                .ok_or_else(|| StateError::ProcessRowNotFound(id))?;
            Ok(row)
        })
    }

    /// Records the spawned process identity and process group for a pending row.
    pub fn record_process_spawned(
        &self,
        row_id: i64,
        pid: i32,
        start_identity: &str,
        group_identity: &str,
        now_ms: u64,
    ) -> Result<ProcessRow, StateError> {
        if pid <= 0 {
            return Err(StateError::InvalidArgument("pid must be > 0".into()));
        }
        if start_identity.is_empty() || group_identity.is_empty() {
            return Err(StateError::InvalidArgument(
                "start_identity and group_identity must not be empty".into(),
            ));
        }
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE processes SET pid = ?1, start_identity = ?2, group_identity = ?3,
                     state = 'running', updated_at = ?4
                 WHERE id = ?5 AND state = 'pending'",
                params![pid, start_identity, group_identity, now, row_id],
            )?;
            if changed != 1 {
                return Err(StateError::InvalidArgument(format!(
                    "process row {row_id} is not pending"
                )));
            }
            let row = select_process(tx, row_id)?
                .ok_or_else(|| StateError::ProcessRowNotFound(row_id))?;
            Ok(row)
        })
    }

    pub fn update_process_state(
        &self,
        row_id: i64,
        state: &str,
        now_ms: u64,
    ) -> Result<ProcessRow, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE processes SET state = ?1, updated_at = ?2 WHERE id = ?3",
                params![state, now, row_id],
            )?;
            if changed != 1 {
                return Err(StateError::ProcessRowNotFound(row_id));
            }
            let row = select_process(tx, row_id)?
                .ok_or_else(|| StateError::ProcessRowNotFound(row_id))?;
            Ok(row)
        })
    }

    pub fn processes_for_session(&self, session_id: &str) -> Result<Vec<ProcessRow>, StateError> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, pid, start_identity, group_identity, state, created_at, updated_at
                 FROM processes WHERE session_id = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![session_id], row_to_process)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        })
    }

    pub fn all_processes(&self) -> Result<Vec<ProcessRow>, StateError> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, pid, start_identity, group_identity, state, created_at, updated_at
                 FROM processes ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], row_to_process)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        })
    }

    // ---- events ----

    pub fn append_event(
        &self,
        session_id: Option<&str>,
        kind: &str,
        payload: &Value,
        now_ms: u64,
    ) -> Result<EventRecord, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| append_event_tx(tx, session_id, kind, payload, now))
    }

    pub fn latest_event_seq(&self) -> Result<u64, StateError> {
        self.read(|conn| {
            let seq: i64 = conn.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events",
                [],
                |r| r.get(0),
            )?;
            from_i64(seq, "event seq")
        })
    }

    pub fn events_for_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StateError> {
        let limit = limit.clamp(1, 1000) as i64;
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, session_id, type, payload_redacted, created_at FROM (
                     SELECT seq, session_id, type, payload_redacted, created_at
                     FROM events WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2
                 ) ORDER BY seq ASC",
            )?;
            let rows = stmt.query_map(params![session_id, limit], row_to_event)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        })
    }

    /// Events with `seq > last_seq`, optionally filtered to one session.
    /// `truncated` is true when more rows exist than `limit` allows.
    pub fn events_after(
        &self,
        last_seq: u64,
        session_filter: Option<&str>,
        limit: usize,
    ) -> Result<EventsPage, StateError> {
        let limit = limit.clamp(1, 5000);
        let after = to_i64_u64(last_seq, "last_seq")?;
        let fetch = (limit + 1) as i64;
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, session_id, type, payload_redacted, created_at
                 FROM events
                 WHERE seq > ?1
                   AND (?2 IS NULL OR session_id = ?2)
                 ORDER BY seq ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![after, session_filter, fetch], row_to_event)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            let truncated = out.len() > limit;
            if truncated {
                out.truncate(limit);
            }
            Ok(EventsPage {
                events: out,
                truncated,
            })
        })
    }

    /// Retention: removes events older than `older_than_ms` (created_at < cutoff).
    pub fn prune_events(&self, older_than_ms: u64) -> Result<usize, StateError> {
        let cutoff = to_i64_u64(older_than_ms, "older_than_ms")?;
        self.write(|tx| {
            let removed = tx.execute("DELETE FROM events WHERE created_at < ?1", params![cutoff])?;
            Ok(removed)
        })
    }

    // ---- profiles / cache / leases ----

    pub fn upsert_profile(
        &self,
        fingerprint: &str,
        peak_estimate: u64,
        duration_estimate: u64,
    ) -> Result<ProfileRecord, StateError> {
        if fingerprint.is_empty() {
            return Err(StateError::InvalidArgument(
                "fingerprint must not be empty".into(),
            ));
        }
        let peak = to_i64_u64(peak_estimate, "peak_estimate")?;
        let duration = to_i64_u64(duration_estimate, "duration_estimate")?;
        self.write(|tx| {
            let existing: Option<(i64, i64, i64)> = tx
                .query_row(
                    "SELECT sample_count, peak_estimate, duration_estimate FROM profiles WHERE fingerprint = ?1",
                    params![fingerprint],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (sample_count, peak_new, duration_new) = match existing {
                Some((count, peak_old, dur_old)) => (
                    count + 1,
                    peak_old.max(peak),
                    dur_old.max(duration),
                ),
                None => (1, peak, duration),
            };
            tx.execute(
                "INSERT INTO profiles (fingerprint, sample_count, peak_estimate, duration_estimate)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(fingerprint) DO UPDATE SET
                     sample_count = excluded.sample_count,
                     peak_estimate = excluded.peak_estimate,
                     duration_estimate = excluded.duration_estimate",
                params![fingerprint, sample_count, peak_new, duration_new],
            )?;
            Ok(ProfileRecord {
                fingerprint: fingerprint.to_string(),
                sample_count: sample_count as u64,
                peak_estimate: peak_new as u64,
                duration_estimate: duration_new as u64,
            })
        })
    }

    pub fn get_profile(&self, fingerprint: &str) -> Result<Option<ProfileRecord>, StateError> {
        self.read(|conn| {
            conn.query_row(
                "SELECT fingerprint, sample_count, peak_estimate, duration_estimate
                 FROM profiles WHERE fingerprint = ?1",
                params![fingerprint],
                |r| {
                    Ok(ProfileRecord {
                        fingerprint: r.get(0)?,
                        sample_count: r.get::<_, i64>(1)?.max(0) as u64,
                        peak_estimate: r.get::<_, i64>(2)?.max(0) as u64,
                        duration_estimate: r.get::<_, i64>(3)?.max(0) as u64,
                    })
                },
            )
            .optional()
            .map_err(StateError::Sqlite)
        })
    }

    /// Stores cache metadata (used by the future cache layer; schema is ready).
    pub fn put_cache_entry(&self, entry: &CacheEntryRecord) -> Result<(), StateError> {
        let size = to_i64_u64(entry.size, "size")?;
        let access = to_i64_u64(entry.last_access, "last_access")?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO cache_entries (key, digest, size, last_access)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET
                     digest = excluded.digest,
                     size = excluded.size,
                     last_access = excluded.last_access",
                params![entry.key, entry.digest, size, access],
            )?;
            Ok(())
        })
    }

    pub fn get_cache_entry(&self, key: &str) -> Result<Option<CacheEntryRecord>, StateError> {
        self.read(|conn| {
            conn.query_row(
                "SELECT key, digest, size, last_access FROM cache_entries WHERE key = ?1",
                params![key],
                |r| {
                    Ok(CacheEntryRecord {
                        key: r.get(0)?,
                        digest: r.get(1)?,
                        size: r.get::<_, i64>(2)?.max(0) as u64,
                        last_access: r.get::<_, i64>(3)?.max(0) as u64,
                    })
                },
            )
            .optional()
            .map_err(StateError::Sqlite)
        })
    }

    /// All cache metadata entries ordered least-recently-used first.
    pub fn list_cache_entries(&self) -> Result<Vec<CacheEntryRecord>, StateError> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT key, digest, size, last_access FROM cache_entries ORDER BY last_access ASC, key ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(CacheEntryRecord {
                    key: r.get(0)?,
                    digest: r.get(1)?,
                    size: r.get::<_, i64>(2)?.max(0) as u64,
                    last_access: r.get::<_, i64>(3)?.max(0) as u64,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Updates a cache entry's last-access time (LRU bookkeeping).
    pub fn touch_cache_entry(&self, key: &str, now_ms: u64) -> Result<bool, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE cache_entries SET last_access = ?1 WHERE key = ?2",
                params![now, key],
            )?;
            Ok(changed == 1)
        })
    }

    /// Removes cache metadata for `key`; returns whether a row was removed.
    pub fn delete_cache_entry(&self, key: &str) -> Result<bool, StateError> {
        self.write(|tx| {
            let removed = tx.execute("DELETE FROM cache_entries WHERE key = ?1", params![key])?;
            Ok(removed == 1)
        })
    }

    /// True when `key` has at least one lease that has not expired at `now_ms`.
    pub fn key_has_active_lease(&self, key: &str, now_ms: u64) -> Result<bool, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.read(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM leases WHERE key = ?1 AND expires_at > ?2",
                params![key, now],
                |r| r.get(0),
            )?;
            Ok(count > 0)
        })
    }

    /// Removes all leases for `key`; returns how many rows were removed.
    pub fn delete_leases_for_key(&self, key: &str) -> Result<usize, StateError> {
        self.write(|tx| {
            let removed = tx.execute("DELETE FROM leases WHERE key = ?1", params![key])?;
            Ok(removed)
        })
    }

    pub fn insert_lease(
        &self,
        key: &str,
        session_id: &str,
        expires_at_ms: u64,
    ) -> Result<(), StateError> {
        let expires = to_i64_u64(expires_at_ms, "expires_at_ms")?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO leases (key, session_id, expires_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key, session_id) DO UPDATE SET expires_at = excluded.expires_at",
                params![key, session_id, expires],
            )?;
            Ok(())
        })
    }

    /// Removes leases whose expiry is at or before `now_ms`; returns the count.
    pub fn purge_expired_leases(&self, now_ms: u64) -> Result<u64, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.write(|tx| {
            let removed = tx.execute("DELETE FROM leases WHERE expires_at <= ?1", params![now])?;
            Ok(removed as u64)
        })
    }

    /// Removes one lease (`key`, `session_id`); returns whether it existed.
    pub fn delete_lease(&self, key: &str, session_id: &str) -> Result<bool, StateError> {
        self.write(|tx| {
            let removed = tx.execute(
                "DELETE FROM leases WHERE key = ?1 AND session_id = ?2",
                params![key, session_id],
            )?;
            Ok(removed == 1)
        })
    }

    pub fn active_lease_count(&self, now_ms: u64) -> Result<u64, StateError> {
        let now = to_i64_u64(now_ms, "now_ms")?;
        self.read(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM leases WHERE expires_at > ?1",
                params![now],
                |r| r.get(0),
            )?;
            Ok(count.max(0) as u64)
        })
    }
}

fn configure_connection(
    mut conn: Connection,
    wal_eligible: bool,
) -> Result<(Connection, u32, bool), StateError> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let mut is_wal = false;
    if wal_eligible {
        // Validate by asking SQLite for WAL and confirming it was accepted.
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if mode.eq_ignore_ascii_case("wal") {
            is_wal = true;
        } else {
            let _: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        }
    } else {
        let _: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    let version = migrate(&mut conn)?;
    Ok((conn, version, is_wal))
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<u32, StateError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 0 || version > SCHEMA_VERSION as i64 {
        return Err(StateError::UnsupportedSchemaVersion {
            found: version.max(0) as u32,
            supported: SCHEMA_VERSION,
        });
    }
    if version < 1 {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA_V1)?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()?;
    }
    Ok(version.max(1) as u32)
}

fn append_event_tx(
    tx: &Transaction<'_>,
    session_id: Option<&str>,
    kind: &str,
    payload: &Value,
    now: i64,
) -> Result<EventRecord, StateError> {
    let payload_text = serde_json::to_string(payload)?;
    tx.execute(
        "INSERT INTO events (session_id, type, payload_redacted, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![session_id, kind, payload_text, now],
    )?;
    let seq = tx.last_insert_rowid();
    Ok(EventRecord {
        seq: seq.max(0) as u64,
        session_id: session_id.map(|s| s.to_string()),
        kind: kind.to_string(),
        payload: payload.clone(),
        created_at: now.max(0) as u64,
    })
}

fn state_payload(from: SessionState, to: SessionState, generation: u64, extra: &Value) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("from".into(), Value::String(from.as_str().into()));
    map.insert("to".into(), Value::String(to.as_str().into()));
    map.insert("generation".into(), Value::from(generation));
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            map.entry(k.clone()).or_insert_with(|| v.clone());
        }
    } else if !extra.is_null() {
        map.insert("detail".into(), extra.clone());
    }
    Value::Object(map)
}

fn transition_tx(
    tx: &Transaction<'_>,
    session: SessionRecord,
    to: SessionState,
    event_kind: &str,
    extra: &Value,
    now: i64,
) -> Result<(SessionRecord, EventRecord), StateError> {
    let from = session.state;
    if !SessionState::can_transition(from, to) {
        return Err(StateError::InvalidTransition {
            session_id: session.id,
            from,
            to,
        });
    }
    let new_generation = session.generation + 1;
    tx.execute(
        "UPDATE sessions SET state = ?1, generation = ?2, updated_at = ?3 WHERE id = ?4",
        params![to.as_str(), new_generation as i64, now, session.id],
    )?;
    let payload = state_payload(from, to, new_generation, extra);
    let event = append_event_tx(tx, Some(&session.id), event_kind, &payload, now)?;
    let updated = SessionRecord {
        state: to,
        generation: new_generation,
        updated_at: now.max(0) as u64,
        ..session
    };
    Ok((updated, event))
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SessionRecord, StateError>> {
    let state_text: String = row.get(2)?;
    let spec_text: String = row.get(7)?;
    Ok((|| {
        let state = SessionState::parse(&state_text)
            .ok_or_else(|| StateError::CorruptRow(format!("unknown session state {state_text}")))?;
        let spec: Value = serde_json::from_str(&spec_text)?;
        Ok(SessionRecord {
            id: row.get(0)?,
            workspace_id: row.get(1)?,
            state,
            created_at: from_i64(row.get::<_, i64>(3)?, "created_at")?,
            updated_at: from_i64(row.get::<_, i64>(4)?, "updated_at")?,
            generation: from_i64(row.get::<_, i64>(5)?, "generation")?,
            request_id: row.get(6)?,
            spec,
        })
    })())
}

const SESSION_COLUMNS: &str = "id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json";

fn select_session(conn: &Connection, id: &str) -> Result<Option<SessionRecord>, StateError> {
    conn.query_row(
        &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
        params![id],
        row_to_session,
    )
    .optional()?
    .transpose()
}

fn select_session_by_request_id(
    conn: &Connection,
    request_id: &str,
) -> Result<Option<SessionRecord>, StateError> {
    conn.query_row(
        &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE request_id = ?1"),
        params![request_id],
        row_to_session,
    )
    .optional()?
    .transpose()
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<EventRecord, StateError>> {
    let payload_text: String = row.get(3)?;
    Ok((|| {
        let payload: Value = serde_json::from_str(&payload_text)?;
        Ok(EventRecord {
            seq: from_i64(row.get::<_, i64>(0)?, "seq")?,
            session_id: row.get(1)?,
            kind: row.get(2)?,
            payload,
            created_at: from_i64(row.get::<_, i64>(4)?, "created_at")?,
        })
    })())
}

fn row_to_reservation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<ReservationRecord, StateError>> {
    Ok((|| {
        Ok(ReservationRecord {
            id: row.get(0)?,
            session_id: row.get(1)?,
            memory_bytes: from_i64(row.get::<_, i64>(2)?, "memory_bytes")?,
            cpu_units: u32::try_from(row.get::<_, i64>(3)?)
                .map_err(|_| StateError::CorruptRow("cpu_units".into()))?,
            state: row.get(4)?,
            created_at: from_i64(row.get::<_, i64>(5)?, "created_at")?,
            updated_at: from_i64(row.get::<_, i64>(6)?, "updated_at")?,
        })
    })())
}

fn select_reservation(
    conn: &Connection,
    id: &str,
) -> Result<Option<ReservationRecord>, StateError> {
    conn.query_row(
        "SELECT id, session_id, memory_bytes, cpu_units, state, created_at, updated_at
         FROM reservations WHERE id = ?1",
        params![id],
        row_to_reservation,
    )
    .optional()?
    .transpose()
}

fn row_to_process(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ProcessRow, StateError>> {
    Ok((|| {
        Ok(ProcessRow {
            id: row.get(0)?,
            session_id: row.get(1)?,
            pid: row.get(2)?,
            start_identity: row.get(3)?,
            group_identity: row.get(4)?,
            state: row.get(5)?,
            created_at: from_i64(row.get::<_, i64>(6)?, "created_at")?,
            updated_at: from_i64(row.get::<_, i64>(7)?, "updated_at")?,
        })
    })())
}

fn select_process(tx: &Transaction<'_>, id: i64) -> Result<Option<ProcessRow>, StateError> {
    tx.query_row(
        "SELECT id, session_id, pid, start_identity, group_identity, state, created_at, updated_at
         FROM processes WHERE id = ?1",
        params![id],
        row_to_process,
    )
    .optional()?
    .transpose()
}

/// Encodes the process-group column (`pgid=<n>`).
pub fn encode_group_identity(pgid: i32) -> String {
    format!("pgid={pgid}")
}

/// Decodes the process-group column; malformed values yield 0 (no group signal).
pub fn decode_group_identity(text: &str) -> i32 {
    text.strip_prefix("pgid=")
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct NewSession {
    pub id: String,
    pub workspace_id: String,
    pub request_id: Option<String>,
    pub spec: Value,
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RegisterOutcome {
    Created {
        session: SessionRecord,
        events: Vec<EventRecord>,
    },
    Existing(SessionRecord),
}

#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    pub state: Option<SessionState>,
    pub workspace_id: Option<String>,
    pub limit: usize,
}

impl ListOptions {
    pub fn new() -> Self {
        ListOptions {
            state: None,
            workspace_id: None,
            limit: 100,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewReservation {
    pub id: String,
    pub session_id: String,
    pub memory_bytes: u64,
    pub cpu_units: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReserveOutcome {
    pub session: SessionRecord,
    pub reservation: ReservationRecord,
    pub events: Vec<EventRecord>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventsPage {
    pub events: Vec<EventRecord>,
    pub truncated: bool,
}
