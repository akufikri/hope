//! Platform telemetry (H05/H17). macOS uses `sysctl`/`host_statistics64`/
//! `statfs`; Linux uses `/proc/meminfo`, `/proc/loadavg`, `/proc/pressure/*`
//! (PSI), `statvfs` and `/proc/mounts`. Any value that cannot be probed is
//! reported as `null`/`None` and listed in `unknown_fields` — never as a fake
//! zero. Capability flags record which probes are actually supported/working
//! on this machine. Other platforms (Windows) stay an honest all-unknown stub.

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

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::ffi::CString;
    use std::fs;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn parse_meminfo_kb(text: &str) -> Option<(u64, u64, u64, u64, u64, u64)> {
        let mut total = None;
        let mut available = None;
        let mut free = None;
        let mut inactive = None;
        let mut swap_total = None;
        let mut swap_free = None;
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let key = parts.next()?;
            let value: u64 = parts.next()?.parse().ok()?;
            let value = value.saturating_mul(1024);
            match key {
                "MemTotal:" => total = Some(value),
                "MemAvailable:" => available = Some(value),
                "MemFree:" => free = Some(value),
                "Inactive:" => inactive = Some(value),
                "SwapTotal:" => swap_total = Some(value),
                "SwapFree:" => swap_free = Some(value),
                _ => {}
            }
        }
        Some((total?, available?, free?, inactive?, swap_total?, swap_free?))
    }

    fn parse_psi_some_avg10(text: &str) -> Option<f64> {
        for line in text.lines() {
            let line = line.trim();
            if !line.starts_with("some ") {
                continue;
            }
            for token in line.split_whitespace() {
                if let Some(value) = token.strip_prefix("avg10=") {
                    return value.parse::<f64>().ok().filter(|v| v.is_finite());
                }
            }
        }
        None
    }

    /// PSI `some avg10` percent → existing pressure enum raw values
    /// (1 normal, 2 warning, 4 critical). Thresholds are explicit and
    /// documented in capabilities.notes; missing PSI stays unknown.
    fn pressure_raw_from_psi(avg10: f64) -> u32 {
        if avg10 >= 40.0 {
            4
        } else if avg10 >= 15.0 {
            2
        } else {
            1
        }
    }

    fn parse_loadavg(text: &str) -> Option<(f64, f64, f64)> {
        let mut parts = text.split_whitespace();
        let a = parts.next()?.parse::<f64>().ok()?;
        let b = parts.next()?.parse::<f64>().ok()?;
        let c = parts.next()?.parse::<f64>().ok()?;
        if [a, b, c].iter().all(|v| v.is_finite()) {
            Some((a, b, c))
        } else {
            None
        }
    }

    fn unescape_mount(value: &str) -> String {
        value
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\")
    }

    fn mount_fstype_for(path: &Path, mounts: &str) -> Option<String> {
        let canonical = fs::canonicalize(path).ok()?;
        let mut best: Option<(usize, String)> = None;
        for line in mounts.lines() {
            let mut fields = line.split_whitespace();
            let _dev = fields.next()?;
            let mp_raw = fields.next()?;
            let fstype = fields.next()?;
            let mp = unescape_mount(mp_raw);
            let mp_path = Path::new(&mp);
            if canonical == mp_path || canonical.starts_with(mp_path) {
                let len = mp.len();
                if best.as_ref().map(|(l, _)| len > *l).unwrap_or(true) {
                    best = Some((len, fstype.to_string()));
                }
            }
        }
        best.map(|(_, fstype)| fstype)
    }

    fn disk_usage(path: &Path) -> Option<(String, u64, u64)> {
        let canonical = fs::canonicalize(path).ok()?;
        let cpath = CString::new(canonical.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { mem::zeroed() };
        let r = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
        if r != 0 {
            return None;
        }
        let fstype = fs::read_to_string("/proc/mounts")
            .ok()
            .and_then(|mounts| mount_fstype_for(&canonical, &mounts))
            .unwrap_or_else(|| "unknown".to_string());
        let block = st.f_frsize as u64;
        let total = (st.f_blocks as u64).saturating_mul(block);
        let available = (st.f_bavail as u64).saturating_mul(block);
        Some((fstype, total, available))
    }

    pub fn sample(disk_path: &Path) -> TelemetrySnapshot {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size_bytes = if page_size > 0 { Some(page_size as u64) } else { None };
        let meminfo = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| parse_meminfo_kb(&text));
        let mut notes = Vec::new();
        let mut pressure_raw = None;
        let psi_text = fs::read_to_string("/proc/pressure/memory").ok();
        if let Some(text) = psi_text.as_deref() {
            if let Some(avg10) = parse_psi_some_avg10(text) {
                pressure_raw = Some(pressure_raw_from_psi(avg10));
                notes.push(
                    "memory pressure from /proc/pressure/memory some avg10: <15 normal, 15..<40 warning, >=40 critical".to_string(),
                );
            } else {
                notes.push("/proc/pressure/memory unreadable or missing some avg10; pressure unknown".to_string());
            }
        } else {
            notes.push("PSI /proc/pressure/memory unavailable; pressure unknown".to_string());
        }
        let pressure_level = pressure_raw.and_then(memory_pressure_from_raw);

        let mut memory = MemoryTelemetry {
            pressure_raw,
            pressure_level,
            page_size_bytes,
            ..MemoryTelemetry::default()
        };
        if let Some((total, available, free, inactive, swap_total, swap_free)) = meminfo {
            memory.total_bytes = Some(total);
            memory.available_bytes = Some(available.min(total));
            memory.free_bytes = Some(free);
            memory.inactive_bytes = Some(inactive);
            memory.swap_total_bytes = Some(swap_total);
            memory.swap_used_bytes = Some(swap_total.saturating_sub(swap_free));
        }

        let loads = fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|text| parse_loadavg(&text));
        let logical_cores = std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as u32)
            .filter(|v| *v > 0);
        let cpu = CpuTelemetry {
            logical_cores,
            load_average_1m: loads.map(|l| l.0),
            load_average_5m: loads.map(|l| l.1),
            load_average_15m: loads.map(|l| l.2),
        };

        let disk_probe = disk_usage(disk_path);
        let disk = DiskTelemetry {
            path: disk_path.display().to_string(),
            filesystem: disk_probe.as_ref().map(|d| d.0.clone()),
            total_bytes: disk_probe.as_ref().map(|d| d.1),
            available_bytes: disk_probe.as_ref().map(|d| d.2),
        };

        let capabilities = TelemetryCapabilities {
            platform: "linux".to_string(),
            memory: meminfo.is_some(),
            memory_pressure: pressure_raw.is_some(),
            swap: meminfo.is_some(),
            cpu: cpu.logical_cores.is_some() && loads.is_some(),
            disk: disk_probe.is_some(),
            notes,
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

    #[cfg(test)]
    mod linux_tests {
        use super::*;

        #[test]
        fn parses_proc_meminfo_loadavg_and_psi() {
            let mem = "MemTotal:        2048000 kB\nMemFree:  100000 kB\nMemAvailable: 500000 kB\nInactive: 250000 kB\nSwapTotal: 1000 kB\nSwapFree: 400 kB\n";
            let parsed = parse_meminfo_kb(mem).unwrap();
            assert_eq!(parsed.0, 2048000 * 1024);
            assert_eq!(parsed.1, 500000 * 1024);
            assert_eq!(parsed.4, 1000 * 1024);
            assert_eq!(parsed.5, 400 * 1024);
            let psi = "some avg10=12.50 avg60=3.00 avg300=1.00 total=9\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
            assert!((parse_psi_some_avg10(psi).unwrap() - 12.5).abs() < 1e-9);
            assert_eq!(pressure_raw_from_psi(0.0), 1);
            assert_eq!(pressure_raw_from_psi(15.0), 2);
            assert_eq!(pressure_raw_from_psi(40.0), 4);
            assert_eq!(parse_loadavg("0.50 0.25 0.10 1/100 1234\n"), Some((0.5, 0.25, 0.1)));
        }

        #[test]
        fn parses_longest_mount_point() {
            let mounts = "/dev/sda1 / ext4 rw 0 0\ntmpfs /tmp tmpfs rw 0 0\n/dev/sdb1 /tmp/ws xfs rw 0 0\n";
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let path = dir.path().join("sub");
            std::fs::create_dir_all(&path).unwrap();
            let fstype = mount_fstype_for(&path, mounts).unwrap();
            assert_eq!(fstype, "tmpfs", "test dir is under /tmp unless /tmp/ws matches");
        }

        #[test]
        fn linux_snapshot_capabilities_are_honest() {
            let dir = tempfile::tempdir().unwrap();
            let snap = sample(dir.path());
            assert_eq!(snap.capabilities.platform, "linux");
            assert!(snap.capabilities.memory, "proc meminfo should be readable");
            assert!(snap.capabilities.cpu, "proc loadavg + cores should be readable");
            assert!(snap.capabilities.disk, "statvfs should work on temp dir");
            if snap.memory.pressure_level.is_some() {
                assert!(snap.capabilities.memory_pressure);
                assert!(snap.memory.pressure_raw.is_some());
            } else {
                assert!(!snap.capabilities.memory_pressure);
                assert!(snap.unknown_fields.iter().any(|f| f == "memory.pressure_level"));
            }
            let total = snap.memory.total_bytes.unwrap();
            let available = snap.memory.available_bytes.unwrap();
            assert!(total > 0 && available > 0 && available <= total);
            assert!(snap.disk.total_bytes.unwrap() > 0);
            assert!(snap.disk.available_bytes.unwrap() <= snap.disk.total_bytes.unwrap());
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::*;
    use std::path::Path;

    /// Other platforms (Windows research) remain an honest all-unknown stub.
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
                    "platform telemetry is implemented for macOS and Linux; other platforms stay unknown (null), not zero".to_string(),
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
