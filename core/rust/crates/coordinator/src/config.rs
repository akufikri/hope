//! CLI options, resolved paths and defaults for `hope-coordinator`.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hope_adapters::{GradleTuning, ToolchainOverrides};
use hope_governor::{CapacityInputs, GovernorConfig, PressurePolicy};
use hope_state::fsutil::ensure_private_dir;
use hope_telemetry::TelemetrySnapshot;

pub const DEFAULT_IDLE_GRACE_MS: u64 = 60_000;
pub const DEFAULT_CANCEL_GRACE_MS: u64 = 2_000;
pub const DEFAULT_CANCEL_KILL_WAIT_MS: u64 = 2_000;
pub const DEFAULT_TELEMETRY_INTERVAL_MS: u64 = 1_000;
pub const DEFAULT_SAFETY_RESERVE_MB: u64 = 1024;
pub const DEFAULT_DISK_RESERVE_MB: u64 = 512;
pub const DEFAULT_PARTIAL_FRAME_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_WRITE_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 64;
pub const DEFAULT_POLICY_TIMEOUT_MS: u64 = 2_000;
pub const DEFAULT_POLICY_MAX_RETRIES: u32 = 3;
pub const DEFAULT_VERIFICATION_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_LOG_MAX_LINES: u64 = 400;
pub const DEFAULT_LOG_MAX_BYTES: u64 = 64 * 1024;
pub const DEFAULT_CACHE_MAX_MB: u64 = 0;
pub const DEFAULT_CRITICAL_AUTOCANCEL_GRACE_MS: u64 = 0;
pub const DEFAULT_GRADLE_TUNING: bool = true;
pub const DEFAULT_GRADLE_MAX_WORKERS: u32 = 2;
pub const DEFAULT_GRADLE_JVM_XMX_MIB: u64 = 768;

pub const USAGE: &str = "\
hope-coordinator — local per-user build orchestration core

USAGE:
    hope-coordinator [OPTIONS]

OPTIONS:
    --home DIR                     Private state directory (default: $HOPE_HOME or $HOME/.hope)
    --socket PATH                  Unix socket path (default: <home>/run/coordinator.sock)
    --idle-grace-ms MS             Idle shutdown grace period (default: 60000; TRD T-07 initial 60s)
    --cancel-grace-ms MS           Graceful SIGTERM window per cancelled process tree (default: 2000)
    --cancel-kill-wait-ms MS       Bounded wait after SIGKILL escalation (default: 2000)
    --telemetry-interval-ms MS     Telemetry sampling interval, 0 disables (default: 1000)
    --memory-cap-mb MB             Configured build memory cap (default: derived from physical memory)
    --safety-reserve-mb MB         Memory safety reserve subtracted from capacity (default: 1024)
    --cpu-cap-units N              Optional CPU unit cap (default: detected logical cores)
    --disk-reserve-mb MB           Disk headroom reserve (default: 512)
    --partial-frame-timeout-ms MS  Max stall for a partially received IPC frame (default: 5000)
    --write-timeout-ms MS          Socket write timeout for slow clients (default: 5000)
    --events-bus-capacity N        Per-subscriber bounded event queue (default: 64)
    --android-sdk PATH             Android SDK root override (default: $ANDROID_HOME/$ANDROID_SDK_ROOT/local.properties)
    --jdk-home PATH                JDK home override (default: $JAVA_HOME or java on PATH)
    --apksigner PATH               apksigner executable override (default: $HOPE_APKSIGNER or SDK build-tools)
    --jarsigner PATH               jarsigner executable override (default: $HOPE_JARSIGNER or JDK bin)
    --flutter PATH                 Flutter executable override (default: $HOPE_FLUTTER or flutter on PATH)
    --policy-worker PATH           Blood policy worker executable (argv, framed stdio JSON; default: Rust fallback)
    --policy-fallback-on-worker-failure
                                   Explicitly allow Rust fallback after policy worker retries are exhausted
                                   (default: admission stays closed with HOPE_POLICY_UNAVAILABLE)
    --policy-timeout-ms MS         Per-request policy worker timeout (default: 2000)
    --policy-max-retries N         Retries after the first policy worker failure (default: 3)
    --verification-timeout-ms MS   Per-verifier (apksigner/jarsigner) timeout (default: 30000)
    --log-max-lines N              Bounded build log lines kept per session (default: 400)
    --log-max-bytes N              Bounded build log bytes kept per session (default: 65536)
    --cache-max-mb MB              Verified-artifact cache budget; 0 disables (default: 0)
    --cache-dir PATH               Cache directory (default: <state>/cache when enabled)
    --critical-autocancel-grace-ms MS
                                   Opt-in pressure policy: cancel opted-in low-priority
                                   sessions after this Critical-pressure grace period
                                   (default: 0 disabled; never cancels normal/high)
    --gradle-tuning tuned|off      Gradle launch policy (default: tuned: --parallel,
                                   --build-cache, bounded workers; off = default Gradle)
    --gradle-max-workers N         Tuned Gradle worker bound, 1..=64 (default: 2)
    --gradle-jvm-xmx-mib MB        Gradle launcher GRADLE_OPTS heap, 256..=8192 (default: 768);
                                   build daemon and workers may use different JVM settings
    -h, --help                     Print this help
    -V, --version                  Print version

