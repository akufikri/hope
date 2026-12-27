//! Global atomic resource governor (H07).
//!
//! Rust owns reservations. A reservation is admitted atomically against a
//! snapshot generation: if anything admission-relevant changed (a reservation
//! was granted/released, the pressure state moved, capacity changed), an older
//! generation is rejected as stale and the caller must refresh its snapshot.
//!
//! Capacity model (`docs/RESOURCE-GOVERNOR.md`):
//!   budget   = min(configured_memory_cap, physical - non_build_demand)
//!   capacity = budget - safety_reserve
//! `non_build_demand` is the caller's estimate of memory used by everything
//! except Hope-managed running builds (do not subtract running managed memory
//! twice: running reservations are tracked separately in `reserved_memory`).
//! Unknown physical memory stays `None` (no fake zero) and makes memory
//! admission fail closed with `CapacityUnknown`.
//!
//! Pressure states: Normal -> Elevated -> High -> Critical.
//! - Upward transitions need `min_dwell_samples` consecutive samples at the
//!   higher raw level, then jump directly to the raw level.
//! - Downward transitions step one level and need `recovery_stable_samples`
//!   consecutive samples below the current state (default 10) and at least
//!   `min_dwell_samples` samples in the current state (hysteresis + dwell).
//! - If no sensor yields a raw level, the state is unchanged and the update is
//!   reported as `unknown: true`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use hope_telemetry::{MemoryPressureLevel, TelemetrySnapshot};

pub const DEFAULT_MEMORY_RESERVE_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_DISK_RESERVE_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_HEAVY_MEMORY_PERCENT: u32 = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureState {
    Normal,
    Elevated,
    High,
    Critical,
}

