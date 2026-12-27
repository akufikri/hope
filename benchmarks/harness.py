#!/usr/bin/env python3
"""Hope reproducible benchmark harness (H02).

Runs B0-B4 conditions against pinned real-toolchain Android fixtures, records
raw per-sample JSONL and a separate summary JSON. The harness deliberately
uses only the Python standard library and never deletes user caches.

Conditions (docs/BENCHMARK-SPEC.md):
  B0 default-gradle      default Gradle invocation, projects sequentially
  B1 tuned-concurrent    tuned Gradle options, projects concurrently
  B2 tuned-sequential    tuned Gradle options, projects sequentially
  B3 rust-only           Hope coordinator with Rust fallback policy
  B4 blood-rust          Hope coordinator with Blood policy worker

Cache modes:
  warm  existing GRADLE_USER_HOME (or ~/.gradle), warmed once before samples
  cold  fresh GRADLE_USER_HOME per sample (requires network for dependencies)

All Gradle conditions pass --no-daemon so JVM processes are attributed to the
sample and no daemon outlives a run. Build-process memory is the periodic sum
of RSS for the build's process tree, excluding the coordinator/policy worker
and the probe. Disk I/O and energy are reported as null (not measured) unless a
future probe adds them; no zero is fabricated.
"""
import argparse
import ctypes
import datetime as dt
import json
import math
import os
import random
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SEED = 20261227
DEFAULT_JOBS = 2
SAMPLE_INTERVAL_S = 0.10
CONDITIONS = {
    "B0": {"name": "default-gradle", "kind": "gradle", "tuned": False, "concurrent": False},
    "B1": {"name": "tuned-concurrent", "kind": "gradle", "tuned": True, "concurrent": True},
    "B2": {"name": "tuned-sequential", "kind": "gradle", "tuned": True, "concurrent": False},
    "B3": {"name": "rust-only", "kind": "hope", "fallback": True, "concurrent": True,
           "gradle_tuning": "off", "profile_warm": False},
    "B4": {"name": "blood-rust", "kind": "hope", "fallback": False, "concurrent": True,
           "gradle_tuning": "off", "profile_warm": False},
    # H13.1 static parity: same tuned Gradle flags/cache and a warmed resource
    # profile as B1, so only orchestration differences remain.
    "B3P": {"name": "rust-only-tuned", "kind": "hope", "fallback": True, "concurrent": True,
            "gradle_tuning": "tuned", "profile_warm": True},
    "B4P": {"name": "blood-rust-tuned", "kind": "hope", "fallback": False, "concurrent": True,
            "gradle_tuning": "tuned", "profile_warm": True},
}
BASELINES = {
    "optimized-gradle": ["B0", "B1", "B2", "B3", "B4"],
    "tuned-parity": ["B0", "B1", "B2", "B3P", "B4P"],
    "all": ["B0", "B1", "B2", "B3", "B3P", "B4", "B4P"],
    "default-gradle": ["B0"],
    "tuned-concurrent": ["B1"],
    "tuned-sequential": ["B2"],
    "rust-only": ["B3"],
    "blood-rust": ["B4"],
}
WORKLOADS = {
    "single-warm-rn": {"fixture": "rn-expo-app", "projects": 1, "android_subdir": "android"},
    "two-warm-rn": {"fixture": "rn-expo-app", "projects": 2, "android_subdir": "android"},
}


class BenchError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code
        self.message = message


def now_iso():
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")


def redact_home(text):
    if not text:
        return text
    home = str(Path.home())
    return text.replace(home, "$HOME")


