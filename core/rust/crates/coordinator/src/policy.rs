//! Policy boundary between the Rust admission authority and planning engines
//! (the Blood policy worker or the Rust-only fallback).
//!
//! The policy engine is a pure planner: it receives an immutable governor
//! snapshot plus the queued candidates and returns proposals tagged with that
//! snapshot's generation. It never mutates state. Rust keeps final admission
//! authority: `Core::apply_policy_proposal` re-validates session state,
//! workspace lock, the live snapshot generation and the resource budget, and
//! only then calls the atomic governor reservation.
//!
//! Two engines exist in this crate:
//! - `RustFallbackPolicy`: conservative single-session-friendly admission in
//!   priority order (used when no `--policy-worker` is configured, or after an
//!   explicit `--policy-fallback-on-worker-failure`). Unknown-demand builds run
//!   alone (only proposed when no reservations are active) and reserve a
//!   conservative share of capacity; profile-backed builds use the observed
//!   peak estimate. It respects the governor's budget and pressure gating.
//! - `PolicyWorkerClient` (in `policy_worker.rs`): framed stdio client for a
//!   Blood policy worker; proposals are validated here before being applied and
//!   stale generations are rejected by the governor.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use hope_governor::{GovernorSnapshot, PressureState};

pub const FALLBACK_ENGINE_NAME: &str = "rust-fallback";
/// Floor for a first-seen (unknown demand) build estimate.
pub const UNKNOWN_BUILD_MEMORY_FLOOR_BYTES: u64 = 512 * 1024 * 1024;
/// Unknown-demand builds reserve this share of memory capacity (so two unknown
/// builds never fit together and each runs alone).
pub const UNKNOWN_BUILD_MEMORY_PERCENT: u64 = 60;
/// Floor for profile-based memory estimates.
pub const MIN_PROFILE_MEMORY_BYTES: u64 = 16 * 1024 * 1024;

/// A candidate admission proposed by the policy engine. `snapshot_generation`
/// must match the governor's live generation when applied.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyProposal {
    pub snapshot_generation: u64,
    pub candidate_id: String,
    pub session_id: String,
    pub memory_bytes: u64,
    pub cpu_units: u32,
    #[serde(default)]
    pub disk_bytes: u64,
}

/// A queued session offered to a policy engine. Wire schema for external
/// policy workers: `{session_id, priority, age_ms, memory_bytes, cpu_units,
/// disk_bytes}`. `profile_known` is internal (not serialized).
///
/// On the wire, `memory_bytes` is `0` when no profile is known for the
/// session's build (unknown demand): the policy worker treats unknown demand
/// as exclusive/conservative (Blood: proposed alone with all available memory,
/// only while no reservations are active). Internally `memory_bytes` holds the
/// coordinator's conservative unknown-demand estimate for `RustFallbackPolicy`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyCandidate {
    pub session_id: String,
    pub priority: String,
    pub age_ms: u64,
    pub memory_bytes: u64,
    pub cpu_units: u32,
    pub disk_bytes: u64,
    #[serde(skip)]
    pub profile_known: bool,
}

impl PolicyCandidate {
    /// Candidate object sent to an external policy worker. Unknown demand is
    /// encoded as `memory_bytes: 0`; profile-backed demand carries its peak
    /// estimate. The internal `profile_known` hint never crosses the wire.
    pub fn wire_value(&self) -> serde_json::Value {
        serde_json::json!({
            "session_id": self.session_id,
            "priority": self.priority,
            "age_ms": self.age_ms,
            "memory_bytes": if self.profile_known { self.memory_bytes } else { 0 },
            "cpu_units": self.cpu_units,
            "disk_bytes": self.disk_bytes,
        })
    }

