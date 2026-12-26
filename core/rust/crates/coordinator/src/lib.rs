//! Hope coordinator library: per-user singleton daemon, protocol handler,
//! governor admission boundary, event publish/subscribe and state recovery.
//!
//! See `core/rust/README.md` for architecture, invariants and known limits.

pub mod config;
pub mod core;
pub mod doctor;
pub mod engine;
pub mod ids;
pub mod logs;
pub mod policy;
pub mod policy_worker;
pub mod redact;
pub mod signals;
pub mod singleton;

pub use config::{
    capacity_inputs_from_telemetry, governor_config_from, parse_args, CliAction, CliConfig,
    ResolvedConfig, USAGE,
};
pub use core::{CancelCleanup, CancelSettings, Core, CoreOptions, SessionView};
pub use engine::{BuildHandle, Engine, EngineOptions};
pub use policy::{
    PolicyCandidate, PolicyEngine, PolicyError, PolicyProposal, ProposalRejection,
    RustFallbackPolicy,
};
pub use policy_worker::PolicyWorkerClient;
pub use singleton::{LockError, SingletonLock};
