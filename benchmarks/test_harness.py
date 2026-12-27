#!/usr/bin/env python3
import importlib.util
import json
import unittest
from pathlib import Path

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
        self.assertEqual(b1["swap_delta_bytes"]["count"], 1)

    def test_artifact_paths(self):
        self.assertTrue(str(harness.artifact_path(Path("/w"), "apk")).endswith("app/build/outputs/apk/release/app-release.apk"))
        self.assertTrue(str(harness.artifact_path(Path("/w"), "aab")).endswith("app/build/outputs/bundle/release/app-release.aab"))


if __name__ == "__main__":
    unittest.main()
