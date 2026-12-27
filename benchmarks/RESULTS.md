# H13 comparative benchmark results (2026-12-27)

Measured revision: base `309b83d87b4d336e55345ce12e329db31c4933f6` + this directory's `benchmarks/harness.py` short-socket fix (working tree recorded in `environment.json`). Raw data is committed alongside this report; no numbers are tuned post hoc.

## Environment and protocol

- Host: MacBookAir10,1 (Apple M1, 8 logical cores, 8 GiB RAM), ProductName:  macOS ProductVersion:  27.2.1 BuildVersion:  26B131
- Power/thermal at capture: Now drawing from 'Battery Power'; thermal: Note: No thermal warning level has been recorded
- Toolchain: Android SDK `$HOME/android-sdk`, build-tools 36.0.0, platforms/android-36, JDK 17.0.14 Zulu, Gradle 8.14, AGP 8.12.0, Kotlin 2.2.21, Blood `blood 0.0.23 (#d1b78d0b, store vintage #ce5d0f30)`
- Workload: `two-warm-rn` (two isolated copies of `fixtures/real-toolchain/rn-expo-app`), `warm`, artifact `apk`, 5 repetitions per condition, seed `20261227`; randomized condition order.
- Accounting: 100 ms process-tree RSS sampling; direct Gradle includes wrapper/JVM tree; Hope conditions exclude coordinator/policy worker/probe. `disk_io_bytes` and `energy_joules` are `null` (not measured).

Reproduce (from repository root, after building binaries):

```sh
JAVA_HOME=/Library/Java/JavaVirtualMachines/zulu-17.jdk/Contents/Home \
ANDROID_HOME="$HOME/android-sdk" ANDROID_SDK_ROOT="$HOME/android-sdk" \
python3 benchmarks/harness.py --baseline optimized-gradle --workload two-warm-rn \
  --repetitions 5 --cache-mode warm --artifact apk --seed 20261227 \
  --out benchmarks/results/2026-12-27-apple-silicon \
  --android-sdk "$HOME/android-sdk" --jdk-home "$JAVA_HOME" \
  --gradle /opt/homebrew/bin/gradle --skip-build
```

Raw files: [`raw.jsonl`](results/2026-12-27-apple-silicon/raw.jsonl), [`summary.json`](results/2026-12-27-apple-silicon/summary.json), [`environment.json`](results/2026-12-27-apple-silicon/environment.json).

## Results

| Condition | Runs | Makespan median | Makespan range | Peak managed RSS median | RSS range | Responsiveness p95 median | p95 range | Swap delta median | Pressure warn median | Artifact correct |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| B0 default-gradle | 5 | 29141.7 ms | 27692.6 ms–30603.2 ms | 1123.4 MiB | 1088.2 MiB–1198.0 MiB | 10.044 ms | 5.044–10.049 ms | 0.0 MiB | 22700 ms | 100% |
| B1 tuned-concurrent | 5 | 13018.4 ms | 11865.2 ms–13849.0 ms | 608.7 MiB | 533.8 MiB–685.1 MiB | 5.181 ms | 5.088–10.085 ms | 0.0 MiB | 10000 ms | 100% |
| B2 tuned-sequential | 5 | 17764.8 ms | 17711.4 ms–20575.5 ms | 763.5 MiB | 712.4 MiB–769.1 MiB | 10.042 ms | 5.049–10.043 ms | 0.0 MiB | 14000 ms | 100% |
| B3 rust-only | 5 | 30994.4 ms | 28398.6 ms–35051.3 ms | 1172.5 MiB | 923.6 MiB–1213.4 MiB | 5.059 ms | 5.047–10.044 ms | 0.0 MiB | 24800 ms | 100% |
| B4 blood-rust | 5 | 31198.6 ms | 26696.1 ms–35168.4 ms | 1125.6 MiB | 1034.8 MiB–1219.3 MiB | 5.054 ms | 5.050–10.048 ms | 0.0 MiB | 24700 ms | 100% |

All 25/25 samples succeeded and verified their APKs. Raw swap median was 0 B in every condition (B2 max +270.6 MiB in one sample; B1/B3 min -8.0 MiB); percentage swap growth is undefined/not demonstrated when the baseline median is zero, so absolute deltas are reported.

## Proposed gate evaluation (vs B1 tuned-concurrent)

| Gate | B3 rust-only | B4 blood-rust | Result |
|---|---:|---:|---|
| Peak managed memory reduction >= 20% | -92.6% (+92.6% vs B1) | -84.9% (+84.9% vs B1) | FAIL |
| Swap growth reduction >= 30% | median 0 B | median 0 B | FAIL / not demonstrated (zero baseline) |
| Responsiveness p95 reduction >= 30% | 2.35% (5.059 ms) | 2.45% (5.054 ms) | FAIL |
| Makespan regression <= 10% | +138.1% (30.99 s) | +139.7% (31.20 s) | FAIL |
| All correctness tests + artifact verification | 25/25 APK verified in this run | 25/25 APK verified | PASS for this run (full suite on PR CI) |
| Idle combined RSS <= 50 MiB | not captured by harness | not captured by harness | NOT EVALUATED (needs separate idle-process measurement) |
| IPC overhead <= 1% of build duration | not isolated by harness | not isolated by harness | NOT EVALUATED |
| Zero observed orphan processes in recovery tests | existing recovery/e2e suite | existing recovery/e2e suite | PASS by recovery tests; not a universal guarantee |

## Findings and decision

- Correctness is solid on the measured host: every B0–B4 sample completed and every artifact passed official verifier checks.
- The R&D scheduling gate is **not met**. Under the current coordinator defaults, B3/B4 are slower than tuned concurrent Gradle (about +138%/+140% makespan) and use more peak RSS than B1, while responsiveness p95 is essentially flat (~5.05 vs 5.18 ms, under 3% difference). Swap growth is not demonstrated because baseline swap is zero.
- Root causes to investigate before another benchmark: Hope conditions ran default Gradle without the B1 tuned flags/JVM cap and without Gradle build-cache, so the comparison isolates coordinator defaults rather than a tuned Hope policy; harness must also isolate idle RSS and IPC overhead.
- Per `docs/BRD.md`, do not claim market or performance advantage. Public release and H14 private alpha remain blocked pending a gate/pivot decision; next engineering step is either (a) expose/apply Gradle tuning options in Hope scheduling and rerun B0–B4, or (b) formally pivot scope to profiling/simpler coordinator as the BRD allows.