EXIT CODES:
    0  clean shutdown
    1  startup/runtime error
    2  usage error
    3  coordinator already running for this home
";

#[derive(Debug, Clone)]
pub struct CliConfig {
    pub home: PathBuf,
    pub socket_override: Option<PathBuf>,
    pub idle_grace: Duration,
    pub cancel_grace: Duration,
    pub cancel_kill_wait: Duration,
    pub telemetry_interval: Duration,
    pub memory_cap_bytes: Option<u64>,
    pub safety_reserve_bytes: u64,
    pub cpu_cap_units: Option<u32>,
    pub disk_reserve_bytes: u64,
    pub partial_frame_timeout: Duration,
    pub write_timeout: Duration,
    pub event_bus_capacity: usize,
    pub android_sdk: Option<PathBuf>,
    pub jdk_home: Option<PathBuf>,
    pub apksigner: Option<PathBuf>,
    pub jarsigner: Option<PathBuf>,
    pub flutter: Option<PathBuf>,
    pub policy_worker: Option<PathBuf>,
    pub policy_fallback_on_worker_failure: bool,
    pub policy_timeout: Duration,
    pub policy_max_retries: u32,
    pub verification_timeout: Duration,
    pub log_max_lines: usize,
    pub log_max_bytes: usize,
    pub cache_max_bytes: u64,
    pub cache_dir: Option<PathBuf>,
    pub critical_autocancel_grace: Duration,
    pub gradle_tuning: GradleTuning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Version,
    Run,
}

fn default_home() -> Result<PathBuf, String> {
    if let Some(home) = std::env::var_os("HOPE_HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| "HOME is not set; pass --home DIR".to_string())?;
    if home.is_empty() {
        return Err("HOME is empty; pass --home DIR".to_string());
    }
    Ok(PathBuf::from(home).join(".hope"))
}

fn parse_u64(value: &str, flag: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| format!("invalid value for {flag}: {value:?} (expected unsigned integer)"))
}