def run_cmd(argv, cwd=None, env=None, timeout=60, check=False):
    try:
        proc = subprocess.run(
            argv,
            cwd=str(cwd) if cwd else None,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
    except FileNotFoundError as exc:
        if check:
            raise BenchError(3, "missing executable: %s" % exc.filename)
        return None
    except subprocess.TimeoutExpired:
        if check:
            raise BenchError(3, "command timed out: %s" % " ".join(argv))
        return None
    if check and proc.returncode != 0:
        raise BenchError(
            3,
            "command failed (%d): %s\n%s"
            % (proc.returncode, " ".join(argv), (proc.stderr or proc.stdout)[-1000:]),
        )
    return proc


def parse_bytes(text):
    m = re.search(r"used\s*=\s*([0-9.]+)([KMGTP]?)", text or "")
    if not m:
        return None
    scale = {"": 1, "K": 1024, "M": 1024**2, "G": 1024**3, "T": 1024**4, "P": 1024**5}
    return int(float(m.group(1)) * scale[m.group(2)])


def read_swap_used_bytes():
    proc = run_cmd(["sysctl", "-n", "vm.swapusage"], timeout=5)
    if not proc or proc.returncode != 0:
        return None
    return parse_bytes(proc.stdout)


def pressure_reader():
    if sys.platform != "darwin":
        return lambda: None
    try:
        libc = ctypes.CDLL("libc.dylib", use_errno=True)
        fn = libc.sysctlbyname
        fn.argtypes = [
            ctypes.c_char_p,
            ctypes.c_void_p,
            ctypes.POINTER(ctypes.c_size_t),
            ctypes.c_void_p,
            ctypes.c_size_t,
        ]
        fn.restype = ctypes.c_int
    except Exception:
        return lambda: None

    def read():
        value = ctypes.c_int(0)
        size = ctypes.c_size_t(ctypes.sizeof(value))
        rc = fn(b"kern.memorystatus_vm_pressure_level", ctypes.byref(value), ctypes.byref(size), None, 0)
        return value.value if rc == 0 else None

    return read


def parse_ps_time(text):
    parts = text.strip().split(":")
    if not parts:
        return 0.0
    try:
        if len(parts) == 3:
            return int(parts[0]) * 3600 + int(parts[1]) * 60 + float(parts[2])
        if len(parts) == 2:
            return int(parts[0]) * 60 + float(parts[1])
        return float(parts[0])
    except ValueError:
        return 0.0


def ps_snapshot():
    proc = run_cmd(["ps", "-axo", "pid=,ppid=,pgid=,rss=,time="], timeout=5)
    if not proc or proc.returncode != 0:
        return None
    out = []
    for line in proc.stdout.splitlines():
        fields = line.split()
        if len(fields) < 5:
            continue
        try:
            out.append(
                {
                    "pid": int(fields[0]),
                    "ppid": int(fields[1]),
                    "pgid": int(fields[2]),
                    "rss": int(fields[3]) * 1024,
                    "cpu": parse_ps_time(fields[4]),
                }
            )
        except ValueError:
            continue
    return out


def descendants(snapshot, root_pid):
    children = {}
    for entry in snapshot:
        children.setdefault(entry["ppid"], []).append(entry["pid"])
    result = set()
    stack = list(children.get(root_pid, []))
    while stack:
        pid = stack.pop()
        if pid in result:
            continue
        result.add(pid)
        stack.extend(children.get(pid, []))
    return result


def process_tree_rss(snapshot, root_pid):
    """Return summed RSS for a present process and its descendants."""
    if not any(entry["pid"] == root_pid for entry in snapshot):
        return None
    pids = descendants(snapshot, root_pid)
    pids.add(root_pid)
    return sum(entry["rss"] for entry in snapshot if entry["pid"] in pids)


def sample_idle_tree(root_pid, count=11, interval=SAMPLE_INTERVAL_S):
    """Sample a coordinator tree between builds; fail closed on missing snapshots."""
    rss_values = []
    process_counts = []
    for index in range(count):
        snapshot = ps_snapshot()
        if snapshot is None:
            return None
        rss = process_tree_rss(snapshot, root_pid)
        if rss is None:
            return None
        rss_values.append(rss)
        process_counts.append(len(descendants(snapshot, root_pid)) + 1)
        if index + 1 < count:
            time.sleep(interval)
    return {
        "samples": count,
        "interval_ms": interval * 1000.0,
        "rss_median_bytes": statistics.median(rss_values),
        "rss_peak_bytes": max(rss_values),
        "process_count_min": min(process_counts),
        "process_count_max": max(process_counts),
    }


class Sampler(threading.Thread):
    """Polls build process-tree RSS/CPU and system pressure while a sample runs."""

    def __init__(self, root_pid, baseline_pids, pgid=None, include_root=True, roots=None):
        super().__init__(daemon=True)
        self.root_pid = root_pid
        self.baseline_pids = set(baseline_pids)
        self.pgid = pgid
        self.include_root = include_root
        # When multiple independent process trees run concurrently (e.g. two
        # direct Gradle projects), sample all roots into one aggregate RSS/CPU.
        self.roots = list(roots) if roots is not None else None
        self.auxiliary_roots = set()
        self.probe_pid = None
        self.auxiliary_lock = threading.Lock()
        self.stop_event = threading.Event()
        self.peak_rss_bytes = None
        self.peak_root_tree_rss_bytes = None
        self.peak_attributable_rss_bytes = None
        self.peak_probe_rss_bytes = None
        self.peak_pids = 0
        self.peak_rss_samples = 0
        self.max_cpu_by_pid = {}
        self.pressure_counts = {}
        self.pressure_warning_samples = 0
        self.pressure_warning_seconds = 0.0
        self.pressure_missing_samples = 0
        self.snapshot_failures = 0
        self.samples = 0
        self.read_pressure = pressure_reader()

    def add_auxiliary_root(self, pid, probe=False):
        with self.auxiliary_lock:
            self.auxiliary_roots.add(pid)
            if probe:
                self.probe_pid = pid

    def run(self):
        last_pressure = None
        last_pressure_at = None
        while not self.stop_event.is_set():
            snap = ps_snapshot()
            if snap is None:
                self.snapshot_failures += 1
                last_pressure = None
                last_pressure_at = None
                self.stop_event.wait(SAMPLE_INTERVAL_S)
                continue
            snap_pids = {e["pid"] for e in snap}
            monitored = set()
            if self.roots is not None:
                for root_pid, pgid, include_root in self.roots:
                    if root_pid:
                        monitored.update(descendants(snap, root_pid))
                    if pgid is not None:
                        monitored.update(e["pid"] for e in snap if e["pgid"] == pgid)
                    if include_root and root_pid in snap_pids:
                        monitored.add(root_pid)
            else:
                monitored = descendants(snap, self.root_pid) if self.root_pid else set()
                if self.root_pid in snap_pids:
                    root_tree = monitored | {self.root_pid}
                    tree_rss = sum(e["rss"] for e in snap if e["pid"] in root_tree)
                    if self.peak_root_tree_rss_bytes is None or tree_rss > self.peak_root_tree_rss_bytes:
                        self.peak_root_tree_rss_bytes = tree_rss
                if self.pgid is not None:
                    monitored.update(e["pid"] for e in snap if e["pgid"] == self.pgid)
                if self.include_root and self.root_pid in snap_pids:
                    monitored.add(self.root_pid)
                if not self.include_root:
                    monitored.discard(self.root_pid)
            attributable = set(monitored)
            if self.roots is None and self.root_pid in snap_pids:
                attributable.add(self.root_pid)
            with self.auxiliary_lock:
                auxiliary_roots = tuple(self.auxiliary_roots)
                probe_pid = self.probe_pid
            if probe_pid in snap_pids:
                probe_tree = descendants(snap, probe_pid) | {probe_pid}
                probe_rss = sum(e["rss"] for e in snap if e["pid"] in probe_tree)
                if self.peak_probe_rss_bytes is None or probe_rss > self.peak_probe_rss_bytes:
                    self.peak_probe_rss_bytes = probe_rss
            for pid in auxiliary_roots:
                if pid in snap_pids:
                    attributable.add(pid)
                attributable.update(descendants(snap, pid))
            if attributable:
                attributable_rss = sum(e["rss"] for e in snap if e["pid"] in attributable)
                if self.peak_attributable_rss_bytes is None or attributable_rss > self.peak_attributable_rss_bytes:
                    self.peak_attributable_rss_bytes = attributable_rss
            monitored.difference_update(self.baseline_pids)
            rss = sum(e["rss"] for e in snap if e["pid"] in monitored)
            if monitored and (self.peak_rss_bytes is None or rss > self.peak_rss_bytes):
                self.peak_rss_bytes = rss
                self.peak_pids = len(monitored)
            for e in snap:
                if e["pid"] in monitored:
                    prev = self.max_cpu_by_pid.get(e["pid"], 0.0)
                    if e["cpu"] > prev:
                        self.max_cpu_by_pid[e["pid"]] = e["cpu"]
            level = self.read_pressure()
            pressure_at = time.monotonic()
            if level is not None:
                if last_pressure is not None and last_pressure >= 2:
                    self.pressure_warning_seconds += pressure_at - last_pressure_at
                last_pressure = level
                last_pressure_at = pressure_at
                key = str(level)
                self.pressure_counts[key] = self.pressure_counts.get(key, 0) + 1
                if level >= 2:
                    self.pressure_warning_samples += 1
            else:
                self.pressure_missing_samples += 1
                last_pressure = None
                last_pressure_at = None
            self.samples += 1
            self.stop_event.wait(SAMPLE_INTERVAL_S)

    def stop(self):
        self.stop_event.set()
        self.join(timeout=5)


def cpu_seconds(sampler):
    if not sampler.max_cpu_by_pid:
        return None
    return round(sum(sampler.max_cpu_by_pid.values()), 3)


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    idx = max(0, min(len(ordered) - 1, int(math.ceil(len(ordered) * fraction) - 1)))
    return ordered[idx]


def summarize(samples):
    summary = {}
    groups = {}
    for sample in samples:
        groups.setdefault(sample["condition"], []).append(sample)
    for cond, rows in sorted(groups.items()):
        def metric(key):
            return [r[key] for r in rows if r.get(key) is not None]

        def stats(key):
            vals = metric(key)
            if not vals:
                return {"count": 0, "median": None, "min": None, "max": None}
            return {
                "count": len(vals),
                "median": statistics.median(vals),
                "min": min(vals),
                "max": max(vals),
            }

        durations = metric("makespan_ms")
        summary[cond] = {
            "condition_name": rows[0]["condition_name"],
            "runs": len(rows),
            "failed_runs": sum(1 for r in rows if not r["success"]),
            "failure_rate": round(sum(1 for r in rows if not r["success"]) / len(rows), 4),
            "artifact_correct_rate": round(sum(1 for r in rows if r["artifact_ok"]) / len(rows), 4),
            "makespan_ms": stats("makespan_ms"),
            "verified_end_to_end_ms": stats("verified_end_to_end_ms"),
            "verification_phase_ms": stats("verification_phase_ms"),
            "peak_managed_memory_bytes": stats("peak_managed_memory_bytes"),
            "peak_attributable_rss_bytes": stats("peak_attributable_rss_bytes"),
            "peak_probe_rss_bytes": stats("peak_probe_rss_bytes"),
            "hope_startup_tree_rss_bytes": stats("hope_startup_tree_rss_bytes"),
            "hope_peak_coordinator_tree_rss_bytes": stats("hope_peak_coordinator_tree_rss_bytes"),
            "swap_delta_bytes": stats("swap_delta_bytes"),
            "pressure_warning_duration_ms": stats("pressure_warning_duration_ms"),
            "responsiveness_p50_ms": stats("responsiveness_p50_ms"),
            "responsiveness_p95_ms": stats("responsiveness_p95_ms"),
            "responsiveness_p99_ms": stats("responsiveness_p99_ms"),
            "cpu_seconds_observed": stats("cpu_seconds_observed"),
            "queue_time_ms": stats("queue_time_ms"),
            "median_makespan_ms": statistics.median(durations) if durations else None,
        }
    return summary


def discover_toolchain(args, require=True):
    sdk_candidates = [args.android_sdk, os.environ.get("HOPE_REAL_ANDROID_SDK"),
                      os.environ.get("ANDROID_SDK_ROOT"), os.environ.get("ANDROID_HOME"),
                      str(Path.home() / "android-sdk")]
    sdk = None
    for candidate in sdk_candidates:
        if not candidate:
            continue
        path = Path(candidate)
        if (
            (path / "platforms/android-36/android.jar").is_file()
            and (path / "build-tools/36.0.0/apksigner").is_file()
            and (path / "build-tools/36.0.0/aapt2").is_file()
            and (path / "build-tools/36.0.0/d8").is_file()
        ):
            sdk = path.resolve()
            break
    jdk_candidates = [args.jdk_home, os.environ.get("HOPE_REAL_JDK_HOME"), os.environ.get("JAVA_HOME")]
    jdk = None
    for candidate in jdk_candidates:
        if not candidate:
            continue
        path = Path(candidate)
        if (path / "bin/java").is_file() and (path / "bin/jarsigner").is_file():
            jdk = path.resolve()
            break
    gradle = args.gradle or os.environ.get("HOPE_REAL_GRADLE") or shutil.which("gradle")
    gradle = str(Path(gradle).resolve()) if gradle and Path(gradle).exists() else (gradle or "")
    missing = []
    if not sdk:
        missing.append("Android SDK (platforms/android-36 + build-tools/36.0.0 apksigner/aapt2/d8)")
    if not jdk:
        missing.append("JDK 17+ home (bin/java and bin/jarsigner)")
    if not gradle:
        missing.append("Gradle executable (8.14)")
    if missing and require:
        raise BenchError(3, "missing benchmark toolchain: " + "; ".join(missing))
    return {"sdk": str(sdk) if sdk else None, "jdk": str(jdk) if jdk else None, "gradle": gradle, "missing": missing}


def collect_environment(tc):
    def out(argv):
        proc = run_cmd(argv, timeout=10)
        return proc.stdout.strip() if proc and proc.returncode == 0 else None

    def err(argv):
        proc = run_cmd(argv, timeout=10)
        return proc.stderr.strip() if proc and proc.returncode == 0 else None

    uname = out(["uname", "-a"])
    os_release = out(["sw_vers"])
    model = out(["sysctl", "-n", "hw.model"])
    cpu_brand = out(["sysctl", "-n", "machdep.cpu.brand_string"])
    mem_raw = out(["sysctl", "-n", "hw.memsize"])
    power = out(["pmset", "-g", "batt"])
    thermal = out(["pmset", "-g", "therm"])
    gradle_version = out([tc["gradle"], "--version"]) if tc["gradle"] else None
    java_version = err([str(Path(tc["jdk"]) / "bin/java"), "-version"]) if tc["jdk"] else None
    blood_version = out(["blood", "--version"]) if shutil.which("blood") else None
    cargo_version = out(["cargo", "--version"]) if shutil.which("cargo") else None
    git_head = out(["git", "-C", str(ROOT), "rev-parse", "HEAD"])
    git_status = out(["git", "-C", str(ROOT), "status", "--short"])
    process_count = None
    top_proc = out(["ps", "-axo", "pid="])
    if top_proc:
        process_count = len(top_proc.splitlines())
    top_names = []
    top = run_cmd(["ps", "-axo", "rss=,comm="], timeout=10)
    if top and top.returncode == 0:
        rows = []
        for line in top.stdout.splitlines():
            parts = line.strip().split(None, 1)
            if len(parts) == 2:
                try:
                    rows.append((int(parts[0]), Path(parts[1]).name))
                except ValueError:
                    pass
        rows.sort(reverse=True)
        top_names = [name for _, name in rows[:8]]
    data = {
        "captured_at": now_iso(),
        "platform": sys.platform,
        "uname": uname,
        "os": os_release,
        "machine": redact_home(model),
        "cpu_brand": cpu_brand,
        "logical_cores": os.cpu_count(),
        "memory_bytes": int(mem_raw) if mem_raw and mem_raw.isdigit() else None,
        "power": power,
        "thermal": thermal,
        "toolchain": {
            "android_sdk": redact_home(tc["sdk"]),
            "jdk": redact_home(tc["jdk"]),
            "gradle": redact_home(tc["gradle"]),
            "gradle_version": gradle_version.splitlines()[:8] if gradle_version else None,
            "java_version": java_version.splitlines()[:3] if java_version else None,
            "blood": blood_version,
            "cargo": cargo_version,
        },
        "git": {"head": git_head or "", "status": git_status or ""},
        "background": {"process_count": process_count, "top_process_names": top_names},
    }
    return data

def gradle_env(tc, cache_dir):
    env = os.environ.copy()
    env["ANDROID_HOME"] = tc["sdk"]
    env["ANDROID_SDK_ROOT"] = tc["sdk"]
    env["JAVA_HOME"] = tc["jdk"]
    env["PATH"] = str(Path(tc["jdk"]) / "bin") + os.pathsep + env.get("PATH", "")
    if cache_dir:
        env["GRADLE_USER_HOME"] = str(cache_dir)
    return env


def hope_coordinator_env(tc, sample_dir, cache_mode):
    cache_dir = sample_dir / "cold-gradle-home" if cache_mode == "cold" else None
    env = gradle_env(tc, cache_dir)
    env.pop("GRADLE_OPTS", None)
    env.pop("HOPE_GRADLE_OPTS", None)
    return env


def prepare_binaries(args):
    if args.skip_build:
        coord = ROOT / "core/rust/target/debug/hope-coordinator"
        client = ROOT / "core/rust/target/debug/hope-client"
        blood_cli = ROOT / "core/blood/cli/hope"
        policy = ROOT / "core/blood/policy/hope-policy"
        for path in (coord, client, blood_cli, policy):
            if not path.is_file():
                raise BenchError(3, "missing prebuilt binary: %s" % path)
        return {"coord": coord, "client": client, "blood_cli": blood_cli, "policy": policy}
    run_cmd(["cargo", "build", "--manifest-path", str(ROOT / "core/rust/Cargo.toml"), "--quiet"], cwd=ROOT, timeout=300, check=True)
    run_cmd(["blood", "build", "hope_policy.main", "-o", "policy/hope-policy"], cwd=ROOT / "core/blood", timeout=180, check=True)
    run_cmd(["blood", "build", "hope_cli.main", "-o", "cli/hope"], cwd=ROOT / "core/blood", timeout=180, check=True)
    bins = {
        "coord": ROOT / "core/rust/target/debug/hope-coordinator",
        "client": ROOT / "core/rust/target/debug/hope-client",
        "blood_cli": ROOT / "core/blood/cli/hope",
        "policy": ROOT / "core/blood/policy/hope-policy",
    }
    for path in bins.values():
        if not path.is_file():
            raise BenchError(3, "failed to build expected binary: %s" % path)
    return bins


def prepare_template(tc, out_dir, args):
    work_root = out_dir / "work"
    work_root.mkdir(parents=True, exist_ok=True)
    template = work_root / "template-rn-expo"
    if template.exists():
        shutil.rmtree(template)
    src = ROOT / "fixtures/real-toolchain/rn-expo-app"
    shutil.copytree(src, template)
    env = gradle_env(tc, None if args.cache_mode == "warm" else work_root / "cold-gradle-home")
    env["JAVA_HOME"] = tc["jdk"]
    wrapper = template / "android"
    proc = run_cmd(
        [tc["gradle"], "--no-daemon", "--console=plain", "wrapper", "--gradle-version", "8.14", "--distribution-type", "bin"],
        cwd=wrapper,
        env=env,
        timeout=180,
    )
    if not proc or proc.returncode != 0:
        detail = (proc.stderr or proc.stdout) if proc else "gradle not runnable"
        raise BenchError(3, "failed to generate Gradle wrapper: %s" % detail[-1200:])
    if not (wrapper / "gradlew").is_file():
        raise BenchError(3, "generated wrapper missing: %s" % (wrapper / "gradlew"))
    (wrapper / "gradlew").chmod(0o755)
    return template, work_root


def copy_project(template, sample_dir, index):
    dest = sample_dir / ("ws-%s" % index)
    shutil.copytree(template, dest, ignore=shutil.ignore_patterns(".gradle", "build", "android/app/build"))
    return dest


def artifact_path(ws, artifact):
    if artifact == "apk":
        return ws / "android/app/build/outputs/apk/release/app-release.apk"
    return ws / "android/app/build/outputs/bundle/release/app-release.aab"


def verify_artifact(path, artifact, tc):
    if not path.is_file() or path.stat().st_size <= 10000:
        return False, "artifact missing or too small: %s" % path
    if artifact == "apk":
        proc = run_cmd([str(Path(tc["sdk"]) / "build-tools/36.0.0/apksigner"), "verify", "--verbose", str(path)], timeout=60)
    else:
        proc = run_cmd([str(Path(tc["jdk"]) / "bin/jarsigner"), "-verify", "-strict", str(path)], timeout=60)
    if not proc or proc.returncode != 0:
        return False, (proc.stderr or proc.stdout)[-600:] if proc else "verifier unavailable"
    text = (proc.stdout or "") + (proc.stderr or "")
    if artifact == "apk" and "Verifies" not in text:
        return False, "apksigner output missing Verifies"
    if artifact == "aab" and "jar verified" not in text.lower():
        return False, "jarsigner output missing jar verified"
    return True, None


def start_probe():
    return subprocess.Popen(
        [sys.executable, str(ROOT / "benchmarks/probe.py"), "--interval-ms", "20"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def stop_probe(proc):
    proc.terminate()
    try:
        out, _err = proc.communicate(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        out, _err = proc.communicate()
    try:
        data = json.loads(out.strip().splitlines()[-1]) if out.strip() else {}
    except Exception:
        data = {}
    return data.get("p50_ms"), data.get("p95_ms"), data.get("p99_ms"), data.get("samples")


def run_gradle_sample(tc, cond, sample_dir, template, args, out_dir):
    cfg = CONDITIONS[cond]
    ws_list = [copy_project(template, sample_dir, i) for i in range(WORKLOADS[args.workload]["projects"])]
    task = ":app:assembleRelease" if args.artifact == "apk" else ":app:bundleRelease"
    tuned_args = ["--parallel", "--max-workers=2", "--build-cache"] if cfg["tuned"] else []
    env = gradle_env(tc, None if args.cache_mode == "warm" else sample_dir / "cold-gradle-home")
    if cfg["tuned"]:
        env["GRADLE_OPTS"] = "-Xmx768m -Dorg.gradle.workers.max=2"

    def command_for(ws):
        return [str(ws / "android/gradlew"), task, "--console=plain", "--no-daemon"] + tuned_args

    started = time.perf_counter()
    probe = start_probe()
    procs = []
    results = []
    samplers = []
    peak_rss = None
    peak_attributable_rss = None
    peak_probe_rss = None
    peak_pids = 0
    cpu_by_pid = {}
    pressure_counts = {}
    pressure_warn = 0
    try:
        if cfg["concurrent"]:
            for ws in ws_list:
                cmd = command_for(ws)
                proc = subprocess.Popen(cmd, cwd=str(ws / "android"), env=env,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                        text=True, start_new_session=True)
                procs.append((proc, cmd))
            roots = [(proc.pid, proc.pid, True) for proc, _cmd in procs]
            sampler = Sampler(procs[0][0].pid, set(), pgid=procs[0][0].pid,
                              include_root=True, roots=roots)
            sampler.add_auxiliary_root(probe.pid, probe=True)
            sampler.start()
            samplers.append(sampler)
            for proc, _cmd in procs:
                out, err = proc.communicate(timeout=300)
                results.append((proc.returncode, out, err))
        else:
            for ws in ws_list:
                cmd = command_for(ws)
                proc = subprocess.Popen(cmd, cwd=str(ws / "android"), env=env,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                        text=True, start_new_session=True)
                sampler = Sampler(proc.pid, set(), pgid=proc.pid, include_root=True)
                sampler.add_auxiliary_root(probe.pid, probe=True)
                sampler.start()
                samplers.append(sampler)
                out, err = proc.communicate(timeout=300)
                results.append((proc.returncode, out, err))
                sampler.stop()
        makespan_ms = round((time.perf_counter() - started) * 1000.0, 3)
    finally:
        for sampler in samplers:
            if sampler.is_alive():
                sampler.stop()
        p50, p95, p99, probe_samples = stop_probe(probe)
        for proc, _cmd in procs:
            if proc.poll() is None:
                proc.kill()
                try:
                    proc.communicate(timeout=2)
                except Exception:
                    pass
    for sampler in samplers:
        if sampler.peak_rss_bytes is not None:
            peak_rss = max(peak_rss or 0, sampler.peak_rss_bytes)
        if sampler.peak_attributable_rss_bytes is not None:
            peak_attributable_rss = max(peak_attributable_rss or 0, sampler.peak_attributable_rss_bytes)
        if sampler.peak_probe_rss_bytes is not None:
            peak_probe_rss = max(peak_probe_rss or 0, sampler.peak_probe_rss_bytes)
        peak_pids = max(peak_pids, sampler.peak_pids)
        pressure_warn += sampler.pressure_warning_seconds
        for key, val in sampler.pressure_counts.items():
            pressure_counts[key] = pressure_counts.get(key, 0) + val
        for pid, cpu in sampler.max_cpu_by_pid.items():
            cpu_by_pid[pid] = max(cpu_by_pid.get(pid, 0.0), cpu)
    if not samplers or any(s.peak_rss_bytes is None for s in samplers):
        peak_rss = None
    if peak_rss is None or any(s.peak_attributable_rss_bytes is None for s in samplers):
        peak_attributable_rss = None
    if not samplers or any(s.peak_probe_rss_bytes is None for s in samplers):
        peak_probe_rss = None
    pressure_observed = bool(samplers) and all(
        s.samples >= 2 and s.pressure_counts and not s.pressure_missing_samples and not s.snapshot_failures
        for s in samplers
    )
    successes = []
    errors = []
    verification_started = time.perf_counter()
    for idx, ws in enumerate(ws_list):
        rc = results[idx][0] if idx < len(results) else 1
        errors_text = results[idx][2] if idx < len(results) else ""
        path = artifact_path(ws, args.artifact)
        ok = rc == 0 and path.is_file()
        if ok:
            ok, reason = verify_artifact(path, args.artifact, tc)
            if not ok:
                errors.append(reason)
        else:
            errors.append("gradle exit %s: %s" % (rc, (errors_text or "")[-500:]))
        successes.append(ok)
    verification_finished = time.perf_counter()
    swap_after = read_swap_used_bytes()
    return {
        "condition": cond,
        "condition_name": cfg["name"],
        "workload": args.workload,
        "project_count": len(ws_list),
        "cache_mode": args.cache_mode,
        "artifact": args.artifact,
        "makespan_ms": makespan_ms,
        "verified_end_to_end_ms": round((verification_finished - started) * 1000.0, 3) if all(successes) else None,
        "verification_phase_ms": round((verification_finished - verification_started) * 1000.0, 3),
        "queue_time_ms": 0.0,
        "peak_managed_memory_bytes": peak_rss,
        "peak_attributable_rss_bytes": peak_attributable_rss,
        "peak_probe_rss_bytes": peak_probe_rss,
        "peak_managed_processes": peak_pids,
        "process_snapshot_count": sum(s.samples for s in samplers),
        "process_snapshot_failures": sum(s.snapshot_failures for s in samplers),
        "pressure_missing_samples": sum(s.pressure_missing_samples for s in samplers),
        "cpu_seconds_observed": round(sum(cpu_by_pid.values()), 3) if cpu_by_pid else None,
        "pressure_warning_duration_ms": round(pressure_warn * 1000.0, 1) if pressure_observed else None,
        "pressure_raw_counts": pressure_counts,
        "responsiveness_p50_ms": p50,
        "responsiveness_p95_ms": p95,
        "responsiveness_p99_ms": p99,
        "responsiveness_probe_samples": probe_samples,
        "swap_used_after_bytes": swap_after,
        "artifact_ok": all(successes),
        "success": all(successes),
        "errors": errors,
    }

def wait_hello(tc, bins, socket, want_blood, timeout=15):
    deadline = time.time() + timeout
    last = ""
    while time.time() < deadline:
        proc = run_cmd([str(bins["client"]), "--socket", str(socket), "hello"], timeout=3)
        if proc and proc.returncode == 0:
            try:
                data = json.loads(proc.stdout)
                policy = data.get("policy", {})
                if (want_blood and policy.get("engine") == "blood-policy" and policy.get("healthy") is True) or (
                    not want_blood and policy.get("engine") == "rust-fallback"
                ):
                    return data
            except Exception:
                pass
        last = proc.stdout if proc else last
        if time.time() >= deadline:
            break
        time.sleep(0.05)
    raise BenchError(7, "coordinator did not become ready: %s" % last[-500:])


def stop_coordinator(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def run_hope_sample(tc, bins, cond, sample_dir, template, args, out_dir):
    cfg = CONDITIONS[cond]
    ws_list = [copy_project(template, sample_dir, i) for i in range(WORKLOADS[args.workload]["projects"])]
    home = sample_dir / "coord-home"
    home.mkdir(parents=True, exist_ok=True)
    # Keep the Unix socket path short: deep out_dir paths exceed macOS/Linux
    # sockaddr_un SUN_LEN even when the state home itself is valid.
    short_idx = sample_dir.name.rsplit("-", 1)[-1]
    tmp_root = Path("/tmp") if Path("/tmp").is_dir() else Path(tempfile.gettempdir())
    socket_dir = tmp_root.resolve() / ("hope-b-%d-%s" % (os.getpid(), short_idx))
    socket_dir.mkdir(mode=0o700, exist_ok=True)
    os.chmod(socket_dir, 0o700)
    socket_path = socket_dir / "s.sock"
    try:
        socket_path.unlink()
    except FileNotFoundError:
        pass
    log_path = out_dir / "work" / "logs" / ("%s-%s.log" % (cond, sample_dir.name))
    log_path.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(bins["coord"]), "--home", str(home), "--socket", str(socket_path),
        "--telemetry-interval-ms", "0", "--idle-grace-ms", "60000",
        "--memory-cap-mb", "3072", "--safety-reserve-mb", "128", "--disk-reserve-mb", "256",
        "--partial-frame-timeout-ms", "1000", "--write-timeout-ms", "2000",
        "--cancel-grace-ms", "1000", "--cancel-kill-wait-ms", "3000",
        "--android-sdk", tc["sdk"], "--jdk-home", tc["jdk"],
        "--apksigner", str(Path(tc["sdk"]) / "build-tools/36.0.0/apksigner"),
        "--jarsigner", str(Path(tc["jdk"]) / "bin/jarsigner"),
    ]
    cmd += ["--gradle-tuning", cfg.get("gradle_tuning", "tuned"),
            "--gradle-max-workers", "2"]
    if cfg["fallback"]:
        pass
    else:
        cmd += ["--policy-worker", str(bins["policy"]), "--policy-timeout-ms", "5000"]
    coord_env = hope_coordinator_env(tc, sample_dir, args.cache_mode)
    with open(log_path, "w") as log_file:
        coord = subprocess.Popen(cmd, cwd=str(ROOT), env=coord_env,
                                 stdout=log_file, stderr=subprocess.STDOUT)
    try:
        wait_hello(tc, bins, socket_path, not cfg["fallback"])
        baseline_snapshot = ps_snapshot()
        if baseline_snapshot is None:
            raise BenchError(4, "could not capture baseline process snapshot")
        startup_tree_rss = process_tree_rss(baseline_snapshot, coord.pid)
        baseline_pids = descendants(baseline_snapshot, coord.pid)
        idle_before = sample_idle_tree(coord.pid)
        env = os.environ.copy()
        env["ANDROID_HOME"] = tc["sdk"]
        env["ANDROID_SDK_ROOT"] = tc["sdk"]
        env["JAVA_HOME"] = tc["jdk"]
        if args.cache_mode == "warm":
            gradle_home = None
        else:
            gradle_home = sample_dir / "cold-gradle-home"
            env["GRADLE_USER_HOME"] = str(gradle_home)
        if cfg.get("profile_warm"):
            # Unmeasured warm-up on a separate copy records a resource profile
            # for the same framework/task/tuning key, so measured sessions are
            # admitted concurrently instead of taking the unknown-demand path.
            warm_ws = copy_project(template, sample_dir, "profile-warm")
            warm_cmd = [
                str(bins["blood_cli"]), "--home", str(home), "--socket", str(socket_path), "build",
                "--apk" if args.artifact == "apk" else "--aab",
                "--workspace", str(warm_ws),
            ]
            warm_proc = subprocess.run(warm_cmd, cwd=str(ROOT), env=env, text=True,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                       timeout=300)
            shutil.rmtree(warm_ws, ignore_errors=True)
            if warm_proc.returncode != 0:
                raise BenchError(4, "profile warm-up failed (%s): %s" % (
                    warm_proc.returncode, (warm_proc.stderr or warm_proc.stdout)[-500:]))
        started = time.perf_counter()
        sampler = Sampler(coord.pid, baseline_pids, include_root=False)
        probe = start_probe()
        sampler.add_auxiliary_root(probe.pid, probe=True)
        sampler.start()
        cli_procs = []
        try:
            for ws in ws_list:
                cli_cmd = [
                    str(bins["blood_cli"]), "--home", str(home), "--socket", str(socket_path), "build",
                    "--apk" if args.artifact == "apk" else "--aab",
                    "--workspace", str(ws),
                ]
                cli_proc = subprocess.Popen(cli_cmd, cwd=str(ROOT), env=env, text=True,
                                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                cli_procs.append(cli_proc)
                sampler.add_auxiliary_root(cli_proc.pid)
            cli_results = []
            for proc in cli_procs:
                out, err = proc.communicate(timeout=300)
                cli_results.append((proc.returncode, out, err))
            makespan_ms = round((time.perf_counter() - started) * 1000.0, 3)
        finally:
            sampler.stop()
            p50, p95, p99, probe_samples = stop_probe(probe)
            for proc in cli_procs:
                if proc.poll() is None:
                    proc.kill()
                    try:
                        proc.communicate(timeout=2)
                    except Exception:
                        pass
        swap_after = read_swap_used_bytes()
        successes = []
        errors = []
        queue_times = []
        verification_started = time.perf_counter()
        for idx, ws in enumerate(ws_list):
            rc, out, err = cli_results[idx]
            ok = rc == 0
            if rc != 0:
                errors.append("hope build exit %s: %s" % (rc, (err or out)[-500:]))
            path = artifact_path(ws, args.artifact)
            if ok and not path.is_file():
                ok = False
                errors.append("artifact missing: %s" % path)
            if ok:
                ok, reason = verify_artifact(path, args.artifact, tc)
                if not ok:
                    errors.append(reason)
            try:
                data = json.loads(out)
                sid = data.get("session", {}).get("id")
                session_created = data.get("session", {}).get("created_at")
                if session_created is not None:
                    for event in data.get("events", []):
                        if event.get("type") == "process.started":
                            queue_times.append(max(0, event.get("created_at", session_created) - session_created))
                            break
            except Exception:
                sid = None
            successes.append(ok)
        verification_finished = time.perf_counter()
        idle_after = sample_idle_tree(coord.pid)
        queue_ms = float(sum(queue_times)) if queue_times else 0.0
        return {
            "condition": cond,
            "condition_name": cfg["name"],
            "workload": args.workload,
            "project_count": len(ws_list),
            "cache_mode": args.cache_mode,
            "artifact": args.artifact,
            "makespan_ms": makespan_ms,
            "verified_end_to_end_ms": round((verification_finished - started) * 1000.0, 3) if all(successes) else None,
            "verification_phase_ms": round((verification_finished - verification_started) * 1000.0, 3),
            "queue_time_ms": queue_ms,
            "peak_managed_memory_bytes": sampler.peak_rss_bytes,
            "peak_attributable_rss_bytes": (
                sampler.peak_attributable_rss_bytes if sampler.peak_rss_bytes is not None else None
            ),
            "hope_startup_tree_rss_bytes": startup_tree_rss,
            "hope_idle_before": idle_before,
            "hope_idle_after": idle_after,
            "hope_peak_coordinator_tree_rss_bytes": sampler.peak_root_tree_rss_bytes,
            "peak_probe_rss_bytes": sampler.peak_probe_rss_bytes,
            "peak_managed_processes": sampler.peak_pids,
            "process_snapshot_count": sampler.samples,
            "process_snapshot_failures": sampler.snapshot_failures,
            "pressure_missing_samples": sampler.pressure_missing_samples,
            "cpu_seconds_observed": cpu_seconds(sampler),
            "pressure_warning_duration_ms": (
                round(sampler.pressure_warning_seconds * 1000.0, 1)
                if sampler.samples >= 2 and sampler.pressure_counts and not sampler.pressure_missing_samples
                and not sampler.snapshot_failures else None
            ),
            "pressure_raw_counts": sampler.pressure_counts,
            "responsiveness_p50_ms": p50,
            "responsiveness_p95_ms": p95,
            "responsiveness_p99_ms": p99,
            "responsiveness_probe_samples": probe_samples,
            "swap_used_after_bytes": swap_after,
            "artifact_ok": all(successes),
            "success": all(successes),
            "errors": errors,
        }
    finally:
        stop_coordinator(coord)
        try:
            socket_path.unlink()
        except FileNotFoundError:
            pass
        shutil.rmtree(socket_dir, ignore_errors=True)
        if args.keep_work:
            pass
        else:
            shutil.rmtree(home, ignore_errors=True)


def build_plan(args):
    conds = BASELINES[args.baseline]
    plan = {
        "tool": "hope-benchmark",
        "version": 1,
        "dry_run": True,
        "baseline": args.baseline,
        "conditions": [{"id": c, "name": CONDITIONS[c]["name"], "kind": CONDITIONS[c]["kind"]} for c in conds],
        "workload": args.workload,
        "project_count": WORKLOADS[args.workload]["projects"],
        "repetitions": args.repetitions,
        "cache_mode": args.cache_mode,
        "artifact": args.artifact,
        "seed": args.seed,
        "order": [
            {"condition": c, "repeat": r}
            for c, r in random.Random(args.seed).sample(
                [(c, r) for c in conds for r in range(args.repetitions)],
                len(conds) * args.repetitions,
            )
        ],
        "conditions_detail": {c: CONDITIONS[c] for c in conds},
        "notes": [
            "Gradle conditions use --no-daemon for attributable process accounting",
            "warm means existing GRADLE_USER_HOME warmed once; cold uses fresh per-sample home",
            "disk I/O and energy are null unless a probe supplies them",
            "B3 uses coordinator without policy worker (rust-fallback); B4 uses Blood worker",
        ],
    }
    return plan


def parse_args(argv):
    parser = argparse.ArgumentParser(description="Hope reproducible benchmark harness")
    parser.add_argument("--baseline", default="optimized-gradle", choices=sorted(BASELINES))
    parser.add_argument("--workload", default="two-warm-rn", choices=sorted(WORKLOADS))
    parser.add_argument("--repetitions", type=int, default=5)
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED)
    parser.add_argument("--cache-mode", choices=["warm", "cold"], default="warm")
    parser.add_argument("--artifact", choices=["apk", "aab"], default="apk")
    parser.add_argument("--out", default=None)
    parser.add_argument("--android-sdk", default=None)
    parser.add_argument("--jdk-home", default=None)
    parser.add_argument("--gradle", default=None)
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--keep-work", action="store_true")
    args = parser.parse_args(argv)
    if args.repetitions < 1:
        parser.error("--repetitions must be >= 1")
    if args.repetitions > 100:
        parser.error("--repetitions must be <= 100")
    if args.cache_mode == "cold" and any(CONDITIONS[c].get("profile_warm") for c in BASELINES[args.baseline]):
        parser.error("cold cache mode is incompatible with Hope profile warm-up; select a baseline without profile warm-up")
    return args


def main(argv=None):
    args = parse_args(argv if argv is not None else sys.argv[1:])
    if args.dry_run:
        print(json.dumps(build_plan(args), indent=2, sort_keys=True))
        return 0
    tc = discover_toolchain(args, require=True)
    bins = None
    if any(CONDITIONS[c]["kind"] == "hope" for c in BASELINES[args.baseline]):
        bins = prepare_binaries(args)
    out_dir = Path(args.out).resolve() if args.out else ROOT / "benchmarks/results" / dt.datetime.now().strftime("run-%Y%m%d-%H%M%S")
    out_dir.mkdir(parents=True, exist_ok=True)
    template, work_root = prepare_template(tc, out_dir, args)
    environment = collect_environment(tc)
    environment.update({
        "seed": args.seed,
        "baseline": args.baseline,
        "workload": args.workload,
        "repetitions": args.repetitions,
        "cache_mode": args.cache_mode,
        "artifact": args.artifact,
        "pinned_fixture": "fixtures/real-toolchain/rn-expo-app@HEAD",
        "harness_version": 3,
        "gradle_tuned_args": ["--parallel", "--max-workers=2", "--build-cache"],
        "gradle_tuned_env": {"GRADLE_OPTS": "-Xmx768m -Dorg.gradle.workers.max=2"},
        "hope_admission_memory_cap_mb": 3072,
        "hope_profile_warmup": "B3P/B4P run one unmeasured tuned build per sample on a separate copy to learn the resource profile before timed sessions",
        "condition_config": CONDITIONS,
        "agp": "8.12.0",
        "kotlin_gradle_plugin": "2.2.21",
        "gradle_wrapper": "8.14",
        "memory_accounting": "legacy build-tree RSS and candidate attributable RSS; sampling interval 100ms plus ps overhead; see benchmarks/README.md for exclusions",
        "pressure_definition": "monotonic elapsed time between valid kernel pressure readings whose starting level is >= 2; null if incomplete",
        "responsiveness_definition": "p50/p95/p99 scheduling lateness of 20ms sleep probe on same machine; not UI latency",
        "unsupported_metrics": ["disk_io_bytes", "energy_joules"],
    })
    (out_dir / "environment.json").write_text(json.dumps(environment, indent=2, sort_keys=True) + "\n")
    plan = build_plan(args)
    order = [(item["condition"], item["repeat"]) for item in plan["order"]]
    raw_path = out_dir / "raw.jsonl"
    samples = []
    failures = 0
    # Warm the Gradle cache once per run (not measured) for warm mode.
    if args.cache_mode == "warm":
        warm_ws = copy_project(template, work_root, 0)
        warm_cmd = [str(warm_ws / "android/gradlew"), ":app:assembleRelease" if args.artifact == "apk" else ":app:bundleRelease",
                    "--console=plain", "--no-daemon", "--parallel", "--max-workers=2", "--build-cache"]
        env = gradle_env(tc, None)
        env["GRADLE_OPTS"] = "-Xmx768m -Dorg.gradle.workers.max=2"
        warm = run_cmd(warm_cmd, cwd=str(warm_ws / "android"), env=env, timeout=300)
        if not warm or warm.returncode != 0:
            detail = (warm.stderr or warm.stdout)[-1200:] if warm else "gradle unavailable"
            raise BenchError(3, "warm-up Gradle build failed: %s" % detail)
        shutil.rmtree(warm_ws, ignore_errors=True)
    with open(raw_path, "w") as raw_file:
        for order_idx, (cond, rep) in enumerate(order):
            sample_dir = work_root / ("%s-%s-r%d-%03d" % (cond, args.workload, rep, order_idx))
            sample_dir.mkdir(parents=True, exist_ok=True)
            print("==> sample %d/%d %s %s rep=%d" % (order_idx + 1, len(order), cond, CONDITIONS[cond]["name"], rep), file=sys.stderr)
            swap_before = read_swap_used_bytes()
            sample_started_at = now_iso()
            try:
                if CONDITIONS[cond]["kind"] == "gradle":
                    sample = run_gradle_sample(tc, cond, sample_dir, template, args, out_dir)
                else:
                    sample = run_hope_sample(tc, bins, cond, sample_dir, template, args, out_dir)
            except Exception as exc:
                sample = {
                    "condition": cond, "condition_name": CONDITIONS[cond]["name"], "workload": args.workload,
                    "project_count": WORKLOADS[args.workload]["projects"], "cache_mode": args.cache_mode,
                    "artifact": args.artifact, "makespan_ms": None, "queue_time_ms": None,
                    "peak_managed_memory_bytes": None, "cpu_seconds_observed": None,
                    "pressure_warning_duration_ms": None, "responsiveness_p95_ms": None,
                    "swap_used_after_bytes": None, "artifact_ok": False, "success": False,
                    "errors": [type(exc).__name__ + ": " + str(exc)],
                }
            sample["sample_id"] = "%s-%s-r%d-%03d" % (cond, args.workload, rep, order_idx)
            sample["condition_config"] = CONDITIONS[cond]
            sample["repeat"] = rep
            sample["order_index"] = order_idx
            sample["seed"] = args.seed
            sample["started_at"] = sample_started_at
            sample["swap_used_before_bytes"] = swap_before
            if swap_before is not None and sample.get("swap_used_after_bytes") is not None:
                sample["swap_delta_bytes"] = sample["swap_used_after_bytes"] - swap_before
            else:
                sample["swap_delta_bytes"] = None
            sample["disk_io_bytes"] = None
            sample["energy_joules"] = None
            raw_file.write(json.dumps(sample, sort_keys=True) + "\n")
            raw_file.flush()
            samples.append(sample)
            if not sample["success"]:
                failures += 1
            if not args.keep_work:
                shutil.rmtree(sample_dir, ignore_errors=True)
    summary = {
        "tool": "hope-benchmark",
        "version": 1,
        "created_at": now_iso(),
        "baseline": args.baseline,
        "workload": args.workload,
        "repetitions": args.repetitions,
        "seed": args.seed,
        "cache_mode": args.cache_mode,
        "artifact": args.artifact,
        "raw_file": str(raw_path.relative_to(ROOT)) if str(raw_path).startswith(str(ROOT)) else str(raw_path),
        "environment_file": "environment.json",
        "conditions": summarize(samples),
        "failed_samples": failures,
        "success": failures == 0,
    }
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    print(json.dumps(summary, sort_keys=True))
    return 0 if failures == 0 else 4


if __name__ == "__main__":
    try:
        sys.exit(main())
    except BenchError as exc:
        print("hope-benchmark: %s" % exc.message, file=sys.stderr)
        sys.exit(exc.code)
    except KeyboardInterrupt:
        print("hope-benchmark: interrupted", file=sys.stderr)
        sys.exit(130)
