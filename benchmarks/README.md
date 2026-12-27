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
| B1 | tuned-concurrent | tuned Gradle (`--parallel --max-workers=2 --build-cache`, JVM `-Xmx768m`), projects concurrent |
| B2 | tuned-sequential | same tuned Gradle options, projects sequential |
| B3 | rust-only | Legacy Hope coordinator with policy worker disabled and `--gradle-tuning off` |
| B4 | blood-rust | Legacy Hope coordinator with Blood policy worker and `--gradle-tuning off` |
| B3P | rust-only-tuned | H13.1 parity: Rust fallback + tuned Gradle + warmed resource profile + concurrent submissions |
| B4P | blood-rust-tuned | H13.1 parity: Blood policy + tuned Gradle + warmed resource profile + concurrent submissions |

All Gradle invocations include `--no-daemon` so build JVMs are attributable to
the sample and no Gradle daemon outlives a run. This is a deliberate accounting
choice; B0 is "default Gradle" modulo that isolation flag. B1's JVM heap cap
is 768 MiB, not a hard total RSS limit.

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
- `cold`: each sample gets a fresh `GRADLE_USER_HOME`; dependencies/wrapper must
  be available from network or an external cache. Never deletes user caches.
- `--artifact apk|aab` selects `assembleRelease` or `bundleRelease` and the
  matching verifier (`apksigner` or `jarsigner`).

Fixtures are pinned to the repository `HEAD` at capture time. AGP 8.12.0,
Kotlin plugin 2.2.21, Gradle wrapper 8.14 and Android SDK 36 are fixed in the
fixture/protocol. Gradle wrapper generation uses the installed Gradle binary.

## Measurements and accounting

- **Makespan**: wall time from launching the sample's builds until all builds
  have completed. Queue time is the sum of per-session wait from creation to
  `process.started` for Hope conditions; 0 for direct Gradle.
- **Peak managed memory**: 100 ms sampling of `ps` RSS summed over the build
  process tree. Direct Gradle includes the wrapper/JVM process group and
  descendants. Hope conditions exclude the coordinator, policy worker and
  probe; only build processes are summed. `disk_io_bytes` and `energy_joules`
  are written as `null` (not measured, not fabricated); a future probe can add
  them. `cpu_seconds_observed` is the max observed CPU time per sampled PID.
- **System pressure**: macOS `kern.memorystatus_vm_pressure_level` sampled every
  100 ms; duration counts samples with raw level >= 2. Non-macOS is null.
- **Swap delta**: `sysctl -n vm.swapusage` used bytes before/after a sample
  (may include unrelated system activity; raw values are kept).
- **Responsiveness**: separate `benchmarks/probe.py` process sleeps 20 ms and
  reports p95 scheduling lateness (`elapsed - 20ms`), not an app frame metric.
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
