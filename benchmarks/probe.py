#!/usr/bin/env python3
"""Lightweight responsiveness probe used by benchmarks/harness.py.

Sleeps for a fixed interval in a loop and records scheduling lateness. The
lateness is `elapsed - interval` clamped to zero; it is not a UI frame metric.
Writes one JSON summary object to stdout when stopped with SIGTERM/SIGINT.
"""
import argparse
import json
import signal
import sys
import time


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    idx = max(0, min(len(ordered) - 1, int((len(ordered) * fraction + 0.999999) - 1)))
    return ordered[idx]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--interval-ms", type=float, default=20.0)
    args = parser.parse_args()
    interval = max(1.0, args.interval_ms) / 1000.0
    stop = {"value": False}

    def handle(_signum, _frame):
        stop["value"] = True

    signal.signal(signal.SIGTERM, handle)
    signal.signal(signal.SIGINT, handle)
    samples_ms = []
    start = time.perf_counter()
    while not stop["value"]:
        before = time.perf_counter()
        time.sleep(interval)
        elapsed = time.perf_counter() - before
        samples_ms.append(max(0.0, (elapsed - interval) * 1000.0))
    duration_ms = (time.perf_counter() - start) * 1000.0
    print(
        json.dumps(
            {
                "interval_ms": interval * 1000.0,
                "samples": len(samples_ms),
                "duration_ms": round(duration_ms, 3),
                "p50_ms": round(percentile(samples_ms, 0.50), 3) if samples_ms else None,
                "p95_ms": round(percentile(samples_ms, 0.95), 3) if samples_ms else None,
                "p99_ms": round(percentile(samples_ms, 0.99), 3) if samples_ms else None,
                "max_ms": round(max(samples_ms), 3) if samples_ms else None,
            },
            separators=(",", ":"),
        )
    )


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        sys.exit(1)
