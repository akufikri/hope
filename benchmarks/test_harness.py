#!/usr/bin/env python3
import importlib.util
import io
import json
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("hope_harness", HERE / "harness.py")
harness = importlib.util.module_from_spec(spec)
spec.loader.exec_module(harness)


class HarnessTest(unittest.TestCase):
    def test_parse_swap_and_ps_time(self):
        self.assertEqual(harness.parse_bytes("total = 3072.00M  used = 1435.50M  free = 1.00G"), 1435 * 1024 * 1024 + 512 * 1024)
        self.assertEqual(harness.parse_ps_time("01:02.50"), 62.5)
        self.assertEqual(harness.parse_ps_time("1:02:03.5"), 3723.5)

    def test_plan_is_deterministic_and_randomized(self):
        class Args:
            baseline = "optimized-gradle"
            workload = "two-warm-rn"
            repetitions = 2
            seed = 7
            cache_mode = "warm"
            artifact = "apk"
        p1 = harness.build_plan(Args())
        p2 = harness.build_plan(Args())
        self.assertEqual(p1["order"], p2["order"])
        self.assertEqual(len(p1["order"]), 10)
        self.assertEqual({x["condition"] for x in p1["order"]}, {"B0", "B1", "B2", "B3", "B4"})
        self.assertNotEqual([x["condition"] for x in p1["order"]], ["B0"] * 2 + ["B1"] * 2 + ["B2"] * 2 + ["B3"] * 2 + ["B4"] * 2)

    def test_tuned_parity_baseline_and_profile_config(self):
        class Args:
            baseline = "tuned-parity"
            workload = "two-warm-rn"
            repetitions = 2
            seed = 7
            cache_mode = "warm"
            artifact = "apk"
        plan = harness.build_plan(Args())
        self.assertEqual([c["id"] for c in plan["conditions"]], ["B0", "B1", "B2", "B3P", "B4P"])
        self.assertEqual(plan["conditions_detail"]["B3P"]["gradle_tuning"], "tuned")
        self.assertTrue(plan["conditions_detail"]["B3P"]["profile_warm"])
        self.assertEqual(harness.CONDITIONS["B3"]["gradle_tuning"], "off")
        self.assertFalse(harness.CONDITIONS["B3"]["profile_warm"])
        self.assertEqual(harness.CONDITIONS["B4P"]["fallback"], False)
        self.assertEqual(harness.CONDITIONS["B4P"]["gradle_tuning"], "tuned")

    def test_summary_reports_medians_ranges_failures(self):
        rows = [
            {"condition": "B1", "condition_name": "tuned-concurrent", "makespan_ms": 100, "success": True,
             "verified_end_to_end_ms": 150, "verification_phase_ms": 20,
             "artifact_ok": True, "peak_managed_memory_bytes": 10, "swap_delta_bytes": 0,
             "pressure_warning_duration_ms": 0, "responsiveness_p95_ms": 1, "cpu_seconds_observed": 2, "queue_time_ms": 0},
            {"condition": "B1", "condition_name": "tuned-concurrent", "makespan_ms": 300, "success": False,
             "artifact_ok": False, "peak_managed_memory_bytes": 30, "swap_delta_bytes": None,
             "pressure_warning_duration_ms": 100, "responsiveness_p95_ms": 5, "cpu_seconds_observed": 4, "queue_time_ms": 10},
        ]
        out = harness.summarize(rows)
        b1 = out["B1"]
        self.assertEqual(b1["runs"], 2)
        self.assertEqual(b1["failed_runs"], 1)
        self.assertEqual(b1["failure_rate"], 0.5)
        self.assertEqual(b1["makespan_ms"]["median"], 200)
        self.assertEqual(b1["makespan_ms"]["min"], 100)
        self.assertEqual(b1["makespan_ms"]["max"], 300)
        self.assertEqual(b1["verified_end_to_end_ms"]["median"], 150)
        self.assertEqual(b1["verification_phase_ms"]["count"], 1)
        self.assertEqual(b1["swap_delta_bytes"]["count"], 1)

    def test_cold_mode_rejects_profile_warmup_contamination(self):
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as failure:
            harness.parse_args(["--baseline", "tuned-parity", "--cache-mode", "cold"])
        self.assertEqual(failure.exception.code, 2)
        args = harness.parse_args(["--baseline", "blood-rust", "--cache-mode", "cold"])
        self.assertEqual(args.cache_mode, "cold")

    def test_coordinator_environment_uses_same_cold_gradle_home(self):
        tc = {"sdk": "/sdk", "jdk": "/jdk"}
        sample_dir = Path("/sample")
        with patch.dict(harness.os.environ, {
            "GRADLE_USER_HOME": "/user-gradle",
            "GRADLE_OPTS": "-Xmx3g",
            "HOPE_GRADLE_OPTS": "-Xmx4g",
        }):
            cold = harness.hope_coordinator_env(tc, sample_dir, "cold")
            warm = harness.hope_coordinator_env(tc, sample_dir, "warm")
        self.assertEqual(cold["GRADLE_USER_HOME"], "/sample/cold-gradle-home")
        self.assertEqual(warm["GRADLE_USER_HOME"], "/user-gradle")
        self.assertNotIn("GRADLE_OPTS", cold)
        self.assertNotIn("HOPE_GRADLE_OPTS", cold)
        self.assertEqual(cold["ANDROID_HOME"], "/sdk")
        self.assertEqual(cold["JAVA_HOME"], "/jdk")

    def test_gradle_verified_timing_requires_successful_verification(self):
        args = SimpleNamespace(workload="single-warm-rn", artifact="apk", cache_mode="warm")
        toolchain = {"sdk": "/sdk", "jdk": "/jdk"}
        for verified, missing_pressure, failed_snapshots in (
            (True, 0, 0), (False, 0, 0), (True, 1, 0), (True, 0, 1)
        ):
            with self.subTest(verified=verified, missing_pressure=missing_pressure, failed_snapshots=failed_snapshots):
                proc = MagicMock(pid=42, returncode=0)
                proc.communicate.return_value = ("", "")
                proc.poll.return_value = 0
                sampler = MagicMock(
                    peak_rss_bytes=4096, peak_attributable_rss_bytes=8192,
                    peak_probe_rss_bytes=1024, peak_pids=1, pressure_warning_samples=0,
                    pressure_warning_seconds=0.0, pressure_counts={"1": 2},
                    max_cpu_by_pid={}, samples=2,
                    pressure_missing_samples=missing_pressure, snapshot_failures=failed_snapshots,
                )
                sampler.is_alive.return_value = False
                artifact = MagicMock()
                artifact.is_file.return_value = True
                with patch.object(harness, "copy_project", return_value=Path("/workspace")), \
                     patch.object(harness, "artifact_path", return_value=artifact), \
                     patch.object(harness, "verify_artifact", return_value=(verified, None if verified else "invalid")), \
                     patch.object(harness, "start_probe", return_value=SimpleNamespace(pid=99)), \
                     patch.object(harness, "stop_probe", return_value=(0.5, 1.0, 2.0, 10)), \
                     patch.object(harness, "Sampler", return_value=sampler), \
                     patch.object(harness.subprocess, "Popen", return_value=proc), \
                     patch.object(harness, "read_swap_used_bytes", return_value=None), \
                     patch.object(harness.time, "perf_counter", side_effect=[10.0, 12.0, 12.5, 13.0]):
                    result = harness.run_gradle_sample(toolchain, "B0", Path("/sample"), Path("/template"), args, Path("/out"))
                self.assertEqual(result["makespan_ms"], 2000.0)
                self.assertEqual(result["verification_phase_ms"], 500.0)
                self.assertEqual(result["verified_end_to_end_ms"], 3000.0 if verified else None)
                self.assertEqual(result["process_snapshot_failures"], failed_snapshots)
                self.assertEqual(result["peak_attributable_rss_bytes"], 8192)
                self.assertEqual(result["peak_probe_rss_bytes"], 1024)
                self.assertEqual(result["responsiveness_p50_ms"], 0.5)
                self.assertEqual(result["responsiveness_p95_ms"], 1.0)
                self.assertEqual(result["responsiveness_p99_ms"], 2.0)
                expected_pressure = None if missing_pressure or failed_snapshots else 0.0
                self.assertEqual(result["pressure_warning_duration_ms"], expected_pressure)

    def test_artifact_paths(self):
        self.assertTrue(str(harness.artifact_path(Path("/w"), "apk")).endswith("app/build/outputs/apk/release/app-release.apk"))
        self.assertTrue(str(harness.artifact_path(Path("/w"), "aab")).endswith("app/build/outputs/bundle/release/app-release.aab"))

    def test_startup_rss_includes_only_coordinator_tree(self):
        snapshot = [
            {"pid": 42, "ppid": 1, "rss": 4096},
            {"pid": 43, "ppid": 42, "rss": 2048},
            {"pid": 44, "ppid": 1, "rss": 8192},
        ]
        self.assertEqual(harness.process_tree_rss(snapshot, 42), 6144)
        self.assertIsNone(harness.process_tree_rss(snapshot, 99))

    def test_idle_tree_window_and_missing_observations(self):
        snapshots = [
            [{"pid": 42, "ppid": 1, "rss": 100}, {"pid": 43, "ppid": 42, "rss": 50}],
            [{"pid": 42, "ppid": 1, "rss": 200}],
            [{"pid": 42, "ppid": 1, "rss": 300}, {"pid": 43, "ppid": 42, "rss": 25}],
        ]
        with patch.object(harness, "ps_snapshot", side_effect=snapshots), \
             patch.object(harness.time, "sleep") as sleep:
            result = harness.sample_idle_tree(42, count=3, interval=0.1)
        self.assertEqual(result["rss_median_bytes"], 200)
        self.assertEqual(result["rss_peak_bytes"], 325)
        self.assertEqual(result["process_count_min"], 1)
        self.assertEqual(result["process_count_max"], 2)
        self.assertEqual(sleep.call_count, 2)
        with patch.object(harness, "ps_snapshot", side_effect=[snapshots[0], None]), \
             patch.object(harness.time, "sleep"):
            self.assertIsNone(harness.sample_idle_tree(42, count=3, interval=0.1))
        with patch.object(harness, "ps_snapshot", return_value=[]):
            self.assertIsNone(harness.sample_idle_tree(42, count=1, interval=0))

    def test_sampler_keeps_missing_process_measurement_unknown(self):
        sampler = harness.Sampler(42, set())
        with patch.object(harness, "ps_snapshot", return_value=None):
            sampler.start()
            sampler.stop()
        self.assertIsNone(sampler.peak_rss_bytes)

    def test_pressure_duration_uses_elapsed_time_not_nominal_interval(self):
        sampler = harness.Sampler(42, set())
        sampler.stop_event = MagicMock()
        sampler.stop_event.is_set.side_effect = [False, False, True]
        sampler.read_pressure = MagicMock(side_effect=[2, 1])
        snapshot = [{"pid": 42, "ppid": 1, "pgid": 42, "rss": 4096, "cpu": 0.1}]
        with patch.object(harness, "ps_snapshot", return_value=snapshot), \
             patch.object(harness.time, "monotonic", side_effect=[10.0, 10.3]):
            sampler.run()
        self.assertAlmostEqual(sampler.pressure_warning_seconds, 0.3)

    def test_sampler_reports_coordinator_tree_separately(self):
        sampler = harness.Sampler(42, {43}, include_root=False)
        snapshot = [
            {"pid": 42, "ppid": 1, "pgid": 42, "rss": 4096, "cpu": 0.1},
            {"pid": 43, "ppid": 42, "pgid": 42, "rss": 2048, "cpu": 0.1},
            {"pid": 44, "ppid": 42, "pgid": 44, "rss": 8192, "cpu": 0.1},
            {"pid": 45, "ppid": 1, "pgid": 45, "rss": 1024, "cpu": 0.1},
        ]
        sampler.add_auxiliary_root(43)
        sampler.add_auxiliary_root(45, probe=True)
        with patch.object(harness, "ps_snapshot", return_value=snapshot):
            sampler.start()
            sampler.stop()
        self.assertEqual(sampler.peak_rss_bytes, 8192)
        self.assertEqual(sampler.peak_root_tree_rss_bytes, 14336)
        self.assertEqual(sampler.peak_attributable_rss_bytes, 15360)
        self.assertEqual(sampler.peak_probe_rss_bytes, 1024)

    def test_sampler_records_observed_process_rss(self):
        sampler = harness.Sampler(42, set())
        snapshot = [{"pid": 42, "ppid": 1, "pgid": 42, "rss": 4096, "cpu": 0.1}]
        with patch.object(harness, "ps_snapshot", return_value=snapshot):
            sampler.start()
            sampler.stop()
        self.assertEqual(sampler.peak_rss_bytes, 4096)


if __name__ == "__main__":
    unittest.main()
