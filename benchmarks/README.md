# Hope reproducible benchmark harness (H02/H13)

Run from the repository root. Requires macOS (Apple Silicon measurements), a
real Android SDK (`platforms/android-36`, `build-tools/36.0.0`), JDK 17+, Gradle
8.14, Rust/Cargo, and Blood 0.0.23. The harness builds the real Kotlin/Android
Gradle fixture; it never uses fake toolchains and never deletes user caches.

```sh
# Plan only (no SDK/Gradle needed):
./core/blood/cli/hope benchmark --dry-run --baseline optimized-gradle

# Full H13.1 tuned-parity run, 5 repetitions, two RN/Expo-style fixture projects:
./core/blood/cli/hope benchmark --baseline tuned-parity \
  --workload two-warm-rn --repetitions 5 \
  --out benchmarks/results/2026-12-27-h13.1-tuned-parity
```

Direct harness invocation accepts explicit toolchain paths and `--skip-build`:

```sh
python3 benchmarks/harness.py --baseline tuned-parity \
  --workload two-warm-rn --repetitions 5 --cache-mode warm \
  --artifact apk --out benchmarks/results/2026-12-27-h13.1-tuned-parity \
  --android-sdk "$HOME/android-sdk" --jdk-home "$JAVA_HOME" --skip-build
```

For environments without Gradle/Android SDK, the harness unit tests and CLI
dry-run are covered by `tests/e2e_benchmark.sh`.

## Conditions

| ID | Condition | What runs |
|---|---|---|
| B0 | default-gradle | direct `gradlew :app:assembleRelease`, default options, projects sequential |
| B1 | tuned-concurrent | tuned Gradle (`--parallel --max-workers=2 --build-cache`, launcher `GRADLE_OPTS=-Xmx768m`), projects concurrent |
| B2 | tuned-sequential | same tuned Gradle options, projects sequential |
| B3 | rust-only | Legacy Hope coordinator with policy worker disabled and `--gradle-tuning off` |
| B4 | blood-rust | Legacy Hope coordinator with Blood policy worker and `--gradle-tuning off` |
| B3P | rust-only-tuned | H13.1 parity: Rust fallback + tuned Gradle + warmed resource profile + concurrent submissions |
| B4P | blood-rust-tuned | H13.1 parity: Blood policy + tuned Gradle + warmed resource profile + concurrent submissions |

All Gradle invocations include `--no-daemon` so build JVMs are attributable to
the sample and no Gradle daemon outlives a run. This is a deliberate accounting
choice; B0 is "default Gradle" modulo that isolation flag. B1 passes
`-Xmx768m` in `GRADLE_OPTS` to the launcher; this does not establish the build
daemon or worker heap. A local Gradle 8.14/JDK 17 fixture run used a separate
single-use build daemon with `-Xmx512m`, as shown by `--info`. Effective JVM
arguments must be captured per run; no JVM heap is a hard total RSS limit.

## Workloads and cache conditions

- `single-warm-rn`: one copy of `fixtures/real-toolchain/rn-expo-app`.
- `two-warm-rn`: two isolated copies (M1 concurrency/pressure workload).
- `warm`: uses the existing `GRADLE_USER_HOME` (or `~/.gradle`) and runs one
  unmeasured tuned warm-up build with `--build-cache`, so B1/B2/B3P/B4P start
  from the same warm build-cache state; each sample gets fresh workspace/build
  outputs. B3P/B4P also run one unmeasured profile warm-up per sample on a
  separate copy so measured sessions use the learned resource estimate.
- Hope admission in the harness uses a 3072 MiB cap and 128 MiB safety reserve;
  B3/B4 legacy conditions remain available for historical comparison. Direct
  B1 samples aggregate all concurrent process trees in one Sampler.
- `cold`: each sample gets a fresh `GRADLE_USER_HOME`; the same path is set
  on the Hope coordinator that launches Gradle, not only on its CLI clients.
  Dependencies/wrapper must be available from network or an external cache.
  Never deletes user caches. Baselines containing profile warm-up (`tuned-parity`
  and `all`) reject cold mode because that warm-up would contaminate the cold
  cache before the measured build.
- `--artifact apk|aab` selects `assembleRelease` or `bundleRelease` and the
  matching verifier (`apksigner` or `jarsigner`).

Fixtures are pinned to the repository `HEAD` at capture time. AGP 8.12.0,
Kotlin plugin 2.2.21, Gradle wrapper 8.14 and Android SDK 36 are fixed in the
fixture/protocol. Gradle wrapper generation uses the installed Gradle binary.

## Synthetic IPC probe

With a running local coordinator, measure `hello` round trips at several request
sizes without running a build:

```sh
python3 benchmarks/ipc_probe.py --socket "$HOME/.hope/run/coordinator.sock" --count 100 --payload-bytes 0
python3 benchmarks/ipc_probe.py --socket "$HOME/.hope/run/coordinator.sock" --count 100 --payload-bytes 1024
python3 benchmarks/ipc_probe.py --socket "$HOME/.hope/run/coordinator.sock" --count 100 --payload-bytes 16384
```