/// Parses coordinator arguments. Does not touch the filesystem.
pub fn parse_args(args: &[String]) -> Result<(CliAction, Option<CliConfig>), String> {
    let mut home: Option<PathBuf> = None;
    let mut socket_override: Option<PathBuf> = None;
    let mut idle_grace_ms = DEFAULT_IDLE_GRACE_MS;
    let mut cancel_grace_ms = DEFAULT_CANCEL_GRACE_MS;
    let mut cancel_kill_wait_ms = DEFAULT_CANCEL_KILL_WAIT_MS;
    let mut telemetry_interval_ms = DEFAULT_TELEMETRY_INTERVAL_MS;
    let mut memory_cap_mb: Option<u64> = None;
    let mut safety_reserve_mb = DEFAULT_SAFETY_RESERVE_MB;
    let mut cpu_cap_units: Option<u32> = None;
    let mut disk_reserve_mb = DEFAULT_DISK_RESERVE_MB;
    let mut partial_frame_timeout_ms = DEFAULT_PARTIAL_FRAME_TIMEOUT_MS;
    let mut write_timeout_ms = DEFAULT_WRITE_TIMEOUT_MS;
    let mut event_bus_capacity = DEFAULT_EVENT_BUS_CAPACITY;
    let mut android_sdk: Option<PathBuf> = None;
    let mut jdk_home: Option<PathBuf> = None;
    let mut apksigner: Option<PathBuf> = None;
    let mut jarsigner: Option<PathBuf> = None;
    let mut flutter: Option<PathBuf> = None;
    let mut policy_worker: Option<PathBuf> = None;
    let mut policy_fallback_on_worker_failure = false;
    let mut policy_timeout_ms = DEFAULT_POLICY_TIMEOUT_MS;
    let mut policy_max_retries = DEFAULT_POLICY_MAX_RETRIES;
    let mut verification_timeout_ms = DEFAULT_VERIFICATION_TIMEOUT_MS;
    let mut log_max_lines = DEFAULT_LOG_MAX_LINES;
    let mut log_max_bytes = DEFAULT_LOG_MAX_BYTES;
    let mut cache_max_mb = DEFAULT_CACHE_MAX_MB;
    let mut cache_dir: Option<PathBuf> = None;
    let mut critical_autocancel_grace_ms = DEFAULT_CRITICAL_AUTOCANCEL_GRACE_MS;
    let mut gradle_tuning_enabled = DEFAULT_GRADLE_TUNING;
    let mut gradle_max_workers = DEFAULT_GRADLE_MAX_WORKERS;
    let mut gradle_jvm_xmx_mib = DEFAULT_GRADLE_JVM_XMX_MIB;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let mut next = |flag: &str| -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match arg {
            "-h" | "--help" => return Ok((CliAction::Help, None)),
            "-V" | "--version" => return Ok((CliAction::Version, None)),
            "--home" => home = Some(PathBuf::from(next("--home")?)),
            "--socket" => socket_override = Some(PathBuf::from(next("--socket")?)),
            "--idle-grace-ms" => idle_grace_ms = parse_u64(&next(arg)?, arg)?,
            "--cancel-grace-ms" => cancel_grace_ms = parse_u64(&next(arg)?, arg)?,
            "--cancel-kill-wait-ms" => cancel_kill_wait_ms = parse_u64(&next(arg)?, arg)?,
            "--telemetry-interval-ms" => telemetry_interval_ms = parse_u64(&next(arg)?, arg)?,
            "--memory-cap-mb" => memory_cap_mb = Some(parse_u64(&next(arg)?, arg)?),
            "--safety-reserve-mb" => safety_reserve_mb = parse_u64(&next(arg)?, arg)?,
            "--cpu-cap-units" => {
                let v = parse_u64(&next(arg)?, arg)?;
                cpu_cap_units = Some(u32::try_from(v).map_err(|_| format!("--cpu-cap-units out of range: {v}"))?);
            }
            "--disk-reserve-mb" => disk_reserve_mb = parse_u64(&next(arg)?, arg)?,
            "--partial-frame-timeout-ms" => {
                partial_frame_timeout_ms = parse_u64(&next(arg)?, arg)?
            }
            "--write-timeout-ms" => write_timeout_ms = parse_u64(&next(arg)?, arg)?,
            "--events-bus-capacity" => {
                let v = parse_u64(&next(arg)?, arg)?;
                if v == 0 || v > 100_000 {
                    return Err("--events-bus-capacity must be 1..=100000".to_string());
                }
                event_bus_capacity = v as usize;
            }
            "--android-sdk" => android_sdk = Some(PathBuf::from(next(arg)?)),
            "--jdk-home" => jdk_home = Some(PathBuf::from(next(arg)?)),
            "--apksigner" => apksigner = Some(PathBuf::from(next(arg)?)),
            "--jarsigner" => jarsigner = Some(PathBuf::from(next(arg)?)),
            "--flutter" => flutter = Some(PathBuf::from(next(arg)?)),
            "--policy-worker" => policy_worker = Some(PathBuf::from(next(arg)?)),
            "--policy-fallback-on-worker-failure" => policy_fallback_on_worker_failure = true,
            "--policy-timeout-ms" => policy_timeout_ms = parse_u64(&next(arg)?, arg)?,
            "--policy-max-retries" => {
                let v = parse_u64(&next(arg)?, arg)?;
                policy_max_retries = u32::try_from(v)
                    .map_err(|_| format!("--policy-max-retries out of range: {v}"))?;
            }
            "--verification-timeout-ms" => verification_timeout_ms = parse_u64(&next(arg)?, arg)?,
            "--log-max-lines" => {
                let v = parse_u64(&next(arg)?, arg)?;
                if v == 0 || v > 100_000 {
                    return Err("--log-max-lines must be 1..=100000".to_string());
                }
                log_max_lines = v;
            }
            "--log-max-bytes" => {
                let v = parse_u64(&next(arg)?, arg)?;
                if v == 0 || v > 64 * 1024 * 1024 {
                    return Err("--log-max-bytes must be 1..=67108864".to_string());
                }
                log_max_bytes = v;
            }
            "--cache-max-mb" => {
                let v = parse_u64(&next(arg)?, arg)?;
                if v > 65_536 {
                    return Err("--cache-max-mb must be 0..=65536".to_string());
                }
                cache_max_mb = v;
            }
            "--cache-dir" => cache_dir = Some(PathBuf::from(next(arg)?)),
            "--critical-autocancel-grace-ms" => {
                critical_autocancel_grace_ms = parse_u64(&next(arg)?, arg)?;
            }
            "--gradle-tuning" => {
                let value = next(arg)?;
                match value.as_str() {
                    "tuned" => gradle_tuning_enabled = true,
                    "off" => gradle_tuning_enabled = false,
                    other => {
                        return Err(format!(
                            "invalid --gradle-tuning value {other:?}; expected tuned or off"
                        ))
                    }
                }
            }
            "--gradle-max-workers" => {
                let v = parse_u64(&next(arg)?, arg)?;
                if v == 0 || v > 64 {
                    return Err("--gradle-max-workers must be 1..=64".to_string());
                }
                gradle_max_workers = v as u32;
            }
            "--gradle-jvm-xmx-mib" => {
                let v = parse_u64(&next(arg)?, arg)?;
                if !(256..=8192).contains(&v) {
                    return Err("--gradle-jvm-xmx-mib must be 256..=8192".to_string());
                }
                gradle_jvm_xmx_mib = v;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let home = match home {
        Some(home) => home,
        None => default_home()?,
    };
    let absolute_home = std::path::absolute(&home)
        .map_err(|e| format!("cannot resolve home {}: {e}", home.display()))?;
    if absolute_home.parent().is_none() {
        return Err("home must not be the filesystem root".to_string());
    }
    let config = CliConfig {
        home: absolute_home,
        socket_override: socket_override.map(|p| std::path::absolute(&p).unwrap_or(p)),
        idle_grace: Duration::from_millis(idle_grace_ms),
        cancel_grace: Duration::from_millis(cancel_grace_ms),
        cancel_kill_wait: Duration::from_millis(cancel_kill_wait_ms),
        telemetry_interval: Duration::from_millis(telemetry_interval_ms),
        memory_cap_bytes: memory_cap_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
        safety_reserve_bytes: safety_reserve_mb.saturating_mul(1024 * 1024),
        cpu_cap_units,
        disk_reserve_bytes: disk_reserve_mb.saturating_mul(1024 * 1024),
        partial_frame_timeout: Duration::from_millis(partial_frame_timeout_ms.max(1)),
        write_timeout: Duration::from_millis(write_timeout_ms.max(1)),
        event_bus_capacity,
        android_sdk: android_sdk.map(|p| std::path::absolute(&p).unwrap_or(p)),
        jdk_home: jdk_home.map(|p| std::path::absolute(&p).unwrap_or(p)),
        apksigner: apksigner.map(|p| std::path::absolute(&p).unwrap_or(p)),
        jarsigner: jarsigner.map(|p| std::path::absolute(&p).unwrap_or(p)),
        flutter: flutter.map(|p| std::path::absolute(&p).unwrap_or(p)),
        policy_worker: policy_worker.map(|p| std::path::absolute(&p).unwrap_or(p)),
        policy_fallback_on_worker_failure,
        policy_timeout: Duration::from_millis(policy_timeout_ms.max(1)),
        policy_max_retries,
        verification_timeout: Duration::from_millis(verification_timeout_ms.max(1)),
        log_max_lines: log_max_lines as usize,
        log_max_bytes: log_max_bytes as usize,
        cache_max_bytes: cache_max_mb.saturating_mul(1024 * 1024),
        cache_dir: cache_dir.map(|p| std::path::absolute(&p).unwrap_or(p)),
        critical_autocancel_grace: Duration::from_millis(critical_autocancel_grace_ms),
        gradle_tuning: GradleTuning {
            enabled: gradle_tuning_enabled,
            parallel: true,
            build_cache: true,
            max_workers: gradle_max_workers,
            jvm_xmx_mib: gradle_jvm_xmx_mib,
        },
    };
    Ok((CliAction::Run, Some(config)))
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub home: PathBuf,
    pub run_dir: PathBuf,
    pub state_dir: PathBuf,
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub journal_path: PathBuf,
    pub idle_grace: Duration,
    pub cancel_grace: Duration,
    pub cancel_kill_wait: Duration,
    pub telemetry_interval: Duration,
    pub memory_cap_bytes: Option<u64>,
    pub safety_reserve_bytes: u64,
    pub cpu_cap_units: Option<u32>,
    pub disk_reserve_bytes: u64,
    pub partial_frame_timeout: Duration,
    pub write_timeout: Duration,
    pub event_bus_capacity: usize,
    pub android_sdk: Option<PathBuf>,
    pub jdk_home: Option<PathBuf>,
    pub apksigner: Option<PathBuf>,
    pub jarsigner: Option<PathBuf>,
    pub flutter: Option<PathBuf>,
    pub policy_worker: Option<PathBuf>,
    pub policy_fallback_on_worker_failure: bool,
    pub policy_timeout: Duration,
    pub policy_max_retries: u32,
    pub verification_timeout: Duration,
    pub log_max_lines: usize,
    pub log_max_bytes: usize,
    pub cache_max_bytes: u64,
    pub cache_dir: PathBuf,
    pub critical_autocancel_grace: Duration,
    pub gradle_tuning: GradleTuning,
}

impl CliConfig {
    /// Creates the private directory layout (0700) and resolves concrete paths.
    pub fn resolve(self) -> io::Result<ResolvedConfig> {
        ensure_private_dir(&self.home)?;
        let home = std::fs::canonicalize(&self.home)?;
        let run_dir = home.join("run");
        let state_dir = home.join("state");
        ensure_private_dir(&run_dir)?;
        ensure_private_dir(&state_dir)?;
        let socket_path = match self.socket_override {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        ensure_private_dir(parent)?;
                    }
                }
                path
            }
            None => run_dir.join("coordinator.sock"),
        };
        let lock_path = run_dir.join("coordinator.lock");
        let journal_path = state_dir.join("journal.db");
        let cache_dir = self.cache_dir.unwrap_or_else(|| state_dir.join("cache"));
        Ok(ResolvedConfig {
            home,
            run_dir,
            state_dir,
            socket_path,
            lock_path,
            journal_path,
            idle_grace: self.idle_grace,
            cancel_grace: self.cancel_grace,
            cancel_kill_wait: self.cancel_kill_wait,
            telemetry_interval: self.telemetry_interval,
            memory_cap_bytes: self.memory_cap_bytes,
            safety_reserve_bytes: self.safety_reserve_bytes,
            cpu_cap_units: self.cpu_cap_units,
            disk_reserve_bytes: self.disk_reserve_bytes,
            partial_frame_timeout: self.partial_frame_timeout,
            write_timeout: self.write_timeout,
            event_bus_capacity: self.event_bus_capacity,
            android_sdk: self.android_sdk,
            jdk_home: self.jdk_home,
            apksigner: self.apksigner,
            jarsigner: self.jarsigner,
            flutter: self.flutter,
            policy_worker: self.policy_worker,
            policy_fallback_on_worker_failure: self.policy_fallback_on_worker_failure,
            policy_timeout: self.policy_timeout,
            policy_max_retries: self.policy_max_retries,
            verification_timeout: self.verification_timeout,
            log_max_lines: self.log_max_lines,
            log_max_bytes: self.log_max_bytes,
            cache_max_bytes: self.cache_max_bytes,
            cache_dir,
            critical_autocancel_grace: self.critical_autocancel_grace,
            gradle_tuning: self.gradle_tuning,
        })
    }

}

