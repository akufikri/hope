//! Platform telemetry (H05). macOS implementation uses `sysctl`/`host_statistics64`/
//! `statfs`; any value that cannot be probed is reported as `null`/`None` and
//! listed in `unknown_fields` — never as a fake zero. Capability flags record
//! which probes are actually supported/working on this machine.
//!
//! Linux/Windows behavior in this build: every platform value is unknown
//! (`capabilities.* = false`, values `null`, a note explains the stub). Linux
//! procfs/PSI support is H17 in `docs/SPEC-TASK.md` and is not fabricated here.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressureLevel {
    /// `kern.memorystatus_vm_pressure_level` == 1.
    Normal,
    /// `kern.memorystatus_vm_pressure_level` == 2.
    Warning,
    /// `kern.memorystatus_vm_pressure_level` == 4.
    Critical,
}

/// Maps the raw Darwin pressure level to the protocol enum. Unknown raw values
/// return `None` instead of being coerced.
pub fn memory_pressure_from_raw(raw: u32) -> Option<MemoryPressureLevel> {
    match raw {
        1 => Some(MemoryPressureLevel::Normal),
        2 => Some(MemoryPressureLevel::Warning),
        4 => Some(MemoryPressureLevel::Critical),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryTelemetry {
    pub total_bytes: Option<u64>,
    /// Reclaimable estimate: free + inactive + purgeable + speculative pages,
    /// clamped to `total_bytes`. This is an estimate, not a hard limit.
    pub available_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub inactive_bytes: Option<u64>,
    pub purgeable_bytes: Option<u64>,
    pub wired_bytes: Option<u64>,
    pub compressor_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub pressure_level: Option<MemoryPressureLevel>,
    /// Raw OS pressure level value, retained for diagnostics when unmapped.
    pub pressure_raw: Option<u32>,
    pub page_size_bytes: Option<u64>,
}

impl Default for MemoryTelemetry {
    fn default() -> Self {
        MemoryTelemetry {
            total_bytes: None,
            available_bytes: None,
            free_bytes: None,
            inactive_bytes: None,
            purgeable_bytes: None,
            wired_bytes: None,
            compressor_bytes: None,
            swap_used_bytes: None,
            swap_total_bytes: None,
            pressure_level: None,
            pressure_raw: None,
            page_size_bytes: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CpuTelemetry {
    pub logical_cores: Option<u32>,
    pub load_average_1m: Option<f64>,
    pub load_average_5m: Option<f64>,
    pub load_average_15m: Option<f64>,
}

impl Default for CpuTelemetry {
    fn default() -> Self {
        CpuTelemetry {
            logical_cores: None,
            load_average_1m: None,
            load_average_5m: None,
            load_average_15m: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiskTelemetry {
    pub path: String,
    pub filesystem: Option<String>,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelemetryCapabilities {
    pub platform: String,
    pub memory: bool,
    pub memory_pressure: bool,
    pub swap: bool,
    pub cpu: bool,
    pub disk: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TelemetrySnapshot {
    pub sampled_at_ms: u64,
    pub capabilities: TelemetryCapabilities,
    pub memory: MemoryTelemetry,
    pub cpu: CpuTelemetry,
    pub disk: DiskTelemetry,
    /// Names of fields whose probe failed; each of those fields is `null` in
    /// the serialized snapshot.
    pub unknown_fields: Vec<String>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Samples platform telemetry for the filesystem containing `disk_path`.
pub fn sample(disk_path: &Path) -> TelemetrySnapshot {
    platform::sample(disk_path)
}

fn collect_unknown(snapshot: &mut TelemetrySnapshot) {
    let mut unknown = Vec::new();
    let m = &snapshot.memory;
    let memory_fields: [(&str, bool); 12] = [
        ("memory.total_bytes", m.total_bytes.is_some()),
        ("memory.available_bytes", m.available_bytes.is_some()),
        ("memory.free_bytes", m.free_bytes.is_some()),
        ("memory.inactive_bytes", m.inactive_bytes.is_some()),
        ("memory.purgeable_bytes", m.purgeable_bytes.is_some()),
        ("memory.wired_bytes", m.wired_bytes.is_some()),
        ("memory.compressor_bytes", m.compressor_bytes.is_some()),
        ("memory.swap_used_bytes", m.swap_used_bytes.is_some()),
        ("memory.swap_total_bytes", m.swap_total_bytes.is_some()),
        ("memory.pressure_level", m.pressure_level.is_some()),
        ("memory.pressure_raw", m.pressure_raw.is_some()),
        ("memory.page_size_bytes", m.page_size_bytes.is_some()),
    ];
    for (name, known) in memory_fields {
        if !known {
            unknown.push(name.to_string());
        }
    }
    let c = &snapshot.cpu;
    for (name, known) in [
        ("cpu.logical_cores", c.logical_cores.is_some()),
        ("cpu.load_average_1m", c.load_average_1m.is_some()),
        ("cpu.load_average_5m", c.load_average_5m.is_some()),
        ("cpu.load_average_15m", c.load_average_15m.is_some()),
    ] {
        if !known {
            unknown.push(name.to_string());
        }
    }
    let d = &snapshot.disk;
    for (name, known) in [
        ("disk.filesystem", d.filesystem.is_some()),
        ("disk.total_bytes", d.total_bytes.is_some()),
        ("disk.available_bytes", d.available_bytes.is_some()),
    ] {
        if !known {
            unknown.push(name.to_string());
        }
    }
    snapshot.unknown_fields = unknown;
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::io;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    fn sysctl_bytes(name: &str) -> io::Result<Vec<u8>> {
        let cname = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid sysctl name"))?;
        let mut len: libc::size_t = 0;
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                ptr::null_mut(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                &mut len,
                ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(len);
        Ok(buf)
    }

    fn sysctl_u64(name: &str) -> Option<u64> {
        let buf = sysctl_bytes(name).ok()?;
        match buf.len() {
            8 => Some(u64::from_ne_bytes(buf.as_slice().try_into().ok()?)),
            4 => Some(u32::from_ne_bytes(buf.as_slice().try_into().ok()?) as u64),
            _ => None,
        }
    }

    fn sysctl_i32(name: &str) -> Option<i32> {
        let buf = sysctl_bytes(name).ok()?;
        if buf.len() == 4 {
            Some(i32::from_ne_bytes(buf.as_slice().try_into().ok()?))
        } else {
            None
        }
    }

    fn vm_stats() -> Option<libc::vm_statistics64> {
        let mut stats: libc::vm_statistics64 = unsafe { mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        #[allow(deprecated)]
        let host = unsafe { libc::mach_host_self() };
        let kr = unsafe {
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                &mut stats as *mut libc::vm_statistics64 as *mut libc::integer_t,
                &mut count,
            )
        };
        if kr == libc::KERN_SUCCESS {
            Some(stats)
        } else {
            None
        }
    }

    fn swap_usage() -> Option<(u64, u64, u64)> {
        let buf = sysctl_bytes("vm.swapusage").ok()?;
        if buf.len() != mem::size_of::<libc::xsw_usage>() {
            return None;
        }
        let usage = unsafe { ptr::read_unaligned(buf.as_ptr() as *const libc::xsw_usage) };
        Some((usage.xsu_total, usage.xsu_avail, usage.xsu_used))
    }

    fn load_average() -> Option<[f64; 3]> {
        let mut loads = [0f64; 3];
        let n = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
        if n == 3 {
            Some(loads)
        } else {
            None
        }
    }

    fn disk_usage(path: &Path) -> Option<(String, u64, u64)> {
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statfs = unsafe { mem::zeroed() };
        let r = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
        if r != 0 {
            return None;
        }
        let fs_name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let bsize = st.f_bsize as u64;
        let total = (st.f_blocks as u64).saturating_mul(bsize);
        let available = (st.f_bavail as u64).saturating_mul(bsize);
        Some((fs_name, total, available))
    }

    pub fn sample(disk_path: &Path) -> TelemetrySnapshot {
        let total_bytes = sysctl_u64("hw.memsize");
        let page_size_bytes = sysctl_u64("hw.pagesize");
        let vm = vm_stats();
        let pressure_raw = sysctl_i32("kern.memorystatus_vm_pressure_level")
            .and_then(|v| if v >= 0 { Some(v as u32) } else { None });
        let pressure_level = pressure_raw.and_then(memory_pressure_from_raw);
        let swap = swap_usage();

        let mut memory = MemoryTelemetry {
            total_bytes,
            pressure_raw,
            pressure_level,
            page_size_bytes,
            ..MemoryTelemetry::default()
        };
        if let Some(swap) = swap {
            memory.swap_total_bytes = Some(swap.0);
            memory.swap_used_bytes = Some(swap.2);
        }
        if let (Some(stats), Some(page)) = (vm, page_size_bytes) {
            let pages_to_bytes = |pages: u32| (pages as u64).saturating_mul(page);
            let free = pages_to_bytes(stats.free_count);
            let inactive = pages_to_bytes(stats.inactive_count);
            let purgeable = pages_to_bytes(stats.purgeable_count);
            let speculative = pages_to_bytes(stats.speculative_count);
            let wired = pages_to_bytes(stats.wire_count);
            let compressor = pages_to_bytes(stats.compressor_page_count);
            let reclaimable = free
                .saturating_add(inactive)
                .saturating_add(purgeable)
                .saturating_add(speculative);
            memory.free_bytes = Some(free);
            memory.inactive_bytes = Some(inactive);
            memory.purgeable_bytes = Some(purgeable);
            memory.wired_bytes = Some(wired);
            memory.compressor_bytes = Some(compressor);
            memory.available_bytes =
                Some(match total_bytes {
                    Some(total) => reclaimable.min(total),
                    None => reclaimable,
                });
        }

        let logical_cores = sysctl_u64("hw.logicalcpu")
            .map(|v| v as u32)
            .filter(|v| *v > 0)
            .or_else(|| {
                std::thread::available_parallelism()
                    .ok()
                    .map(|n| n.get() as u32)
            });
        let loads = load_average();
        let cpu = CpuTelemetry {
            logical_cores,
            load_average_1m: loads.map(|l| l[0]),
            load_average_5m: loads.map(|l| l[1]),
            load_average_15m: loads.map(|l| l[2]),
        };

        let disk_probe = disk_usage(disk_path);
        let disk = DiskTelemetry {
            path: disk_path.display().to_string(),
            filesystem: disk_probe.as_ref().map(|d| d.0.clone()),
            total_bytes: disk_probe.as_ref().map(|d| d.1),
            available_bytes: disk_probe.as_ref().map(|d| d.2),
        };

        let capabilities = TelemetryCapabilities {
            platform: "macos".to_string(),
            memory: total_bytes.is_some() && page_size_bytes.is_some() && vm.is_some(),
            memory_pressure: pressure_raw.is_some(),
            swap: swap.is_some(),
            cpu: cpu.logical_cores.is_some() && loads.is_some(),
            disk: disk_probe.is_some(),
            notes: Vec::new(),
        };

        let mut snapshot = TelemetrySnapshot {
            sampled_at_ms: now_ms(),
            capabilities,
            memory,
            cpu,
            disk,
            unknown_fields: Vec::new(),
        };
        collect_unknown(&mut snapshot);
        snapshot
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;
    use std::path::Path;

    /// Non-macOS stub: reports capability=false and leaves every platform value
    /// unknown. Linux procfs/PSI support is H17 and not implemented here.
    pub fn sample(disk_path: &Path) -> TelemetrySnapshot {
        let mut snapshot = TelemetrySnapshot {
            sampled_at_ms: now_ms(),
            capabilities: TelemetryCapabilities {
                platform: std::env::consts::OS.to_string(),
                memory: false,
                memory_pressure: false,
                swap: false,
                cpu: false,
                disk: false,
                notes: vec![
                    "platform telemetry is only implemented for macOS in this build; values are unknown (null), not zero".to_string(),
                ],
            },
            memory: MemoryTelemetry::default(),
            cpu: CpuTelemetry::default(),
            disk: DiskTelemetry {
                path: disk_path.display().to_string(),
                filesystem: None,
                total_bytes: None,
                available_bytes: None,
            },
            unknown_fields: Vec::new(),
        };
        collect_unknown(&mut snapshot);
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn pressure_mapping_never_coerces_unknown_values() {
        assert_eq!(memory_pressure_from_raw(1), Some(MemoryPressureLevel::Normal));
        assert_eq!(memory_pressure_from_raw(2), Some(MemoryPressureLevel::Warning));
        assert_eq!(memory_pressure_from_raw(4), Some(MemoryPressureLevel::Critical));
        assert_eq!(memory_pressure_from_raw(0), None);
        assert_eq!(memory_pressure_from_raw(3), None);
        assert_eq!(memory_pressure_from_raw(99), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_snapshot_has_real_values_and_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let snap = sample(dir.path());
        assert!(snap.sampled_at_ms > 0);
        assert_eq!(snap.capabilities.platform, "macos");
        assert!(snap.capabilities.memory, "memory capability should be detected");
        assert!(snap.capabilities.memory_pressure);
        assert!(snap.capabilities.swap);
        assert!(snap.capabilities.cpu);
        assert!(snap.capabilities.disk);

        let total = snap.memory.total_bytes.expect("total memory");
        let available = snap.memory.available_bytes.expect("available memory");
        assert!(total > 0);
        assert!(available > 0 && available <= total);
        assert!(snap.memory.page_size_bytes.unwrap() > 0);
        let level = snap.memory.pressure_level.expect("pressure level");
        assert!(matches!(
            level,
            MemoryPressureLevel::Normal | MemoryPressureLevel::Warning | MemoryPressureLevel::Critical
        ));
        assert!(snap.memory.pressure_raw.is_some());
        assert!(snap.memory.swap_total_bytes.is_some());
        assert!(snap.memory.swap_used_bytes.unwrap() <= snap.memory.swap_total_bytes.unwrap());

        assert!(snap.cpu.logical_cores.unwrap() >= 1);
        assert!(snap.cpu.load_average_1m.unwrap() >= 0.0);

        assert_eq!(snap.disk.path, dir.path().display().to_string());
        let disk_total = snap.disk.total_bytes.expect("disk total");
        let disk_avail = snap.disk.available_bytes.expect("disk available");
        assert!(disk_total > 0);
        assert!(disk_avail > 0 && disk_avail <= disk_total);
        assert!(snap.disk.filesystem.is_some());
        assert!(
            snap.unknown_fields.is_empty(),
            "no unknowns expected on macOS: {:?}",
            snap.unknown_fields
        );
        // Round-trips as JSON.
        let text = serde_json::to_string(&snap).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["memory"]["total_bytes"].as_u64(), Some(total));
        assert_eq!(value["capabilities"]["platform"], "macos");
    }

    #[test]
    fn unreadable_disk_is_reported_as_unknown_not_zero() {
        let snap = sample(Path::new("/nonexistent-hope-disk-probe"));
        assert!(!snap.capabilities.disk);
        assert!(snap.disk.total_bytes.is_none());
        assert!(snap.disk.available_bytes.is_none());
        assert!(snap.disk.filesystem.is_none());
        assert!(snap
            .unknown_fields
            .iter()
            .any(|f| f == "disk.available_bytes"));
        assert!(snap
            .unknown_fields
            .iter()
            .any(|f| f == "disk.total_bytes"));
        let value = serde_json::to_value(&snap).unwrap();
        assert!(value["disk"]["available_bytes"].is_null());
        assert!(value["disk"]["total_bytes"].is_null());
        // Explicitly not 0.
        assert_ne!(value["disk"]["available_bytes"], serde_json::json!(0));
    }

    #[test]
    fn collection_reports_missing_fields_as_unknown() {
        let mut snap = TelemetrySnapshot {
            sampled_at_ms: 1,
            capabilities: TelemetryCapabilities {
                platform: "test".into(),
                memory: false,
                memory_pressure: false,
                swap: false,
                cpu: false,
                disk: false,
                notes: vec![],
            },
            memory: MemoryTelemetry::default(),
            cpu: CpuTelemetry::default(),
            disk: DiskTelemetry {
                path: "/x".into(),
                filesystem: None,
                total_bytes: Some(0), // known zero stays out of unknown list
                available_bytes: None,
            },
            unknown_fields: vec![],
        };
        collect_unknown(&mut snap);
        assert!(snap.unknown_fields.contains(&"memory.total_bytes".to_string()));
        assert!(snap.unknown_fields.contains(&"cpu.logical_cores".to_string()));
        assert!(!snap.unknown_fields.contains(&"disk.total_bytes".to_string()));
        assert!(snap.unknown_fields.contains(&"disk.available_bytes".to_string()));
    }
}