The output separates client JSON encode/decode from the socket round trip and
reports p50/p95/p99 and payload sizes. Each run uses one persistent connection.
The synthetic `hello` method does not exercise policy or build execution and
cannot establish critical-path IPC overhead or the 1% gate. The probe returns
`critical_path_overhead_percent: null` rather than inferring that value.

## Measurements and accounting

- **Makespan**: wall time from launching the sample's builds until all builds
  have completed. Queue time is the sum of per-session wait from creation to
  `process.started` for Hope conditions; 0 for direct Gradle.
- **Verified end-to-end**: `verified_end_to_end_ms` runs from sample start to
  the end of all artifact verification, or is `null` if any artifact fails.
  `verification_phase_ms` measures the harness verification loop, including
  its bookkeeping; the existing `makespan_ms` remains the historical metric.
  Hope may already verify artifacts internally before its CLI exits.
- **Peak managed memory**: 100 ms sampling of `ps` RSS summed over the build
  process tree. Direct Gradle includes the wrapper/JVM process group and
  descendants. Hope conditions exclude the coordinator, policy worker and
  probe; only build processes are summed. `disk_io_bytes` and `energy_joules`
  are written as `null` (not measured, not fabricated); a future probe can add
  them. `cpu_seconds_observed` is the max observed CPU time per sampled PID.
  A sample with no observed build process is reported as `null`, not zero.
  Intermittent polling failures can still underestimate an observed peak;
  `process_snapshot_count` and `process_snapshot_failures` expose coverage.
- **Candidate attributable RSS**: `peak_attributable_rss_bytes` takes the peak
  of simultaneous RSS sums across the sampled build process trees and the probe;
  Hope samples also include the coordinator, policy worker and observed CLI
  trees. PIDs are deduplicated within each snapshot. Detached or reparented
  processes, PID reuse, missed short-lived processes, and shared-page double
  counting remain unresolved, so this is not yet a release-gate metric.
- **Probe RSS**: `peak_probe_rss_bytes` is the sampled peak of the probe and
  observed descendants. It is included in candidate attributable RSS in every
  condition; subtracting independent peaks does not yield a simultaneous peak.
- **Hope startup tree RSS**: `hope_startup_tree_rss_bytes` is one `ps` snapshot
  of the coordinator and its descendants after the readiness check, before
  profile warm-up. It is not a sustained idle measurement and does not prove
  the idle-memory gate; summed RSS can count shared pages more than once.
- **Coordinator idle windows**: `hope_idle_before` and `hope_idle_after` each
  contain 11 coordinator-tree snapshots at 100 ms intervals before profile
  warm-up and after artifact verification, respectively. They report median
  and peak RSS and the observed process-count range, or `null` if any snapshot
  is unavailable. These are approximately one-second windows, exclude CLI and
  detached processes, and do not establish idle shutdown or the release gate.
- **Hope coordinator-tree peak RSS**: `hope_peak_coordinator_tree_rss_bytes`
  is the maximum simultaneous RSS sum of the coordinator and its descendants
  during the build. It includes the policy worker and observed build children,
  but excludes the CLI clients, probe and detached processes. It is not a
  complete Hope footprint and must not be added to build-tree peak RSS.
- **System pressure**: macOS `kern.memorystatus_vm_pressure_level` is polled
  after each process snapshot. Duration estimates elapsed monotonic time between
  readings whose starting level is >= 2; the final unobserved interval is not
  included. This differs from older sample-count-based results. Duration is
  `null` if fewer than two readings or any readings or process snapshots are
  missing; `pressure_missing_samples` reports unavailable pressure readings.
- **Swap delta**: `sysctl -n vm.swapusage` used bytes before/after a sample
  (may include unrelated system activity; raw values are kept).
- **Responsiveness**: separate `benchmarks/probe.py` process sleeps 20 ms and
  reports p50, p95 and p99 scheduling lateness (`elapsed - 20ms`), not an app
  frame metric. No idle-jitter calibration is performed.
- **Artifact correctness**: build exit code 0, artifact exists (>10 KB), and
  `apksigner verify --verbose` / `jarsigner -verify -strict` accepts it.

Environment metadata (`environment.json`) records machine/OS/RAM, power and
thermal command outputs, toolchain versions, git HEAD/dirty status, process
count and top process names (home paths redacted). The harness records the
shuffled run order from `--seed` (default `20261227`) and writes one JSONL row
per sample to `raw.jsonl`; `summary.json` contains per-condition count, median,
min and max, failures and artifact-correct rate.

Unsupported inputs (unknown baseline/workload, zero repetitions, missing
toolchain) fail explicitly with exit 2 (usage) or 3 (environment). Build or
artifact failures are recorded in raw data and return exit 4; results are never
fabricated for unmeasured conditions.
