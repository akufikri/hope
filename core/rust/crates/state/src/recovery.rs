//! Startup recovery reconciliation (`docs/RECOVERY-ARCH.md`,
//! `docs/DATABASE-DESIGN.md`).
//!
//! Reconciliation never trusts a stored PID: it compares the recorded start
//! identity with the live process. Verified-owned live processes are
//! cancelled with a bounded grace/escalation (when `terminate_verified` is
//! set); a PID that now belongs to a different process is reported as
//! `identity_mismatch` and is never signalled. Non-terminal sessions are
//! marked FAILED with a `session.interrupted` event (no partial work is
//! reported as success), active reservations are released, and expired leases
//! are removed. Running `recover` twice is safe: the second run is a no-op.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use hope_process::{live_identity, terminate_owned, ProcessIdentity};

use crate::{decode_group_identity, EventRecord, Journal, ListOptions, ProcessRow, SessionState, StateError};

pub mod outcome {
    pub const TERMINATED: &str = "terminated";
    pub const EXITED: &str = "exited";
    pub const IDENTITY_MISMATCH: &str = "identity_mismatch";
    pub const PENDING_SPAWN_GAP: &str = "pending_spawn_gap";
    pub const UNCONFIRMED: &str = "unconfirmed";
    pub const UNVERIFIABLE: &str = "unverifiable";
    pub const VERIFIED_RUNNING: &str = "verified_running";
}

#[derive(Debug, Clone)]
pub struct RecoveryOptions {
    /// When true, verified-owned processes still alive at startup (or during a
    /// session cancellation) are cancelled: graceful signal then bounded
    /// escalation.
    pub terminate_verified: bool,
    pub graceful: Duration,
    pub kill_wait: Duration,
}