impl PressureState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PressureState::Normal => "normal",
            PressureState::Elevated => "elevated",
            PressureState::High => "high",
            PressureState::Critical => "critical",
        }
    }

    fn from_memory_level(level: MemoryPressureLevel) -> PressureState {
        match level {
            MemoryPressureLevel::Normal => PressureState::Normal,
            MemoryPressureLevel::Warning => PressureState::Elevated,
            MemoryPressureLevel::Critical => PressureState::Critical,
        }
    }

    fn step_down(self) -> PressureState {
        match self {
            PressureState::Critical => PressureState::High,
            PressureState::High => PressureState::Elevated,
            PressureState::Elevated => PressureState::Normal,
            PressureState::Normal => PressureState::Normal,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PressurePolicy {
    /// Target sampling interval; the caller is expected to sample at this rate.
    pub sample_interval_ms: u64,
    /// Consecutive samples below the current state needed to step down one level.
    pub recovery_stable_samples: u32,
    /// Minimum number of samples a state must be held / a higher raw level must
    /// persist before a transition (dwell + upward hysteresis).
    pub min_dwell_samples: u32,
    /// Available/total memory below this percentage suggests Elevated.
    pub available_elevated_percent: u32,
    /// Available/total memory below this percentage suggests High.
    pub available_high_percent: u32,
    /// Available/total memory below this percentage suggests Critical.
    pub available_critical_percent: u32,
    /// Swap growth between two samples that suggests Elevated.
    pub swap_growth_elevated_bytes: u64,
    /// Swap growth between two samples that suggests High.
    pub swap_growth_high_bytes: u64,
}

impl Default for PressurePolicy {
    fn default() -> Self {
        PressurePolicy {
            sample_interval_ms: 1000,
            recovery_stable_samples: 10,
            min_dwell_samples: 2,
            available_elevated_percent: 20,
            available_high_percent: 12,
            available_critical_percent: 6,
            swap_growth_elevated_bytes: 32 * 1024 * 1024,
            swap_growth_high_bytes: 128 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernorConfig {
    /// Configured cap on (physical usage for builds + reserve). `None` means
    /// only physical memory bounds the budget.
    pub memory_cap_bytes: Option<u64>,
    pub safety_reserve_bytes: u64,
    /// Optional cap on CPU units (logical cores); never exceeds detected cores.
    pub cpu_cap_units: Option<u32>,
    pub disk_reserve_bytes: u64,
    /// A reservation is "heavy" when its memory demand exceeds this percentage
    /// of memory capacity, or it requests more than half of CPU capacity.
    pub heavy_memory_percent: u32,
    pub pressure: PressurePolicy,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        GovernorConfig {
            memory_cap_bytes: None,
            safety_reserve_bytes: DEFAULT_MEMORY_RESERVE_BYTES,
            cpu_cap_units: None,
            disk_reserve_bytes: DEFAULT_DISK_RESERVE_BYTES,
            heavy_memory_percent: DEFAULT_HEAVY_MEMORY_PERCENT,
            pressure: PressurePolicy::default(),
        }
    }
}

/// Explicit runtime policy update (`governor.set`). Omitted fields stay
/// unchanged. Active reservations are never revoked: updates that would make
/// capacity smaller than the currently reserved memory/CPU are rejected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernorPolicyUpdate {
    #[serde(default)]
    pub memory_cap_bytes: Option<u64>,
    #[serde(default)]
    pub cpu_cap_units: Option<u32>,
    #[serde(default)]
    pub safety_reserve_bytes: Option<u64>,
    #[serde(default)]
    pub disk_reserve_bytes: Option<u64>,
}

impl GovernorPolicyUpdate {
    pub fn is_empty(&self) -> bool {
        self.memory_cap_bytes.is_none()
            && self.cpu_cap_units.is_none()
            && self.safety_reserve_bytes.is_none()
            && self.disk_reserve_bytes.is_none()
    }

    fn validate(&self) -> Result<(), GovernorError> {
        if self.is_empty() {
            return Err(GovernorError::InvalidDemand(
                "at least one governor policy limit is required".to_string(),
            ));
        }
        if self.memory_cap_bytes == Some(0) {
            return Err(GovernorError::InvalidDemand(
                "memory_cap_bytes must be greater than zero".to_string(),
            ));
        }
        if self.cpu_cap_units == Some(0) {
            return Err(GovernorError::InvalidDemand(
                "cpu_cap_units must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyUpdateOutcome {
    pub snapshot: GovernorSnapshot,
    pub changed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapacityInputs {
    pub physical_memory_bytes: Option<u64>,
    /// Estimated memory used by everything except Hope-managed builds.
    pub non_build_demand_bytes: u64,
    pub cpu_units: Option<u32>,
    pub disk_available_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Capacity {
    /// Effective build memory capacity, or `None` when it cannot be computed.
    pub memory_bytes: Option<u64>,
    pub cpu_units: Option<u32>,
    pub memory_cap_bytes: Option<u64>,
    pub physical_memory_bytes: Option<u64>,
    pub non_build_demand_bytes: u64,
    pub safety_reserve_bytes: u64,
    pub cpu_cap_units: Option<u32>,
    pub disk_reserve_bytes: u64,
}

impl Capacity {
    fn compute(config: &GovernorConfig, inputs: &CapacityInputs) -> Capacity {
        let physical = inputs.physical_memory_bytes;
        let non_build = inputs.non_build_demand_bytes;
        let budget = match (config.memory_cap_bytes, physical) {
            (Some(cap), Some(phys)) => Some(cap.min(phys.saturating_sub(non_build))),
            (Some(cap), None) => Some(cap),
            (None, Some(phys)) => Some(phys.saturating_sub(non_build)),
            (None, None) => None,
        };
        let memory_bytes = budget.map(|b| b.saturating_sub(config.safety_reserve_bytes));
        let cpu_units = match (config.cpu_cap_units, inputs.cpu_units) {
            (Some(cap), Some(detected)) => Some(cap.min(detected)),
            (Some(cap), None) => Some(cap),
            (None, Some(detected)) => Some(detected),
            (None, None) => None,
        };
        Capacity {
            memory_bytes,
            cpu_units,
            memory_cap_bytes: config.memory_cap_bytes,
            physical_memory_bytes: physical,
            non_build_demand_bytes: non_build,
            safety_reserve_bytes: config.safety_reserve_bytes,
            cpu_cap_units: config.cpu_cap_units,
            disk_reserve_bytes: config.disk_reserve_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdmissionSummary {
    pub light: String,
    pub heavy: String,
    pub maintenance_deferred: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernorSnapshot {
    pub generation: u64,
    pub pressure: PressureState,
    pub admission: AdmissionSummary,
    /// Heavy classification threshold (demand percent of memory capacity).
    pub heavy_memory_percent: u32,
    pub capacity: Capacity,
    pub reserved_memory_bytes: u64,
    pub reserved_cpu_units: u32,
    pub available_memory_bytes: Option<u64>,
    pub available_cpu_units: Option<u32>,
    pub disk_available_bytes: Option<u64>,
    pub disk_capacity_bytes: Option<u64>,
    pub active_reservations: usize,
    pub heavy_reservations: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationRequest {
    pub job_id: String,
    pub memory_bytes: u64,
    pub cpu_units: u32,
    pub disk_bytes: u64,
}

impl ReservationRequest {
    pub fn new(job_id: impl Into<String>, memory_bytes: u64, cpu_units: u32) -> Self {
        ReservationRequest {
            job_id: job_id.into(),
            memory_bytes,
            cpu_units,
            disk_bytes: 0,
        }
    }

    pub fn with_disk(mut self, disk_bytes: u64) -> Self {
        self.disk_bytes = disk_bytes;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reservation {
    pub id: String,
    pub job_id: String,
    pub memory_bytes: u64,
    pub cpu_units: u32,
    pub disk_bytes: u64,
    pub heavy: bool,
    /// Governor generation immediately after this reservation was granted.
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernorError {
    InvalidDemand(String),
    StaleSnapshot { provided: u64, current: u64 },
    AlreadyReserved { job_id: String },
    CapacityUnknown,
    CpuCapacityUnknown,
    PressureClosed { state: PressureState },
    HeavyAdmissionReduced { state: PressureState, active_heavy: usize },
    BudgetInsufficient {
        requested_memory: u64,
        reserved_memory: u64,
        memory_capacity: Option<u64>,
        requested_cpu: u32,
        reserved_cpu: u32,
        cpu_capacity: Option<u32>,
    },
    DiskUnknown,
    DiskInsufficient { requested: u64, available: u64 },
    UnknownReservation { id: String },
    AlreadyReleased { id: String },
    ReservationsExceedCapacity {
        reserved_memory_bytes: u64,
        memory_capacity: Option<u64>,
        reserved_cpu_units: u32,
        cpu_capacity: Option<u32>,
    },
}

impl GovernorError {
    /// Protocol error code (`docs/SPEC.md` error taxonomy).
    pub fn code(&self) -> &'static str {
        match self {
            GovernorError::InvalidDemand(_) => "HOPE_REQUEST_INVALID",
            GovernorError::StaleSnapshot { .. } => "HOPE_STALE_SNAPSHOT",
            GovernorError::AlreadyReserved { .. } => "HOPE_INVALID_STATE",
            GovernorError::CapacityUnknown | GovernorError::CpuCapacityUnknown => {
                "HOPE_CAPACITY_UNKNOWN"
            }
            GovernorError::PressureClosed { .. } | GovernorError::HeavyAdmissionReduced { .. } => {
                "HOPE_PRESSURE_WAIT"
            }
            GovernorError::BudgetInsufficient { .. } | GovernorError::DiskInsufficient { .. } => {
                "HOPE_BUDGET_INSUFFICIENT"
            }
            GovernorError::DiskUnknown => "HOPE_CAPACITY_UNKNOWN",
            GovernorError::UnknownReservation { .. } => "HOPE_INVALID_STATE",
            GovernorError::AlreadyReleased { .. } => "HOPE_INVALID_STATE",
            GovernorError::ReservationsExceedCapacity { .. } => "HOPE_REQUEST_INVALID",
        }
    }
}

impl fmt::Display for GovernorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GovernorError::InvalidDemand(msg) => write!(f, "invalid reservation demand: {msg}"),
            GovernorError::StaleSnapshot { provided, current } => write!(
                f,
                "stale snapshot generation {provided} (current generation is {current}); refresh the snapshot and retry"
            ),
            GovernorError::AlreadyReserved { job_id } => {
                write!(f, "job {job_id} already holds an active reservation")
            }
            GovernorError::CapacityUnknown => {
                write!(f, "memory capacity is unknown; refusing admission")
            }
            GovernorError::CpuCapacityUnknown => {
                write!(f, "CPU capacity is unknown; refusing CPU reservation")
            }
            GovernorError::PressureClosed { state } => write!(
                f,
                "all admission closed: pressure state is {}",
                state.as_str()
            ),
            GovernorError::HeavyAdmissionReduced {
                state,
                active_heavy,
            } => write!(
                f,
                "heavy admission blocked in {} pressure state ({active_heavy} heavy reservation(s) active)",
                state.as_str()
            ),
            GovernorError::BudgetInsufficient {
                requested_memory,
                reserved_memory,
                memory_capacity,
                requested_cpu,
                reserved_cpu,
                cpu_capacity,
            } => write!(
                f,
                "budget insufficient: requested {requested_memory} B / {requested_cpu} CPU with {reserved_memory} B reserved of {:?} B and {reserved_cpu} CPU reserved of {:?} CPU",
                memory_capacity, cpu_capacity
            ),
            GovernorError::DiskUnknown => {
                write!(f, "disk capacity is unknown; refusing disk admission")
            }
            GovernorError::DiskInsufficient { requested, available } => write!(
                f,
                "disk headroom insufficient: requested {requested} B, available {available} B"
            ),
            GovernorError::UnknownReservation { id } => write!(f, "unknown reservation {id}"),
            GovernorError::AlreadyReleased { id } => {
                write!(f, "reservation {id} was already released")
            }
            GovernorError::ReservationsExceedCapacity {
                reserved_memory_bytes,
                memory_capacity,
                reserved_cpu_units,
                cpu_capacity,
            } => write!(
                f,
                "policy update would revoke active reservations: reserved {reserved_memory_bytes} B of {:?} B capacity and {reserved_cpu_units} CPU of {:?} CPU capacity",
                memory_capacity, cpu_capacity
            ),
        }
    }
}

impl std::error::Error for GovernorError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressureSample {
    pub os_level: Option<MemoryPressureLevel>,
    pub available_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
}

impl PressureSample {
    pub fn from_telemetry(snapshot: &TelemetrySnapshot) -> PressureSample {
        PressureSample {
            os_level: snapshot.memory.pressure_level,
            available_bytes: snapshot.memory.available_bytes,
            total_bytes: snapshot.memory.total_bytes,
            swap_used_bytes: snapshot.memory.swap_used_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressureSignals {
    pub os_level: Option<PressureState>,
    pub available_memory: Option<PressureState>,
    pub swap_growth: Option<PressureState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressureUpdate {
    pub state: PressureState,
    pub previous: PressureState,
    pub raw: Option<PressureState>,
    pub changed: bool,
    pub unknown: bool,
    pub signals: PressureSignals,
    pub generation: u64,
}

struct PressureTracker {
    state: PressureState,
    up_count: u32,
    down_count: u32,
    samples_in_state: u64,
    prev_swap_used: Option<u64>,
}

struct ReservationEntry {
    reservation: Reservation,
    active: bool,
}

struct Inner {
    config: GovernorConfig,
    inputs: CapacityInputs,
    generation: u64,
    capacity: Capacity,
    disk_available_bytes: Option<u64>,
    disk_capacity_bytes: Option<u64>,
    reservations: BTreeMap<String, ReservationEntry>,
    active_by_job: HashMap<String, String>,
    next_seq: u64,
    pressure: PressureTracker,
}

pub struct Governor {
    inner: Mutex<Inner>,
}

impl Governor {
    /// Derives capacity from configuration plus detected capability inputs.
    pub fn new(config: GovernorConfig, inputs: CapacityInputs) -> Governor {
        let capacity = Capacity::compute(&config, &inputs);
        let disk_available_bytes = inputs.disk_available_bytes;
        let disk_capacity_bytes = disk_available_bytes
            .map(|a| a.saturating_sub(config.disk_reserve_bytes));
        Governor {
            inner: Mutex::new(Inner {
                config,
                inputs,
                generation: 0,
                capacity,
                disk_available_bytes,
                disk_capacity_bytes,
                reservations: BTreeMap::new(),
                active_by_job: HashMap::new(),
                next_seq: 0,
                pressure: PressureTracker {
                    state: PressureState::Normal,
                    up_count: 0,
                    down_count: 0,
                    samples_in_state: 0,
                    prev_swap_used: None,
                },
            }),
        }
    }

    pub fn config(&self) -> GovernorConfig {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone()
    }

    fn heavy(config: &GovernorConfig, capacity: &Capacity, memory_bytes: u64, cpu_units: u32) -> bool {
        let memory_heavy = match capacity.memory_bytes {
            Some(cap) => {
                let percent = config.heavy_memory_percent.clamp(1, 100) as u128;
                if cap == 0 {
                    memory_bytes > 0
                } else {
                    (memory_bytes as u128) * 100 > (cap as u128) * percent
                }
            }
            None => true,
        };
        let cpu_heavy = match (capacity.cpu_units, cpu_units > 0) {
            (Some(cap), true) => cap > 0 && (cpu_units as u64) * 2 > cap as u64,
            _ => false,
        };
        memory_heavy || cpu_heavy
    }

    fn summary(state: PressureState) -> AdmissionSummary {
        let (light, heavy, maintenance_deferred) = match state {
            PressureState::Normal => ("allowed", "allowed", false),
            PressureState::Elevated => ("allowed", "reduced", false),
            PressureState::High => ("allowed", "closed", true),
            PressureState::Critical => ("closed", "closed", true),
        };
        AdmissionSummary {
            light: light.to_string(),
            heavy: heavy.to_string(),
            maintenance_deferred,
        }
    }

    pub fn snapshot(&self) -> GovernorSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::snapshot_locked(&inner)
    }

    fn snapshot_locked(inner: &Inner) -> GovernorSnapshot {
        let reserved_memory = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.memory_bytes)
            .fold(0u64, u64::saturating_add);
        let reserved_cpu = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.cpu_units)
            .fold(0u32, u32::saturating_add);
        let active_reservations = inner.reservations.values().filter(|e| e.active).count();
        let heavy_reservations = inner
            .reservations
            .values()
            .filter(|e| e.active && e.reservation.heavy)
            .count();
        let available_memory_bytes = inner
            .capacity
            .memory_bytes
            .map(|cap| cap.saturating_sub(reserved_memory));
        let available_cpu_units = inner
            .capacity
            .cpu_units
            .map(|cap| cap.saturating_sub(reserved_cpu));
        GovernorSnapshot {
            generation: inner.generation,
            pressure: inner.pressure.state,
            admission: Self::summary(inner.pressure.state),
            heavy_memory_percent: inner.config.heavy_memory_percent,
            capacity: inner.capacity.clone(),
            reserved_memory_bytes: reserved_memory,
            reserved_cpu_units: reserved_cpu,
            available_memory_bytes,
            available_cpu_units,
            disk_available_bytes: inner.disk_available_bytes,
            disk_capacity_bytes: inner.disk_capacity_bytes,
            active_reservations,
            heavy_reservations,
        }
    }

    /// Atomically reserves resources for `job` against `snapshot_generation`.
    /// Rejects stale generations, duplicate active jobs, pressure gating, and
    /// any demand that would exceed capacity.
    pub fn try_reserve(
        &self,
        job: ReservationRequest,
        snapshot_generation: u64,
    ) -> Result<Reservation, GovernorError> {
        if job.job_id.is_empty() || job.job_id.len() > 128 {
            return Err(GovernorError::InvalidDemand(
                "job_id must be 1..=128 bytes".to_string(),
            ));
        }
        if job.memory_bytes == 0 {
            return Err(GovernorError::InvalidDemand(
                "memory_bytes must be greater than zero".to_string(),
            ));
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if snapshot_generation != inner.generation {
            return Err(GovernorError::StaleSnapshot {
                provided: snapshot_generation,
                current: inner.generation,
            });
        }
        if inner.active_by_job.contains_key(&job.job_id) {
            return Err(GovernorError::AlreadyReserved {
                job_id: job.job_id,
            });
        }
        let state = inner.pressure.state;
        let heavy = Self::heavy(&inner.config, &inner.capacity, job.memory_bytes, job.cpu_units);
        if state == PressureState::Critical {
            return Err(GovernorError::PressureClosed { state });
        }
        if heavy {
            let active_heavy = inner
                .reservations
                .values()
                .filter(|e| e.active && e.reservation.heavy)
                .count();
            match state {
                PressureState::High => {
                    return Err(GovernorError::HeavyAdmissionReduced {
                        state,
                        active_heavy,
                    });
                }
                PressureState::Elevated if active_heavy > 0 => {
                    return Err(GovernorError::HeavyAdmissionReduced {
                        state,
                        active_heavy,
                    });
                }
                _ => {}
            }
        }

        let reserved_memory = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.memory_bytes)
            .fold(0u64, u64::saturating_add);
        let reserved_cpu = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.cpu_units)
            .fold(0u32, u32::saturating_add);
        let memory_capacity = inner.capacity.memory_bytes;
        let cpu_capacity = inner.capacity.cpu_units;
        let Some(cap_memory) = memory_capacity else {
            return Err(GovernorError::CapacityUnknown);
        };
        let available_memory = cap_memory.saturating_sub(reserved_memory);
        if job.memory_bytes > available_memory {
            return Err(GovernorError::BudgetInsufficient {
                requested_memory: job.memory_bytes,
                reserved_memory,
                memory_capacity,
                requested_cpu: job.cpu_units,
                reserved_cpu,
                cpu_capacity,
            });
        }
        if job.cpu_units > 0 {
            let Some(cap_cpu) = cpu_capacity else {
                return Err(GovernorError::CpuCapacityUnknown);
            };
            let available_cpu = cap_cpu.saturating_sub(reserved_cpu);
            if job.cpu_units > available_cpu {
                return Err(GovernorError::BudgetInsufficient {
                    requested_memory: job.memory_bytes,
                    reserved_memory,
                    memory_capacity,
                    requested_cpu: job.cpu_units,
                    reserved_cpu,
                    cpu_capacity,
                });
            }
        }
        if job.disk_bytes > 0 {
            let Some(cap_disk) = inner.disk_capacity_bytes else {
                return Err(GovernorError::DiskUnknown);
            };
            if job.disk_bytes > cap_disk {
                return Err(GovernorError::DiskInsufficient {
                    requested: job.disk_bytes,
                    available: cap_disk,
                });
            }
        }

        inner.next_seq += 1;
        let id = format!("res-{}", inner.next_seq);
        inner.generation += 1;
        let reservation = Reservation {
            id: id.clone(),
            job_id: job.job_id.clone(),
            memory_bytes: job.memory_bytes,
            cpu_units: job.cpu_units,
            disk_bytes: job.disk_bytes,
            heavy,
            generation: inner.generation,
        };
        inner.active_by_job.insert(job.job_id, id.clone());
        inner.reservations.insert(
            id,
            ReservationEntry {
                reservation: reservation.clone(),
                active: true,
            },
        );
        Ok(reservation)
    }

    /// Releases a reservation exactly once. A second release is an error and
    /// changes nothing (invariant: no double release).
    pub fn release(&self, reservation_id: &str) -> Result<Reservation, GovernorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        release_locked(&mut inner, reservation_id)
    }

    /// Releases the active reservation held by `job_id` (if any).
    pub fn release_by_job(&self, job_id: &str) -> Result<Reservation, GovernorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(reservation_id) = inner.active_by_job.get(job_id).cloned() else {
            return Err(GovernorError::UnknownReservation {
                id: format!("job:{job_id}"),
            });
        };
        release_locked(&mut inner, &reservation_id)
    }

    /// Feeds one pressure sample into the hysteresis state machine.
    pub fn observe(&self, sample: PressureSample) -> PressureUpdate {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let policy = inner.config.pressure.clone();

        let os_level = sample.os_level.map(PressureState::from_memory_level);
        let available_memory = match (sample.available_bytes, sample.total_bytes) {
            (Some(avail), Some(total)) if total > 0 => {
                let avail128 = avail as u128 * 100;
                let total128 = total as u128;
                let state = if avail128 < total128 * policy.available_critical_percent as u128 {
                    Some(PressureState::Critical)
                } else if avail128 < total128 * policy.available_high_percent as u128 {
                    Some(PressureState::High)
                } else if avail128 < total128 * policy.available_elevated_percent as u128 {
                    Some(PressureState::Elevated)
                } else {
                    Some(PressureState::Normal)
                };
                state
            }
            _ => None,
        };
        let swap_growth = match (inner.pressure.prev_swap_used, sample.swap_used_bytes) {
            (Some(prev), Some(current)) => {
                let growth = current.saturating_sub(prev);
                let state = if current <= prev {
                    Some(PressureState::Normal)
                } else if growth >= policy.swap_growth_high_bytes {
                    Some(PressureState::High)
                } else if growth >= policy.swap_growth_elevated_bytes {
                    Some(PressureState::Elevated)
                } else {
                    Some(PressureState::Normal)
                };
                state
            }
            _ => None,
        };
        inner.pressure.prev_swap_used = sample.swap_used_bytes;

        let signals = PressureSignals {
            os_level,
            available_memory,
            swap_growth,
        };
        let raw = [os_level, available_memory, swap_growth]
            .into_iter()
            .flatten()
            .max();
        let previous = inner.pressure.state;
        let Some(raw) = raw else {
            return PressureUpdate {
                state: previous,
                previous,
                raw: None,
                changed: false,
                unknown: true,
                signals,
                generation: inner.generation,
            };
        };

        let min_dwell = policy.min_dwell_samples.max(1) as u64;
        let recovery = policy.recovery_stable_samples.max(1);
        inner.pressure.samples_in_state += 1;
        let mut new_state = previous;
        if raw > previous {
            inner.pressure.down_count = 0;
            inner.pressure.up_count += 1;
            if inner.pressure.up_count as u64 >= min_dwell
                && inner.pressure.samples_in_state >= min_dwell
            {
                new_state = raw;
            }
        } else if raw < previous {
            inner.pressure.up_count = 0;
            inner.pressure.down_count += 1;
            if inner.pressure.down_count >= recovery
                && inner.pressure.samples_in_state >= min_dwell
            {
                new_state = previous.step_down();
            }
        } else {
            inner.pressure.up_count = 0;
            inner.pressure.down_count = 0;
        }

        let changed = new_state != previous;
        if changed {
            inner.pressure.state = new_state;
            inner.pressure.up_count = 0;
            inner.pressure.down_count = 0;
            inner.pressure.samples_in_state = 0;
            inner.generation += 1;
        }
        PressureUpdate {
            state: inner.pressure.state,
            previous,
            raw: Some(raw),
            changed,
            unknown: false,
            signals,
            generation: inner.generation,
        }
    }

    /// Updates disk headroom from telemetry. Disk headroom is re-validated at
    /// reservation time and does not bump the snapshot generation (avoiding
    /// churn from normal disk free-space noise).
    pub fn update_disk_available(&self, available_bytes: Option<u64>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.disk_available_bytes = available_bytes;
        inner.disk_capacity_bytes =
            available_bytes.map(|a| a.saturating_sub(inner.config.disk_reserve_bytes));
    }

    pub fn pressure_state(&self) -> PressureState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pressure
            .state
    }

    /// Applies an explicit runtime policy update (`governor.set`). Active
    /// reservations are preserved; a change that would lower capacity below
    /// reserved memory/CPU is rejected without mutating state or generation.
    /// Resets runtime policy overrides to `GovernorConfig::default()` while
    /// preserving active reservations (rejects if defaults cannot hold them).
    pub fn reset_policy(&self) -> Result<PolicyUpdateOutcome, GovernorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_config = GovernorConfig::default();
        if next_config == inner.config {
            return Ok(PolicyUpdateOutcome {
                snapshot: Self::snapshot_locked(&inner),
                changed: false,
            });
        }
        let next_capacity = Capacity::compute(&next_config, &inner.inputs);
        let reserved_memory = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.memory_bytes)
            .fold(0u64, u64::saturating_add);
        let reserved_cpu = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.cpu_units)
            .fold(0u32, u32::saturating_add);
        let memory_capacity = next_capacity.memory_bytes;
        let cpu_capacity = next_capacity.cpu_units;
        let memory_exceeded = match memory_capacity {
            Some(cap) => reserved_memory > cap,
            None => reserved_memory > 0,
        };
        let cpu_exceeded = match cpu_capacity {
            Some(cap) => reserved_cpu > cap,
            None => reserved_cpu > 0,
        };
        if memory_exceeded || cpu_exceeded {
            return Err(GovernorError::ReservationsExceedCapacity {
                reserved_memory_bytes: reserved_memory,
                memory_capacity,
                reserved_cpu_units: reserved_cpu,
                cpu_capacity,
            });
        }
        inner.config = next_config;
        inner.capacity = next_capacity;
        inner.disk_capacity_bytes = inner
            .disk_available_bytes
            .map(|available| available.saturating_sub(inner.config.disk_reserve_bytes));
        inner.generation += 1;
        Ok(PolicyUpdateOutcome {
            snapshot: Self::snapshot_locked(&inner),
            changed: true,
        })
    }

    pub fn apply_policy_update(
        &self,
        update: &GovernorPolicyUpdate,
    ) -> Result<PolicyUpdateOutcome, GovernorError> {
        update.validate()?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut next_config = inner.config.clone();
        if let Some(cap) = update.memory_cap_bytes {
            next_config.memory_cap_bytes = Some(cap);
        }
        if let Some(cpu) = update.cpu_cap_units {
            next_config.cpu_cap_units = Some(cpu);
        }
        if let Some(reserve) = update.safety_reserve_bytes {
            next_config.safety_reserve_bytes = reserve;
        }
        if let Some(reserve) = update.disk_reserve_bytes {
            next_config.disk_reserve_bytes = reserve;
        }
        if next_config == inner.config {
            return Ok(PolicyUpdateOutcome {
                snapshot: Self::snapshot_locked(&inner),
                changed: false,
            });
        }
        let next_capacity = Capacity::compute(&next_config, &inner.inputs);
        let reserved_memory = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.memory_bytes)
            .fold(0u64, u64::saturating_add);
        let reserved_cpu = inner
            .reservations
            .values()
            .filter(|e| e.active)
            .map(|e| e.reservation.cpu_units)
            .fold(0u32, u32::saturating_add);
        let memory_capacity = next_capacity.memory_bytes;
        let cpu_capacity = next_capacity.cpu_units;
        let memory_exceeded = match memory_capacity {
            Some(cap) => reserved_memory > cap,
            None => reserved_memory > 0,
        };
        let cpu_exceeded = match cpu_capacity {
            Some(cap) => reserved_cpu > cap,
            None => reserved_cpu > 0,
        };
        if memory_exceeded || cpu_exceeded {
            return Err(GovernorError::ReservationsExceedCapacity {
                reserved_memory_bytes: reserved_memory,
                memory_capacity,
                reserved_cpu_units: reserved_cpu,
                cpu_capacity,
            });
        }
        inner.config = next_config;
        inner.capacity = next_capacity;
        inner.disk_capacity_bytes = inner
            .disk_available_bytes
            .map(|available| available.saturating_sub(inner.config.disk_reserve_bytes));
        inner.generation += 1;
        Ok(PolicyUpdateOutcome {
            snapshot: Self::snapshot_locked(&inner),
            changed: true,
        })
    }
}

fn release_locked(inner: &mut Inner, reservation_id: &str) -> Result<Reservation, GovernorError> {
    let Some(entry) = inner.reservations.get(reservation_id) else {
        return Err(GovernorError::UnknownReservation {
            id: reservation_id.to_string(),
        });
    };
    if !entry.active {
        return Err(GovernorError::AlreadyReleased {
            id: reservation_id.to_string(),
        });
    }
    let job_id = entry.reservation.job_id.clone();
    let reservation = entry.reservation.clone();
    if let Some(entry) = inner.reservations.get_mut(reservation_id) {
        entry.active = false;
    }
    inner.active_by_job.remove(&job_id);
    inner.generation += 1;
    Ok(reservation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    fn governed(memory: Option<u64>, reserve: u64, cpu: Option<u32>) -> Governor {
        let config = GovernorConfig {
            memory_cap_bytes: memory,
            safety_reserve_bytes: reserve,
            cpu_cap_units: None,
            disk_reserve_bytes: 100,
            heavy_memory_percent: 25,
            pressure: PressurePolicy::default(),
        };
        let inputs = CapacityInputs {
            physical_memory_bytes: None,
            non_build_demand_bytes: 0,
            cpu_units: cpu,
            disk_available_bytes: None,
        };
        Governor::new(config, inputs)
    }

    fn normal_sample() -> PressureSample {
        PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: Some(80),
            total_bytes: Some(100),
            swap_used_bytes: Some(0),
        }
    }

    #[test]
    fn capacity_is_cap_minus_reserve_and_physical_minus_nonbuild() {
        let config = GovernorConfig {
            memory_cap_bytes: Some(1000),
            safety_reserve_bytes: 100,
            cpu_cap_units: Some(4),
            disk_reserve_bytes: 100,
            ..GovernorConfig::default()
        };
        // No physical info: capacity = configured cap - reserve.
        let g = Governor::new(
            config.clone(),
            CapacityInputs {
                physical_memory_bytes: None,
                non_build_demand_bytes: 0,
                cpu_units: Some(8),
                disk_available_bytes: None,
            },
        );
        let snap = g.snapshot();
        assert_eq!(snap.capacity.memory_bytes, Some(900));
        assert_eq!(snap.capacity.cpu_units, Some(4), "cap is min(config cap, detected)");

        // Physical memory with non-build demand: min(cap, physical - nonbuild) - reserve.
        let wide_cap = GovernorConfig {
            memory_cap_bytes: Some(10_000),
            ..config.clone()
        };
        let g = Governor::new(
            wide_cap,
            CapacityInputs {
                physical_memory_bytes: Some(8000),
                non_build_demand_bytes: 2000,
                cpu_units: Some(8),
                disk_available_bytes: Some(5000),
            },
        );
        let snap = g.snapshot();
        assert_eq!(snap.capacity.memory_bytes, Some(5900));
        assert_eq!(snap.disk_capacity_bytes, Some(4900));
        // Cap binds when physical headroom is larger.
        let g = Governor::new(
            config,
            CapacityInputs {
                physical_memory_bytes: Some(80_000),
                non_build_demand_bytes: 2000,
                cpu_units: Some(8),
                disk_available_bytes: None,
            },
        );
        assert_eq!(g.snapshot().capacity.memory_bytes, Some(900));
    }

    #[test]
    fn unknown_capacity_is_none_and_fails_closed() {
        let g = governed(None, 100, None);
        let snap = g.snapshot();
        assert_eq!(snap.capacity.memory_bytes, None);
        assert_eq!(snap.available_memory_bytes, None);
        assert_eq!(snap.capacity.cpu_units, None);
        let err = g
            .try_reserve(ReservationRequest::new("j1", 10, 0), snap.generation)
            .unwrap_err();
        assert_eq!(err, GovernorError::CapacityUnknown);
        assert_eq!(err.code(), "HOPE_CAPACITY_UNKNOWN");
        assert_eq!(g.snapshot().reserved_memory_bytes, 0);
    }

    #[test]
    fn reservations_respect_capacity_and_release_is_single_use() {
        let g = governed(Some(1000), 100, Some(4)); // capacity 900 B, 4 CPU
        let snap = g.snapshot();
        assert_eq!(snap.capacity.memory_bytes, Some(900));
        assert_eq!(snap.generation, 0);

        let r1 = g
            .try_reserve(ReservationRequest::new("j1", 400, 1), snap.generation)
            .unwrap();
        assert_eq!(r1.id, "res-1");
        assert_eq!(r1.generation, 1);
        let snap = g.snapshot();
        assert_eq!(snap.reserved_memory_bytes, 400);
        assert_eq!(snap.available_memory_bytes, Some(500));
        assert_eq!(snap.generation, 1);

        let r2 = g
            .try_reserve(ReservationRequest::new("j2", 400, 1), snap.generation)
            .unwrap();
        assert_eq!(r2.id, "res-2");
        let snap = g.snapshot();
        // remaining 100: a 100-byte reservation fits exactly
        let r3 = g
            .try_reserve(ReservationRequest::new("j3", 100, 0), snap.generation)
            .unwrap();
        assert_eq!(r3.id, "res-3");
        let snap = g.snapshot();
        assert_eq!(snap.reserved_memory_bytes, 900);
        assert_eq!(snap.available_memory_bytes, Some(0));

        // Saturation: one more byte fails without changing state.
        let err = g
            .try_reserve(ReservationRequest::new("j4", 1, 0), snap.generation)
            .unwrap_err();
        assert!(matches!(err, GovernorError::BudgetInsufficient { .. }));
        assert_eq!(err.code(), "HOPE_BUDGET_INSUFFICIENT");
        let after = g.snapshot();
        assert_eq!(after.generation, snap.generation, "failed admission must not bump generation");
        assert_eq!(after.reserved_memory_bytes, 900);
        assert_eq!(after.active_reservations, 3);

        // Release twice: second release is rejected and counters stay correct.
        g.release(&r1.id).unwrap();
        let err = g.release(&r1.id).unwrap_err();
        assert_eq!(err, GovernorError::AlreadyReleased { id: "res-1".into() });
        let snap = g.snapshot();
        assert_eq!(snap.reserved_memory_bytes, 500);
        assert_eq!(snap.available_memory_bytes, Some(400));
        assert_eq!(snap.active_reservations, 2);
        assert!(matches!(
            g.release("no-such").unwrap_err(),
            GovernorError::UnknownReservation { .. }
        ));

        // The job id can be reserved again after release; 400 fits again.
        let r1b = g
            .try_reserve(ReservationRequest::new("j1", 400, 1), snap.generation)
            .unwrap();
        assert_eq!(r1b.id, "res-4");
        // Duplicate active job id is rejected.
        let snap = g.snapshot();
        let err = g
            .try_reserve(ReservationRequest::new("j1", 1, 0), snap.generation)
            .unwrap_err();
        assert_eq!(err, GovernorError::AlreadyReserved { job_id: "j1".into() });
    }

    #[test]
    fn cpu_and_disk_limits_are_capability_aware() {
        let g = governed(Some(10_000), 0, Some(4));
        let snap = g.snapshot();
        g.try_reserve(ReservationRequest::new("j1", 100, 2), snap.generation)
            .unwrap();
        let snap = g.snapshot();
        // 2 CPU left: 3 fails, 2 fits.
        let err = g
            .try_reserve(ReservationRequest::new("j2", 100, 3), snap.generation)
            .unwrap_err();
        assert!(matches!(err, GovernorError::BudgetInsufficient { .. }));
        g.try_reserve(ReservationRequest::new("j2", 100, 2), snap.generation)
            .unwrap();

        // Unknown CPU capacity: demand 0 is fine, demand > 0 fails closed.
        let g = governed(Some(10_000), 0, None);
        let snap = g.snapshot();
        let err = g
            .try_reserve(ReservationRequest::new("j1", 100, 1), snap.generation)
            .unwrap_err();
        assert_eq!(err, GovernorError::CpuCapacityUnknown);
        let snap = g.snapshot();
        g.try_reserve(ReservationRequest::new("j2", 100, 0), snap.generation)
            .unwrap();

        // Disk: unknown fails closed for disk demand, zero disk demand is fine.
        let g = governed(Some(10_000), 0, Some(4));
        let snap = g.snapshot();
        let err = g
            .try_reserve(ReservationRequest::new("j1", 100, 1).with_disk(10), snap.generation)
            .unwrap_err();
        assert_eq!(err, GovernorError::DiskUnknown);
        g.update_disk_available(Some(1000)); // capacity = 1000 - 100 reserve = 900
        let snap = g.snapshot();
        assert_eq!(snap.disk_capacity_bytes, Some(900));
        let err = g
            .try_reserve(ReservationRequest::new("j1", 100, 1).with_disk(901), snap.generation)
            .unwrap_err();
        assert_eq!(
            err,
            GovernorError::DiskInsufficient {
                requested: 901,
                available: 900
            }
        );
        let snap = g.snapshot();
        g.try_reserve(
            ReservationRequest::new("j1", 100, 1).with_disk(900),
            snap.generation,
        )
        .unwrap();
    }

    #[test]
    fn stale_snapshot_is_rejected_after_reservation_and_after_pressure_change() {
        let g = governed(Some(1000), 100, Some(4));
        let snap0 = g.snapshot();
        g.try_reserve(ReservationRequest::new("j1", 300, 1), snap0.generation)
            .unwrap();
        let err = g
            .try_reserve(ReservationRequest::new("j2", 300, 1), snap0.generation)
            .unwrap_err();
        assert_eq!(
            err,
            GovernorError::StaleSnapshot {
                provided: 0,
                current: 1
            }
        );
        assert_eq!(err.code(), "HOPE_STALE_SNAPSHOT");
        let snap1 = g.snapshot();
        g.try_reserve(ReservationRequest::new("j2", 300, 1), snap1.generation)
            .unwrap();

        // A pressure transition bumps the generation: an old proposal goes stale.
        let before = g.snapshot().generation;
        let mut sample = normal_sample();
        sample.os_level = Some(MemoryPressureLevel::Critical);
        g.observe(sample.clone());
        g.observe(sample);
        let after = g.snapshot();
        assert_eq!(after.pressure, PressureState::Critical);
        assert!(after.generation > before);
        let err = g
            .try_reserve(ReservationRequest::new("j3", 10, 0), before)
            .unwrap_err();
        assert!(matches!(err, GovernorError::StaleSnapshot { .. }));
    }

    #[test]
    fn pressure_hysteresis_min_dwell_and_ten_sample_recovery() {
        let g = governed(Some(1000), 0, Some(4));
        let critical = PressureSample {
            os_level: Some(MemoryPressureLevel::Critical),
            ..normal_sample()
        };
        let normal = normal_sample();

        // One critical sample is below min_dwell (2): no change.
        let u1 = g.observe(critical.clone());
        assert!(!u1.changed);
        assert_eq!(u1.state, PressureState::Normal);
        // Second consecutive sample escalates straight to Critical.
        let u2 = g.observe(critical.clone());
        assert!(u2.changed);
        assert_eq!(u2.previous, PressureState::Normal);
        assert_eq!(u2.state, PressureState::Critical);
        let gen_at_critical = u2.generation;
        assert_eq!(g.snapshot().pressure, PressureState::Critical);

        // 9 stable normal samples: still Critical.
        for i in 0..9 {
            let u = g.observe(normal.clone());
            assert_eq!(u.state, PressureState::Critical, "sample {i}");
            assert_eq!(u.generation, gen_at_critical, "no generation bump while unchanged");
        }
        // 10th stable sample steps down one level to High.
        let u = g.observe(normal.clone());
        assert!(u.changed);
        assert_eq!(u.state, PressureState::High);

        // Steady High samples reset counters and hold state.
        let u = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Warning),
            ..normal_sample()
        });
        assert!(!u.changed);
        assert_eq!(u.state, PressureState::High);

        // 10 stable samples below High -> Elevated, another 10 -> Normal.
        for _ in 0..10 {
            g.observe(normal.clone());
        }
        assert_eq!(g.pressure_state(), PressureState::Elevated);
        for _ in 0..10 {
            g.observe(normal.clone());
        }
        assert_eq!(g.pressure_state(), PressureState::Normal);
    }

    #[test]
    fn single_sample_spikes_do_not_flap_state() {
        let g = governed(Some(1000), 0, Some(4));
        let high = PressureSample {
            os_level: Some(MemoryPressureLevel::Warning),
            ..normal_sample()
        };
        let normal = normal_sample();
        // Alternating samples never accumulate 2 consecutive High readings.
        for _ in 0..20 {
            let u = g.observe(high.clone());
            assert_eq!(u.state, PressureState::Normal);
            let u = g.observe(normal.clone());
            assert_eq!(u.state, PressureState::Normal);
        }
        assert_eq!(g.pressure_state(), PressureState::Normal);
    }

    #[test]
    fn raw_level_derivation_from_available_memory_and_swap_growth() {
        let g = governed(Some(1000), 0, Some(4));
        // available 19% -> Elevated signal
        let u = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: Some(190),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::Elevated));
        assert_eq!(u.raw, Some(PressureState::Elevated));
        // available 20% exactly is not below the Elevated threshold -> Normal
        let u = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: Some(200),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::Normal));
        // available 19.9% -> Elevated
        let u = g.observe(PressureSample {
            os_level: None,
            available_bytes: Some(199),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::Elevated));
        // available 12% exactly is not below High -> Elevated
        let u = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: Some(120),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::Elevated));
        // available 11.9% -> High
        let u = g.observe(PressureSample {
            os_level: None,
            available_bytes: Some(119),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::High));
        // available 6% exactly is not below Critical -> High
        let u = g.observe(PressureSample {
            os_level: None,
            available_bytes: Some(60),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::High));
        // available 5.9% -> Critical
        let u = g.observe(PressureSample {
            os_level: None,
            available_bytes: Some(59),
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        });
        assert_eq!(u.signals.available_memory, Some(PressureState::Critical));

        // Swap growth on a fresh governor: the first sample establishes a
        // baseline (growth unknown), 32 MiB growth -> Elevated, 128 MiB -> High.
        let g = governed(Some(1000), 0, Some(4));
        let u0 = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: None,
            total_bytes: None,
            swap_used_bytes: Some(1000),
        });
        assert_eq!(u0.signals.swap_growth, None);
        let u1 = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: None,
            total_bytes: None,
            swap_used_bytes: Some(1000 + 32 * 1024 * 1024),
        });
        assert_eq!(u1.signals.swap_growth, Some(PressureState::Elevated));
        let u2 = g.observe(PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: None,
            total_bytes: None,
            swap_used_bytes: Some(1000 + 32 * 1024 * 1024 + 128 * 1024 * 1024),
        });
        assert_eq!(u2.signals.swap_growth, Some(PressureState::High));
    }

    #[test]
    fn unknown_sensors_leave_state_unchanged_and_report_unknown() {
        let g = governed(Some(1000), 0, Some(4));
        let gen = g.snapshot().generation;
        let unknown = PressureSample {
            os_level: None,
            available_bytes: None,
            total_bytes: None,
            swap_used_bytes: None,
        };
        for _ in 0..5 {
            let u = g.observe(unknown.clone());
            assert!(u.unknown);
            assert_eq!(u.raw, None);
            assert!(!u.changed);
            assert_eq!(u.state, PressureState::Normal);
            assert_eq!(u.generation, gen);
        }
        // available without total is also unknown.
        let u = g.observe(PressureSample {
            os_level: None,
            available_bytes: Some(10),
            total_bytes: None,
            swap_used_bytes: None,
        });
        assert!(u.unknown);
        assert_eq!(u.signals.available_memory, None);
    }

    #[test]
    fn pressure_gates_admission_by_class() {
        // capacity 1000 B; heavy threshold 25% => demand > 250 is heavy.
        let g = governed(Some(1000), 0, Some(4));
        let heavy = |job: &str| ReservationRequest::new(job, 300, 0);
        let light = |job: &str| ReservationRequest::new(job, 100, 0);

        let warn = PressureSample {
            os_level: Some(MemoryPressureLevel::Warning),
            ..normal_sample()
        };
        // Elevated after 2 consecutive warning samples.
        g.observe(warn.clone());
        g.observe(warn.clone());
        assert_eq!(g.pressure_state(), PressureState::Elevated);
        let snap = g.snapshot();
        assert_eq!(snap.admission.light, "allowed");
        assert_eq!(snap.admission.heavy, "reduced");
        assert!(!snap.admission.maintenance_deferred);

        // Elevated: first heavy may be admitted, a second heavy is blocked.
        let r1 = g.try_reserve(heavy("h1"), snap.generation).unwrap();
        assert!(r1.heavy);
        let snap = g.snapshot();
        let err = g.try_reserve(heavy("h2"), snap.generation).unwrap_err();
        assert!(matches!(
            err,
            GovernorError::HeavyAdmissionReduced {
                state: PressureState::Elevated,
                active_heavy: 1
            }
        ));
        assert_eq!(err.code(), "HOPE_PRESSURE_WAIT");
        // Light work is still admitted while a heavy job is active.
        let snap = g.snapshot();
        g.try_reserve(light("l1"), snap.generation).unwrap();
        g.release(&r1.id).unwrap();

        // High: heavy admissions closed; light still allowed.
        let high = PressureSample {
            os_level: Some(MemoryPressureLevel::Critical),
            ..normal_sample()
        };
        // drive to Critical then recover one step? Instead use available ratio for High:
        let high_ratio = PressureSample {
            os_level: Some(MemoryPressureLevel::Normal),
            available_bytes: Some(100), // 10% < 12% => High
            total_bytes: Some(1000),
            swap_used_bytes: Some(0),
        };
        let _ = high;
        for _ in 0..12 {
            g.observe(high_ratio.clone());
        }
        // We may be in High or Critical; step until High is observed directly.
        let mut state = g.pressure_state();
        while state != PressureState::High {
            // feed normal until we step down to High
            let u = g.observe(normal_sample());
            state = u.state;
            assert_ne!(state, PressureState::Normal, "should stop at High");
        }
        let snap = g.snapshot();
        assert_eq!(snap.pressure, PressureState::High);
        assert_eq!(snap.admission.heavy, "closed");
        assert_eq!(snap.admission.light, "allowed");
        assert!(snap.admission.maintenance_deferred);
        let err = g
            .try_reserve(heavy("h3"), snap.generation)
            .unwrap_err();
        assert!(matches!(
            err,
            GovernorError::HeavyAdmissionReduced {
                state: PressureState::High,
                ..
            }
        ));
        let snap = g.snapshot();
        g.try_reserve(light("l2"), snap.generation).unwrap();

        // Critical: all admission closed, including light.
        let critical = PressureSample {
            os_level: Some(MemoryPressureLevel::Critical),
            ..normal_sample()
        };
        g.observe(critical.clone());
        g.observe(critical);
        let snap = g.snapshot();
        assert_eq!(snap.pressure, PressureState::Critical);
        assert_eq!(snap.admission.light, "closed");
        assert_eq!(snap.admission.heavy, "closed");
        assert!(snap.admission.maintenance_deferred);
        let err = g.try_reserve(light("l3"), snap.generation).unwrap_err();
        assert_eq!(err, GovernorError::PressureClosed { state: PressureState::Critical });
        // Existing reservations (l1, l2) are retained (non-preemptible).
        assert_eq!(g.snapshot().active_reservations, 2);
    }

    #[test]
    fn concurrent_same_generation_reservations_admit_exactly_one() {
        let g = Arc::new(governed(Some(10_000), 0, Some(64)));
        let snap = g.snapshot();
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for i in 0..threads {
            let g = Arc::clone(&g);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                g.try_reserve(ReservationRequest::new(format!("job-{i}"), 100, 1), snap.generation)
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let successes = results.iter().filter(|r| r.is_ok()).count();
        let stale = results
            .iter()
            .filter(|r| matches!(r, Err(GovernorError::StaleSnapshot { .. })))
            .count();
        assert_eq!(successes, 1, "only one reservation may use a generation");
        assert_eq!(stale, threads - 1);
        let snap = g.snapshot();
        assert_eq!(snap.reserved_memory_bytes, 100);
        assert_eq!(snap.active_reservations, 1);
    }

    #[test]
    fn saturation_race_never_over_reserves_or_double_releases() {
        // capacity = 1000 - 100 reserve = 900; each demand 100 => max 9 active.
        let g = Arc::new(governed(Some(1000), 100, Some(16)));
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let max_observed = Arc::new(AtomicUsize::new(0));
        let total_granted = Arc::new(AtomicUsize::new(0));
        let active_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for t in 0..threads {
            let g = Arc::clone(&g);
            let barrier = Arc::clone(&barrier);
            let max_observed = Arc::clone(&max_observed);
            let total_granted = Arc::clone(&total_granted);
            let active_ids = Arc::clone(&active_ids);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for i in 0..60 {
                    let snap = g.snapshot();
                    // Invariant at every observation: reserved <= capacity.
                    let cap = snap.capacity.memory_bytes.unwrap();
                    assert!(snap.reserved_memory_bytes <= cap);
                    let observed = snap.reserved_memory_bytes / 100;
                    max_observed.fetch_max(observed as usize, Ordering::SeqCst);
                    let job = format!("t{t}-i{i}");
                    match g.try_reserve(ReservationRequest::new(job, 100, 1), snap.generation) {
                        Ok(r) => {
                            total_granted.fetch_add(1, Ordering::SeqCst);
                            {
                                let mut ids = active_ids.lock().unwrap();
                                ids.push(r.id.clone());
                            }
                            // Release a previously held reservation to make room.
                            let to_release = {
                                let mut ids = active_ids.lock().unwrap();
                                if ids.len() > 4 {
                                    Some(ids.remove(0))
                                } else {
                                    None
                                }
                            };
                            if let Some(id) = to_release {
                                let _ = g.release(&id);
                            }
                            // Sometimes hold; sometimes release immediately.
                            if i % 3 == 0 {
                                let _ = g.release(&r.id);
                                let mut ids = active_ids.lock().unwrap();
                                ids.retain(|x| x != &r.id);
                            }
                        }
                        Err(GovernorError::StaleSnapshot { .. })
                        | Err(GovernorError::BudgetInsufficient { .. }) => {}
                        Err(other) => panic!("unexpected governor error: {other:?}"),
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            total_granted.load(Ordering::SeqCst) > 0,
            "at least some reservations should succeed"
        );
        let snap = g.snapshot();
        let cap = snap.capacity.memory_bytes.unwrap();
        assert!(snap.reserved_memory_bytes <= cap);
        assert!(snap.reserved_memory_bytes % 100 == 0);
        assert_eq!(snap.active_reservations, snap.reserved_memory_bytes as usize / 100);
        assert!(max_observed.load(Ordering::SeqCst) <= 9);
        // No more than 9 active at the end; remaining capacity is consistent.
        assert_eq!(
            snap.available_memory_bytes,
            Some(cap - snap.reserved_memory_bytes)
        );

        // Release everything and verify the ledger returns to zero.
        let ids: Vec<String> = {
            let ids = active_ids.lock().unwrap();
            ids.clone()
        };
        // Some ids may already have been released; a second release must fail.
        let mut released = 0;
        let mut already = 0;
        for id in ids {
            match g.release(&id) {
                Ok(_) => released += 1,
                Err(GovernorError::AlreadyReleased { .. }) => already += 1,
                Err(GovernorError::UnknownReservation { .. }) => already += 1,
                Err(e) => panic!("unexpected release error: {e:?}"),
            }
        }
        let snap = g.snapshot();
        assert_eq!(snap.reserved_memory_bytes, 0);
        assert_eq!(snap.reserved_cpu_units, 0);
        assert_eq!(snap.active_reservations, 0);
        assert_eq!(snap.available_memory_bytes, Some(cap));
        let _ = (released, already);
    }

    #[test]
    fn release_by_job_releases_once_and_frees_the_job() {
        let g = governed(Some(1000), 0, Some(4));
        let snap = g.snapshot();
        let r = g
            .try_reserve(ReservationRequest::new("job-a", 100, 1), snap.generation)
            .unwrap();
        assert_eq!(g.release_by_job("job-a").unwrap().id, r.id);
        assert!(matches!(
            g.release_by_job("job-a").unwrap_err(),
            GovernorError::UnknownReservation { .. }
        ));
        assert!(matches!(
            g.release(&r.id).unwrap_err(),
            GovernorError::AlreadyReleased { .. }
        ));
        let snap = g.snapshot();
        assert_eq!(snap.reserved_memory_bytes, 0);
        // The job id is free again.
        g.try_reserve(ReservationRequest::new("job-a", 100, 1), snap.generation)
            .unwrap();
    }

    #[test]
    fn release_race_grants_exactly_one_release() {
        let g = Arc::new(governed(Some(1000), 0, Some(4)));
        let snap = g.snapshot();
        let r = g
            .try_reserve(ReservationRequest::new("job", 100, 1), snap.generation)
            .unwrap();
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for _ in 0..threads {
            let g = Arc::clone(&g);
            let barrier = Arc::clone(&barrier);
            let id = r.id.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                g.release(&id)
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(GovernorError::AlreadyReleased { .. })))
                .count(),
            threads - 1
        );
        assert_eq!(g.snapshot().reserved_memory_bytes, 0);
    }
    #[test]
    fn policy_update_reconfigures_capacity_and_keeps_active_reservations() {
        let config = GovernorConfig {
            memory_cap_bytes: Some(1000),
            safety_reserve_bytes: 100,
            cpu_cap_units: None,
            disk_reserve_bytes: 100,
            heavy_memory_percent: 25,
            pressure: PressurePolicy::default(),
        };
        let inputs = CapacityInputs {
            physical_memory_bytes: None,
            non_build_demand_bytes: 0,
            cpu_units: Some(8),
            disk_available_bytes: Some(5000),
        };
        let g = Governor::new(config, inputs);
        let snap0 = g.snapshot();
        assert_eq!(snap0.capacity.memory_bytes, Some(900));
        assert_eq!(snap0.capacity.cpu_units, Some(8));
        assert_eq!(snap0.disk_capacity_bytes, Some(4900));
        let reservation = g
            .try_reserve(ReservationRequest::new("job", 500, 1), snap0.generation)
            .unwrap();
        assert_eq!(reservation.generation, 1);

        let out = g
            .apply_policy_update(&GovernorPolicyUpdate {
                memory_cap_bytes: Some(800),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap();
        assert!(out.changed);
        assert_eq!(out.snapshot.generation, 2);
        assert_eq!(out.snapshot.capacity.memory_bytes, Some(700));
        assert_eq!(out.snapshot.reserved_memory_bytes, 500);
        assert_eq!(out.snapshot.available_memory_bytes, Some(200));
        assert_eq!(g.config().memory_cap_bytes, Some(800));
        let stale = g
            .try_reserve(ReservationRequest::new("job2", 10, 1), snap0.generation)
            .unwrap_err();
        assert!(matches!(
            stale,
            GovernorError::StaleSnapshot {
                provided: 0,
                current: 2
            }
        ));

        let out2 = g
            .apply_policy_update(&GovernorPolicyUpdate {
                cpu_cap_units: Some(2),
                disk_reserve_bytes: Some(1000),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap();
        assert!(out2.changed);
        assert_eq!(out2.snapshot.generation, 3);
        assert_eq!(out2.snapshot.capacity.cpu_units, Some(2));
        assert_eq!(out2.snapshot.available_cpu_units, Some(1));
        assert_eq!(out2.snapshot.disk_capacity_bytes, Some(4000));

        let noop = g
            .apply_policy_update(&GovernorPolicyUpdate {
                memory_cap_bytes: Some(800),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap();
        assert!(!noop.changed);
        assert_eq!(noop.snapshot.generation, 3);
        assert_eq!(noop.snapshot.reserved_memory_bytes, 500);
    }

    #[test]
    fn policy_update_rejects_update_that_would_revoke_reservations() {
        let g = governed(Some(1000), 100, Some(4));
        let snap = g.snapshot();
        g.try_reserve(ReservationRequest::new("job", 600, 2), snap.generation)
            .unwrap();
        let gen_before = g.snapshot().generation;

        let err = g
            .apply_policy_update(&GovernorPolicyUpdate {
                memory_cap_bytes: Some(600),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap_err();
        assert!(matches!(
            err,
            GovernorError::ReservationsExceedCapacity {
                reserved_memory_bytes: 600,
                memory_capacity: Some(500),
                reserved_cpu_units: 2,
                cpu_capacity: Some(4)
            }
        ));
        assert_eq!(err.code(), "HOPE_REQUEST_INVALID");
        assert_eq!(g.snapshot().generation, gen_before);
        assert_eq!(g.snapshot().capacity.memory_bytes, Some(900));
        assert_eq!(g.snapshot().reserved_memory_bytes, 600);

        let err = g
            .apply_policy_update(&GovernorPolicyUpdate {
                safety_reserve_bytes: Some(500),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap_err();
        assert!(matches!(err, GovernorError::ReservationsExceedCapacity { .. }));

        let err = g
            .apply_policy_update(&GovernorPolicyUpdate {
                cpu_cap_units: Some(1),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap_err();
        assert!(matches!(
            err,
            GovernorError::ReservationsExceedCapacity {
                reserved_cpu_units: 2,
                cpu_capacity: Some(1),
                ..
            }
        ));

        assert!(matches!(
            g.apply_policy_update(&GovernorPolicyUpdate::default()).unwrap_err(),
            GovernorError::InvalidDemand(_)
        ));
        assert!(matches!(
            g.apply_policy_update(&GovernorPolicyUpdate {
                memory_cap_bytes: Some(0),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap_err(),
            GovernorError::InvalidDemand(_)
        ));
        assert!(matches!(
            g.apply_policy_update(&GovernorPolicyUpdate {
                cpu_cap_units: Some(0),
                ..GovernorPolicyUpdate::default()
            })
            .unwrap_err(),
            GovernorError::InvalidDemand(_)
        ));
        assert_eq!(g.snapshot().reserved_memory_bytes, 600);
        assert_eq!(g.snapshot().reserved_cpu_units, 2);
        assert_eq!(g.snapshot().generation, gen_before);
    }

}