    pub fn new(
        session_id: impl Into<String>,
        priority: impl Into<String>,
        age_ms: u64,
        memory_bytes: u64,
        cpu_units: u32,
        disk_bytes: u64,
        profile_known: bool,
    ) -> Self {
        PolicyCandidate {
            session_id: session_id.into(),
            priority: priority.into(),
            age_ms,
            memory_bytes,
            cpu_units,
            disk_bytes,
            profile_known,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError {
    pub message: String,
}

impl PolicyError {
    pub fn new(message: impl Into<String>) -> Self {
        PolicyError {
            message: message.into(),
        }
    }
}

/// Pure planner interface. Implementations must not mutate coordinator state.
pub trait PolicyEngine: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn propose(
        &self,
        snapshot: &GovernorSnapshot,
        candidates: &[PolicyCandidate],
    ) -> Result<Vec<PolicyProposal>, PolicyError>;
}

/// Conservative unknown-demand estimate: `min(capacity, max(floor, 60% of capacity))`.
pub fn unknown_build_memory_bytes(snapshot: &GovernorSnapshot) -> u64 {
    match snapshot.capacity.memory_bytes {
        Some(cap) if cap > 0 => {
            let share = ((cap as u128) * UNKNOWN_BUILD_MEMORY_PERCENT as u128 / 100) as u64;
            share.max(UNKNOWN_BUILD_MEMORY_FLOOR_BYTES).min(cap)
        }
        _ => UNKNOWN_BUILD_MEMORY_FLOOR_BYTES,
    }
}

fn is_heavy(snapshot: &GovernorSnapshot, memory_bytes: u64, cpu_units: u32) -> bool {
    let memory_heavy = match snapshot.capacity.memory_bytes {
        Some(cap) => {
            let percent = snapshot.heavy_memory_percent.clamp(1, 100) as u128;
            if cap == 0 {
                memory_bytes > 0
            } else {
                (memory_bytes as u128) * 100 > (cap as u128) * percent
            }
        }
        None => true,
    };
    let cpu_heavy = match (snapshot.capacity.cpu_units, cpu_units > 0) {
        (Some(cap), true) => cap > 0 && (cpu_units as u64) * 2 > cap as u64,
        _ => false,
    };
    memory_heavy || cpu_heavy
}

/// Rust-only fallback engine. Candidates are expected in priority order
/// (the scheduler sorts them); proposals preserve that order and are budgeted
/// greedily against the snapshot.
#[derive(Debug, Default, Clone)]
pub struct RustFallbackPolicy;

impl PolicyEngine for RustFallbackPolicy {
    fn name(&self) -> &'static str {
        FALLBACK_ENGINE_NAME
    }

    fn propose(
        &self,
        snapshot: &GovernorSnapshot,
        candidates: &[PolicyCandidate],
    ) -> Result<Vec<PolicyProposal>, PolicyError> {
        let mut proposals = Vec::new();
        if snapshot.pressure == PressureState::Critical {
            return Ok(proposals);
        }
        let Some(cap_memory) = snapshot.capacity.memory_bytes else {
            return Ok(proposals);
        };
        let mut available_memory = snapshot.available_memory_bytes.unwrap_or(0);
        let mut available_cpu = snapshot.available_cpu_units;
        let mut active_heavy = snapshot.heavy_reservations;
        for candidate in candidates {
            if candidate.memory_bytes == 0 || candidate.memory_bytes > cap_memory {
                continue;
            }
            // Conservative policy for unknown demand: run alone.
            if !candidate.profile_known && snapshot.active_reservations > 0 {
                continue;
            }
            let heavy = is_heavy(snapshot, candidate.memory_bytes, candidate.cpu_units);
            match snapshot.pressure {
                PressureState::Critical => break,
                PressureState::High if heavy => continue,
                PressureState::Elevated if heavy && active_heavy > 0 => continue,
                _ => {}
            }
            if candidate.memory_bytes > available_memory {
                continue;
            }
            if candidate.cpu_units > 0 {
                match available_cpu {
                    Some(avail) if candidate.cpu_units <= avail => {}
                    _ => continue,
                }
            }
            if candidate.disk_bytes > 0 {
                match snapshot.disk_capacity_bytes {
                    Some(cap) if candidate.disk_bytes <= cap => {}
                    _ => continue,
                }
            }
            proposals.push(PolicyProposal {
                snapshot_generation: snapshot.generation,
                candidate_id: format!("rust-fallback-{}", proposals.len() + 1),
                session_id: candidate.session_id.clone(),
                memory_bytes: candidate.memory_bytes,
                cpu_units: candidate.cpu_units,
                disk_bytes: candidate.disk_bytes,
            });
            available_memory -= candidate.memory_bytes;
            if candidate.cpu_units > 0 {
                if let Some(avail) = available_cpu {
                    available_cpu = Some(avail - candidate.cpu_units);
                }
            }
            if heavy {
                active_heavy += 1;
            }
            if !candidate.profile_known {
                // Unknown demand is admitted alone per scheduling pass.
                break;
            }
        }
        Ok(proposals)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProposalRejection {
    pub candidate_id: String,
    pub session_id: String,
    pub code: String,
    pub reason: String,
    /// "policy-worker" or "rust-fallback" (or "governor").
    pub source: String,
}

/// Validates proposals returned by a policy engine before applying them:
/// non-empty candidate/session ids, session must be one of the queued
/// candidates (no duplicates), positive memory, memory/CPU within capacity
/// bounds, and generation not ahead of the snapshot. A generation older than
/// the snapshot is passed through so the governor rejects it as stale
/// (`HOPE_STALE_SNAPSHOT`) with the current generation in the error data.
pub fn validate_proposals(
    snapshot: &GovernorSnapshot,
    candidates: &[PolicyCandidate],
    proposals: &[PolicyProposal],
    source: &str,
) -> (Vec<PolicyProposal>, Vec<ProposalRejection>) {
    let candidate_ids: HashSet<&str> = candidates.iter().map(|c| c.session_id.as_str()).collect();
    let mut seen_sessions: HashSet<&str> = HashSet::new();
    let mut valid = Vec::new();
    let mut rejected = Vec::new();
    for proposal in proposals {
        let mut reject = |code: &str, reason: String| {
            rejected.push(ProposalRejection {
                candidate_id: proposal.candidate_id.clone(),
                session_id: proposal.session_id.clone(),
                code: code.to_string(),
                reason,
                source: source.to_string(),
            });
        };
        if proposal.candidate_id.is_empty() {
            reject("HOPE_REQUEST_INVALID", "proposal candidate_id is empty".into());
            continue;
        }
        if proposal.session_id.is_empty() || !candidate_ids.contains(proposal.session_id.as_str()) {
            reject(
                "HOPE_REQUEST_INVALID",
                format!(
                    "proposal session_id {:?} is not one of the offered candidates",
                    proposal.session_id
                ),
            );
            continue;
        }
        if seen_sessions.contains(proposal.session_id.as_str()) {
            reject(
                "HOPE_REQUEST_INVALID",
                format!(
                    "duplicate proposal for session {}",
                    proposal.session_id
                ),
            );
            continue;
        }
        if proposal.memory_bytes == 0 {
            reject(
                "HOPE_REQUEST_INVALID",
                "proposal memory_bytes must be greater than zero".into(),
            );
            continue;
        }
        match snapshot.capacity.memory_bytes {
            Some(cap) if proposal.memory_bytes > cap => {
                reject(
                    "HOPE_REQUEST_INVALID",
                    format!(
                        "proposal memory_bytes {} exceeds memory capacity {cap}",
                        proposal.memory_bytes
                    ),
                );
                continue;
            }
            None => {
                reject(
                    "HOPE_CAPACITY_UNKNOWN",
                    "memory capacity is unknown; cannot bound proposal".into(),
                );
                continue;
            }
            _ => {}
        }
        if proposal.cpu_units > 0 {
            match snapshot.capacity.cpu_units {
                Some(cap) if proposal.cpu_units <= cap => {}
                Some(cap) => {
                    reject(
                        "HOPE_REQUEST_INVALID",
                        format!(
                            "proposal cpu_units {} exceeds CPU capacity {cap}",
                            proposal.cpu_units
                        ),
                    );
                    continue;
                }
                None => {
                    reject(
                        "HOPE_CAPACITY_UNKNOWN",
                        "CPU capacity is unknown; cannot bound CPU proposal".into(),
                    );
                    continue;
                }
            }
        }
        if proposal.snapshot_generation > snapshot.generation {
            reject(
                "HOPE_STALE_SNAPSHOT",
                format!(
                    "proposal generation {} is ahead of snapshot generation {}",
                    proposal.snapshot_generation, snapshot.generation
                ),
            );
            continue;
        }
        // A generation older than the snapshot is deliberately accepted here:
        // the governor is the authority that rejects it as stale with the
        // current generation reported.
        seen_sessions.insert(proposal.session_id.as_str());
        valid.push(proposal.clone());
    }
    (valid, rejected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hope_governor::{Governor, GovernorConfig, PressureSample};
    use hope_telemetry::MemoryPressureLevel;

    fn governor(memory_cap: Option<u64>, cpu: Option<u32>) -> Governor {
        let config = GovernorConfig {
            memory_cap_bytes: memory_cap,
            safety_reserve_bytes: 0,
            cpu_cap_units: None,
            disk_reserve_bytes: 0,
            heavy_memory_percent: 25,
            ..GovernorConfig::default()
        };
        Governor::new(
            config,
            hope_governor::CapacityInputs {
                physical_memory_bytes: None,
                non_build_demand_bytes: 0,
                cpu_units: cpu,
                disk_available_bytes: Some(10_000_000),
            },
        )
    }

    fn candidate(id: &str, memory: u64, cpu: u32, known: bool) -> PolicyCandidate {
        PolicyCandidate::new(id, "normal", 0, memory, cpu, 0, known)
    }

    #[test]
    fn candidate_wire_schema_matches_contract() {
        let known = PolicyCandidate::new("s-1", "high", 42, 100, 1, 7, true);
        let value = known.wire_value();
        let obj = value.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["age_ms", "cpu_units", "disk_bytes", "memory_bytes", "priority", "session_id"]
        );
        assert!(obj.get("profile_known").is_none(), "internal flag must not leak to workers");
        assert_eq!(obj["memory_bytes"], 100);
        assert_eq!(obj["cpu_units"], 1);
        assert_eq!(obj["disk_bytes"], 7);
        // Unknown demand crosses the wire as memory_bytes == 0 so the policy
        // worker (Blood) runs it alone via its unknown-demand path.
        let unknown = PolicyCandidate::new("s-2", "normal", 5, 1234, 1, 0, false);
        let wire = unknown.wire_value();
        assert_eq!(wire["memory_bytes"], 0);
        assert_eq!(wire["session_id"], "s-2");
    }

    #[test]
    fn unknown_build_estimate_runs_alone_and_respects_capacity() {
        let g = governor(Some(2 * 1024 * 1024 * 1024), Some(8));
        let snap = g.snapshot();
        let estimate = unknown_build_memory_bytes(&snap);
        assert_eq!(estimate, (2u64 * 1024 * 1024 * 1024) * 60 / 100);
        // Small capacity: clamped to capacity and to the floor.
        let g_small = governor(Some(300 * 1024 * 1024), Some(8));
        assert_eq!(unknown_build_memory_bytes(&g_small.snapshot()), 300 * 1024 * 1024);
        let g_medium = governor(Some(600 * 1024 * 1024), Some(8));
        assert_eq!(
            unknown_build_memory_bytes(&g_medium.snapshot()),
            UNKNOWN_BUILD_MEMORY_FLOOR_BYTES
        );
        // No capacity: floor estimate (governor rejects admissions anyway).
        let g_unknown = governor(None, None);
        assert_eq!(unknown_build_memory_bytes(&g_unknown.snapshot()), UNKNOWN_BUILD_MEMORY_FLOOR_BYTES);
    }

    #[test]
    fn fallback_proposes_in_order_within_budget_and_respects_profiles() {
        // Capacity = 1_000_000 bytes (heavy threshold 25% = 250_000).
        let g = governor(Some(1_000_000), Some(4));
        let snap = g.snapshot();
        let candidates = vec![
            candidate("high-1", 200_000, 1, true),
            candidate("normal-1", 300_000, 1, true), // heavy
            candidate("normal-2", 600_000, 0, true), // doesn't fit after first two
            candidate("low-1", 100_000, 0, true),
        ];
        let proposals = RustFallbackPolicy.propose(&snap, &candidates).unwrap();
        let ids: Vec<&str> = proposals.iter().map(|p| p.session_id.as_str()).collect();
        assert_eq!(ids, vec!["high-1", "normal-1", "low-1"]);
        assert!(proposals.iter().all(|p| p.snapshot_generation == snap.generation));
        assert_eq!(proposals[0].candidate_id, "rust-fallback-1");
        let total: u64 = proposals.iter().map(|p| p.memory_bytes).sum();
        assert!(total <= 1_000_000);

        // Unknown-demand candidate runs alone: skipped when any reservation is active.
        let g2 = governor(Some(1_000_000), Some(4));
        let reserved = g2
            .try_reserve(
                hope_governor::ReservationRequest::new("active", 100_000, 0),
                g2.snapshot().generation,
            )
            .unwrap();
        let snap = g2.snapshot();
        let unknown = vec![
            candidate("known", 100_000, 0, true),
            candidate("unknown", 100_000, 0, false),
        ];
        let proposals = RustFallbackPolicy.propose(&snap, &unknown).unwrap();
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].session_id, "known");
        // When idle, the unknown candidate is proposed and stops the batch.
        g2.release(&reserved.id).unwrap();
        let snap = g2.snapshot();
        let candidates = vec![
            candidate("unknown-first", 100_000, 0, false),
            candidate("known-second", 100_000, 0, true),
        ];
        let proposals = RustFallbackPolicy.propose(&snap, &candidates).unwrap();
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].session_id, "unknown-first");
    }

    #[test]
    fn fallback_respects_pressure_gating() {
        let g = governor(Some(1_000_000), Some(4));
        let critical = PressureSample {
            os_level: Some(MemoryPressureLevel::Critical),
            available_bytes: Some(80),
            total_bytes: Some(100),
            swap_used_bytes: Some(0),
        };
        // Drive to Critical.
        g.observe(critical.clone());
        g.observe(critical);
        let snap = g.snapshot();
        assert_eq!(snap.pressure, PressureState::Critical);
        let candidates = vec![candidate("light", 50_000, 0, true)];
        assert!(RustFallbackPolicy.propose(&snap, &candidates).unwrap().is_empty());

        // Step down to High: heavy blocked, light allowed.
        let normal = PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: Some(80),
            total_bytes: Some(100),
            swap_used_bytes: Some(0),
        };
        for _ in 0..10 {
            g.observe(normal.clone());
        }
        let snap = g.snapshot();
        assert_eq!(snap.pressure, PressureState::High);
        let candidates = vec![
            candidate("heavy", 300_000, 0, true),
            candidate("light", 100_000, 0, true),
        ];
        let proposals = RustFallbackPolicy.propose(&snap, &candidates).unwrap();
        let ids: Vec<&str> = proposals.iter().map(|p| p.session_id.as_str()).collect();
        assert_eq!(ids, vec!["light"]);

        // Step down to Elevated: one heavy allowed, a second heavy not.
        for _ in 0..10 {
            g.observe(normal.clone());
        }
        let snap = g.snapshot();
        assert_eq!(snap.pressure, PressureState::Elevated);
        let candidates = vec![
            candidate("heavy-1", 300_000, 0, true),
            candidate("heavy-2", 300_000, 0, true),
            candidate("light", 100_000, 0, true),
        ];
        let proposals = RustFallbackPolicy.propose(&snap, &candidates).unwrap();
        let ids: Vec<&str> = proposals.iter().map(|p| p.session_id.as_str()).collect();
        assert_eq!(ids, vec!["heavy-1", "light"]);
    }

    #[test]
    fn proposal_validation_rejects_bad_bounds_and_lets_governor_reject_stale() {
        let g = governor(Some(1_000_000), Some(4));
        // Bump generation so a stale generation exists.
        let r = g
            .try_reserve(
                hope_governor::ReservationRequest::new("bump", 1_000, 0),
                g.snapshot().generation,
            )
            .unwrap();
        g.release(&r.id).unwrap();
        let snap = g.snapshot();
        assert!(snap.generation >= 2);
        let candidates = vec![
            candidate("s-1", 100_000, 1, true),
            candidate("s-2", 100_000, 1, true),
        ];
        let base = |session: &str, gen: u64, memory: u64, cpu: u32| PolicyProposal {
            snapshot_generation: gen,
            candidate_id: format!("cand-{session}"),
            session_id: session.to_string(),
            memory_bytes: memory,
            cpu_units: cpu,
            disk_bytes: 0,
        };
        let proposals = vec![
            base("s-1", snap.generation, 100_000, 1),            // valid
            base("s-1", snap.generation, 100_000, 1),            // duplicate session
            base("s-missing", snap.generation, 100_000, 1),      // unknown candidate
            base("s-2", snap.generation, 0, 1),                  // zero memory
            base("s-2", snap.generation + 1, 100_000, 1),        // future generation
            base("s-2", snap.generation, 9_000_000, 1),          // over capacity
            base("s-2", snap.generation, 100_000, 99),           // over CPU capacity
            base("s-2", snap.generation - 1, 100_000, 1),        // older -> passes through
        ];
        let (valid, rejected) =
            validate_proposals(&snap, &candidates, &proposals, "policy-worker");
        assert_eq!(valid.len(), 2);
        assert_eq!(valid[0].session_id, "s-1");
        assert_eq!(valid[1].session_id, "s-2");
        // The older generation is passed to the governor, which rejects it.
        assert_eq!(valid[1].snapshot_generation, snap.generation - 1);
        let err = g
            .try_reserve(
                hope_governor::ReservationRequest::new("stale-job", valid[1].memory_bytes, valid[1].cpu_units),
                valid[1].snapshot_generation,
            )
            .unwrap_err();
        assert!(matches!(err, hope_governor::GovernorError::StaleSnapshot { .. }));
        assert_eq!(err.code(), "HOPE_STALE_SNAPSHOT");

        let codes: Vec<&str> = rejected.iter().map(|r| r.code.as_str()).collect();
        assert_eq!(codes.len(), 6);
        assert!(codes.iter().filter(|c| **c == "HOPE_REQUEST_INVALID").count() >= 5);
        assert_eq!(codes.iter().filter(|c| **c == "HOPE_STALE_SNAPSHOT").count(), 1);
        assert!(rejected.iter().all(|r| r.source == "policy-worker"));
        assert!(rejected.iter().all(|r| !r.reason.is_empty()));
    }
}