impl Default for RecoveryOptions {
    fn default() -> Self {
        RecoveryOptions {
            terminate_verified: true,
            graceful: Duration::from_secs(2),
            kill_wait: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessReconciliation {
    pub row_id: i64,
    pub session_id: String,
    pub pid: i32,
    /// One of `outcome::*`.
    pub outcome: String,
    /// Whether the recorded process is confirmed gone / not ours.
    pub confirmed: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryReport {
    pub sessions_interrupted: Vec<String>,
    pub reservations_released: Vec<String>,
    pub processes: Vec<ProcessReconciliation>,
    pub expired_leases_removed: u64,
    pub events_appended: u64,
    /// True when any owned process could not be confirmed cleaned up.
    pub unconfirmed_cleanup: bool,
}

fn nonterminal_states() -> Vec<SessionState> {
    use SessionState::*;
    vec![
        Submitted,
        Validating,
        Queued,
        Paused,
        Reserved,
        Running,
        Verifying,
        Cancelling,
    ]
}

/// Reconciles durable state with the OS after a coordinator crash/restart.
pub fn recover(
    journal: &Journal,
    now_ms: u64,
    options: &RecoveryOptions,
) -> Result<RecoveryReport, StateError> {
    let mut report = RecoveryReport::default();

    // 1. Processes that were pending or running when the previous coordinator stopped.
    let processes = journal.all_processes()?;
    for row in processes
        .into_iter()
        .filter(|p| p.state == "pending" || p.state == "running")
    {
        let (recon, events) = reconcile_process_row(journal, &row, now_ms, options)?;
        report.events_appended += events.len() as u64;
        if !recon.confirmed {
            report.unconfirmed_cleanup = true;
        }
        report.processes.push(recon);
    }

    // 2. Non-terminal sessions are interrupted, never reported as success.
    for state in nonterminal_states() {
        let sessions = journal.list_sessions(&ListOptions {
            state: Some(state),
            workspace_id: None,
            limit: 1000,
        })?;
        for session in sessions {
            let (updated, _event) = journal.transition_session(
                &session.id,
                SessionState::Failed,
                "session.interrupted",
                json!({"reason": "coordinator_restart"}),
                now_ms,
            )?;
            report.events_appended += 1;
            report.sessions_interrupted.push(updated.id);
        }
    }

    // 3. Active reservations become invalid when the coordinator dies.
    for reservation in journal.active_reservations()? {
        let (_, _event) = journal.release_reservation(&reservation.id, "recovery", now_ms)?;
        report.events_appended += 1;
        report.reservations_released.push(reservation.id);
    }

    // 4. Leases that expired while no coordinator was running.
    let removed = journal.purge_expired_leases(now_ms)?;
    report.expired_leases_removed = removed;
    if removed > 0 {
        journal.append_event(
            None,
            "leases.expired",
            &json!({"removed": removed, "reason": "recovery"}),
            now_ms,
        )?;
        report.events_appended += 1;
    }

    Ok(report)
}

/// Reconciles pending/running process rows for one session (used by
/// `session.cancel` for live cancellation). Returns the reconciliations plus
/// the journaled events so the caller can publish them to event subscribers.
pub fn reconcile_session_processes(
    journal: &Journal,
    session_id: &str,
    now_ms: u64,
    options: &RecoveryOptions,
) -> Result<(Vec<ProcessReconciliation>, Vec<EventRecord>), StateError> {
    let mut reconciliations = Vec::new();
    let mut events = Vec::new();
    let rows = journal.processes_for_session(session_id)?;
    for row in rows
        .into_iter()
        .filter(|p| p.state == "pending" || p.state == "running")
    {
        let (recon, row_events) = reconcile_process_row(journal, &row, now_ms, options)?;
        reconciliations.push(recon);
        events.extend(row_events);
    }
    Ok((reconciliations, events))
}

fn record_event(
    journal: &Journal,
    row: &ProcessRow,
    now_ms: u64,
    events: &mut Vec<EventRecord>,
    payload: &Value,
) -> Result<(), StateError> {
    let event = journal.append_event(
        Some(&row.session_id),
        "process.reconciliation",
        payload,
        now_ms,
    )?;
    events.push(event);
    Ok(())
}

fn reconcile_process_row(
    journal: &Journal,
    row: &ProcessRow,
    now_ms: u64,
    options: &RecoveryOptions,
) -> Result<(ProcessReconciliation, Vec<EventRecord>), StateError> {
    let mut events = Vec::new();

    // Journaled spawn intent without an OS identity: we cannot attribute or
    // signal anything. Disclose it as unconfirmed.
    if row.pid <= 0 || row.start_identity.is_empty() {
        journal.update_process_state(row.id, "unconfirmed", now_ms)?;
        let detail = "spawn intent journaled but no pid/start identity was recorded; attribution unconfirmed";
        record_event(
            journal,
            row,
            now_ms,
            &mut events,
            &json!({
                "process_row": row.id,
                "pid": row.pid,
                "outcome": outcome::PENDING_SPAWN_GAP,
                "confirmed": false,
                "detail": detail,
            }),
        )?;
        return Ok((
            ProcessReconciliation {
                row_id: row.id,
                session_id: row.session_id.clone(),
                pid: row.pid,
                outcome: outcome::PENDING_SPAWN_GAP.to_string(),
                confirmed: false,
                detail: Some(detail.to_string()),
            },
            events,
        ));
    }

    let identity = match ProcessIdentity::decode(&row.start_identity) {
        Some(identity) => identity,
        None => {
            journal.update_process_state(row.id, "unconfirmed", now_ms)?;
            let detail = "stored start identity could not be decoded; refusing to signal unverified pid";
            record_event(
                journal,
                row,
                now_ms,
                &mut events,
                &json!({
                    "process_row": row.id,
                    "pid": row.pid,
                    "outcome": outcome::UNVERIFIABLE,
                    "confirmed": false,
                    "detail": detail,
                }),
            )?;
            return Ok((
                ProcessReconciliation {
                    row_id: row.id,
                    session_id: row.session_id.clone(),
                    pid: row.pid,
                    outcome: outcome::UNVERIFIABLE.to_string(),
                    confirmed: false,
                    detail: Some(detail.to_string()),
                },
                events,
            ));
        }
    };
    let pgid = decode_group_identity(&row.group_identity);

    match live_identity(identity.pid) {
        None => {
            journal.update_process_state(row.id, "exited", now_ms)?;
            record_event(
                journal,
                row,
                now_ms,
                &mut events,
                &json!({
                    "process_row": row.id,
                    "pid": identity.pid,
                    "outcome": outcome::EXITED,
                    "confirmed": true,
                }),
            )?;
            Ok((
                ProcessReconciliation {
                    row_id: row.id,
                    session_id: row.session_id.clone(),
                    pid: identity.pid,
                    outcome: outcome::EXITED.to_string(),
                    confirmed: true,
                    detail: Some("recorded process is no longer running".to_string()),
                },
                events,
            ))
        }
        Some(actual) if actual != identity => {
            // PID was reused by an unrelated process: never signal it.
            journal.update_process_state(row.id, "stale_identity", now_ms)?;
            let detail = "pid start identity differs from the recorded identity (PID reuse); no signal sent";
            record_event(
                journal,
                row,
                now_ms,
                &mut events,
                &json!({
                    "process_row": row.id,
                    "pid": identity.pid,
                    "outcome": outcome::IDENTITY_MISMATCH,
                    "confirmed": true,
                    "detail": detail,
                }),
            )?;
            Ok((
                ProcessReconciliation {
                    row_id: row.id,
                    session_id: row.session_id.clone(),
                    pid: identity.pid,
                    outcome: outcome::IDENTITY_MISMATCH.to_string(),
                    confirmed: true,
                    detail: Some(detail.to_string()),
                },
                events,
            ))
        }
        Some(_) => {
            if !options.terminate_verified {
                let detail = "verified owned process left running (terminate_verified=false); cleanup unconfirmed";
                record_event(
                    journal,
                    row,
                    now_ms,
                    &mut events,
                    &json!({
                        "process_row": row.id,
                        "pid": identity.pid,
                        "outcome": outcome::VERIFIED_RUNNING,
                        "confirmed": false,
                        "detail": detail,
                    }),
                )?;
                return Ok((
                    ProcessReconciliation {
                        row_id: row.id,
                        session_id: row.session_id.clone(),
                        pid: identity.pid,
                        outcome: outcome::VERIFIED_RUNNING.to_string(),
                        confirmed: false,
                        detail: Some(detail.to_string()),
                    },
                    events,
                ));
            }
            let cleanup = terminate_owned(&identity, pgid, options.graceful, options.kill_wait);
            if cleanup.remaining.is_empty() && !cleanup.identity_mismatch {
                journal.update_process_state(row.id, "terminated", now_ms)?;
                record_event(
                    journal,
                    row,
                    now_ms,
                    &mut events,
                    &json!({
                        "process_row": row.id,
                        "pid": identity.pid,
                        "outcome": outcome::TERMINATED,
                        "confirmed": true,
                        "group_signal_used": cleanup.group_signal_used,
                        "escalated": cleanup.escalated.iter().map(|i| i.pid).collect::<Vec<_>>(),
                        "exit_status": cleanup.exit_status,
                    }),
                )?;
                Ok((
                    ProcessReconciliation {
                        row_id: row.id,
                        session_id: row.session_id.clone(),
                        pid: identity.pid,
                        outcome: outcome::TERMINATED.to_string(),
                        confirmed: true,
                        detail: Some("verified owned process was cancelled".to_string()),
                    },
                    events,
                ))
            } else {
                journal.update_process_state(row.id, "unconfirmed", now_ms)?;
                let remaining: Vec<i32> = cleanup.remaining.iter().map(|i| i.pid).collect();
                let detail = format!(
                    "cleanup unconfirmed: remaining pids {remaining:?}; notes: {}",
                    cleanup.notes.join("; ")
                );
                record_event(
                    journal,
                    row,
                    now_ms,
                    &mut events,
                    &json!({
                        "process_row": row.id,
                        "pid": identity.pid,
                        "outcome": outcome::UNCONFIRMED,
                        "confirmed": false,
                        "remaining": remaining,
                        "identity_mismatch": cleanup.identity_mismatch,
                        "notes": cleanup.notes,
                    }),
                )?;
                Ok((
                    ProcessReconciliation {
                        row_id: row.id,
                        session_id: row.session_id.clone(),
                        pid: identity.pid,
                        outcome: outcome::UNCONFIRMED.to_string(),
                        confirmed: false,
                        detail: Some(detail),
                    },
                    events,
                ))
            }
        }
    }
}