/// Builds governor configuration from CLI caps + defaults.
pub fn governor_config_from(config: &ResolvedConfig) -> GovernorConfig {
    GovernorConfig {
        memory_cap_bytes: config.memory_cap_bytes,
        safety_reserve_bytes: config.safety_reserve_bytes,
        cpu_cap_units: config.cpu_cap_units,
        disk_reserve_bytes: config.disk_reserve_bytes,
        ..GovernorConfig::default()
    }
}

/// Derives capacity inputs from a telemetry snapshot. `non_build_demand` is
/// estimated as `total - available` at coordinator startup (no Hope-managed
/// builds are running yet), so running managed memory is never subtracted
/// twice.
pub fn capacity_inputs_from_telemetry(snapshot: &TelemetrySnapshot) -> CapacityInputs {
    let physical = snapshot.memory.total_bytes;
    let non_build = match (snapshot.memory.total_bytes, snapshot.memory.available_bytes) {
        (Some(total), Some(available)) => total.saturating_sub(available),
        _ => 0,
    };
    CapacityInputs {
        physical_memory_bytes: physical,
        non_build_demand_bytes: non_build,
        cpu_units: snapshot.cpu.logical_cores,
        disk_available_bytes: snapshot.disk.available_bytes,
    }
}

pub fn socket_for_home(home: &Path) -> PathBuf {
    home.join("run").join("coordinator.sock")
}

/// Default pressure policy (documented in `docs/RESOURCE-GOVERNOR.md`):
/// 1s sampling, 10 stable samples to recover.
pub fn default_pressure_policy() -> PressurePolicy {
    PressurePolicy::default()
}

impl ResolvedConfig {
    /// Toolchain overrides for the RN/Expo adapter and artifact verifiers.
    pub fn toolchain_overrides(&self) -> ToolchainOverrides {
        ToolchainOverrides {
            android_sdk: self.android_sdk.clone(),
            jdk_home: self.jdk_home.clone(),
            apksigner: self.apksigner.clone(),
            jarsigner: self.jarsigner.clone(),
            flutter: self.flutter.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_defaults_and_flags() {
        let (action, cfg) = parse_args(&args(&["--home", "/tmp/hope-home-x"])).unwrap();
        assert_eq!(action, CliAction::Run);
        let cfg = cfg.unwrap();
        assert_eq!(cfg.home, PathBuf::from("/tmp/hope-home-x"));
        assert_eq!(cfg.idle_grace, Duration::from_millis(60_000));
        assert_eq!(cfg.cancel_grace, Duration::from_millis(2_000));
        assert_eq!(cfg.telemetry_interval, Duration::from_millis(1_000));
        assert_eq!(cfg.safety_reserve_bytes, 1024 * 1024 * 1024);
        assert_eq!(cfg.disk_reserve_bytes, 512 * 1024 * 1024);
        assert_eq!(cfg.memory_cap_bytes, None);
        assert_eq!(cfg.event_bus_capacity, 64);
        assert_eq!(cfg.cache_max_bytes, 0);
        assert_eq!(cfg.cache_dir, None);
        assert_eq!(cfg.critical_autocancel_grace, Duration::ZERO);

        let (_, cfg) = parse_args(&args(&[
            "--home",
            "/tmp/h",
            "--socket",
            "/tmp/s.sock",
            "--idle-grace-ms",
            "250",
            "--memory-cap-mb",
            "4096",
            "--cpu-cap-units",
            "6",
            "--telemetry-interval-ms",
            "0",
            "--cache-max-mb",
            "64",
            "--cache-dir",
            "/tmp/hope-cache",
            "--critical-autocancel-grace-ms",
            "1500",
        ]))
        .unwrap();
        let cfg = cfg.unwrap();
        assert_eq!(cfg.socket_override, Some(PathBuf::from("/tmp/s.sock")));
        assert_eq!(cfg.idle_grace, Duration::from_millis(250));
        assert_eq!(cfg.memory_cap_bytes, Some(4096 * 1024 * 1024));
        assert_eq!(cfg.cpu_cap_units, Some(6));
        assert_eq!(cfg.telemetry_interval, Duration::from_millis(0));
        assert_eq!(cfg.cache_max_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.cache_dir, Some(PathBuf::from("/tmp/hope-cache")));
        assert_eq!(cfg.critical_autocancel_grace, Duration::from_millis(1500));
    }

    #[test]
    fn help_version_and_errors() {
        assert_eq!(parse_args(&args(&["--help"])).unwrap().0, CliAction::Help);
        assert_eq!(parse_args(&args(&["-V"])).unwrap().0, CliAction::Version);
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--idle-grace-ms"])).is_err());
        assert!(parse_args(&args(&["--idle-grace-ms", "abc"])).is_err());
        assert!(parse_args(&args(&["--events-bus-capacity", "0"])).is_err());
        assert!(parse_args(&args(&["--cache-max-mb", "65537"])).is_err());
        assert!(parse_args(&args(&["--cache-max-mb", "zero"])).is_err());
    }

    #[test]
    fn telemetry_inputs_do_not_double_count_managed_memory() {
        use hope_telemetry::{
            CpuTelemetry, DiskTelemetry, MemoryTelemetry, TelemetryCapabilities,
            TelemetrySnapshot,
        };
        let snapshot = TelemetrySnapshot {
            sampled_at_ms: 1,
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
                total_bytes: Some(16_000),
                available_bytes: Some(10_000),
                ..MemoryTelemetry::default()
            },
            cpu: CpuTelemetry {
                logical_cores: Some(8),
                ..CpuTelemetry::default()
            },
            disk: DiskTelemetry {
                path: "/".into(),
                filesystem: Some("apfs".into()),
                total_bytes: Some(100_000),
                available_bytes: Some(40_000),
            },
            unknown_fields: vec![],
        };
        let inputs = capacity_inputs_from_telemetry(&snapshot);
        assert_eq!(inputs.physical_memory_bytes, Some(16_000));
        assert_eq!(inputs.non_build_demand_bytes, 6_000);
        assert_eq!(inputs.cpu_units, Some(8));
        assert_eq!(inputs.disk_available_bytes, Some(40_000));
    }
    #[test]
    fn parses_gradle_tuning_flags_and_defaults() {
        let (_, cfg) = parse_args(&args(&["--home", "/tmp/hope-tuning"])).unwrap();
        let t = cfg.unwrap().gradle_tuning;
        assert!(t.enabled);
        assert!(t.parallel);
        assert!(t.build_cache);
        assert_eq!(t.max_workers, 2);
        assert_eq!(t.jvm_xmx_mib, 768);
        let (_, cfg) = parse_args(&args(&[
            "--home", "/tmp/hope-tuning", "--gradle-tuning", "off",
            "--gradle-max-workers", "4", "--gradle-jvm-xmx-mib", "1024",
        ])).unwrap();
        let t = cfg.unwrap().gradle_tuning;
        assert!(!t.enabled);
        assert_eq!(t.max_workers, 4);
        assert_eq!(t.jvm_xmx_mib, 1024);
        assert!(parse_args(&args(&["--home", "/tmp/h", "--gradle-tuning", "fast"])).is_err());
        assert!(parse_args(&args(&["--home", "/tmp/h", "--gradle-max-workers", "0"])).is_err());
        assert!(parse_args(&args(&["--home", "/tmp/h", "--gradle-jvm-xmx-mib", "128"])).is_err());
    }

}
