# H13.1 tuned-parity benchmark results (2026-12-27)

Revision: H13.1 tuning/profile implementation (`feat/h13.1-performance`).
H13 raw results in [`RESULTS.md`](RESULTS.md) and
[`results/2026-12-27-apple-silicon/`](results/2026-12-27-apple-silicon/) are
preserved unchanged. This run uses the H13.1 parity conditions B0, B1, B2,
B3P and B4P.

## Environment and protocol

- Host: MacBookAir10,1 (Apple M1, 8 logical cores, 8 GiB RAM), macOS 27.2.1,
  AC power, no thermal warning recorded.
- Toolchain: Android SDK 36 / build-tools 36.0.0, JDK 17.0.14 Zulu, Gradle
  8.14, AGP 8.12.0, Kotlin 2.2.21, Blood 0.0.23.
- Workload: `two-warm-rn`, two isolated copies of
  `fixtures/real-toolchain/rn-expo-app`, APK, 5 repetitions per condition,
  randomized order seed `20261227`.
- Tuned policy (B1, B2, B3P, B4P): `--parallel --max-workers=2 --build-cache`,
  `GRADLE_OPTS=-Xmx768m -Dorg.gradle.workers.max=2`. B0 remains default
  Gradle without those flags.
- Warm cache: one unmeasured tuned warm-up with `--build-cache` before samples.
  B3P/B4P also run one unmeasured profile warm-up per sample on a separate copy
  so measured sessions use a learned resource profile (admission cap 3072 MiB,
  safety reserve 128 MiB).
- Concurrent direct B1 sampling now aggregates all project trees in one
  Sampler; H13 only sampled the first concurrent project tree.

Raw files: [`raw.jsonl`](results/2026-12-27-h13.1-tuned-parity/raw.jsonl),
[`summary.json`](results/2026-12-27-h13.1-tuned-parity/summary.json),
[`environment.json`](results/2026-12-27-h13.1-tuned-parity/environment.json).

## Results

| Condition | Runs | Makespan median (range) | Peak managed RSS median (range) | Responsiveness p95 median | Queue time median (range) | Pressure warn median | Verified |
|---|---:|---:|---:|---:|---:|---:|---:|
| B0 default-gradle | 5 | 42.73 s (30.47–64.01) | 1051.5 MiB (1014.6–1149.4) | 5.323 ms | 0 ms (0) | 31.7 s | 5/5 |
| B1 tuned-concurrent | 5 | 23.24 s (20.07–33.72) | 1039.8 MiB (1018.3–1195.4) | 6.580 ms | 0 ms (0) | 15.0 s | 5/5 |
| B2 tuned-sequential | 5 | 33.47 s (29.07–35.56) | 742.0 MiB (626.3–770.0) | 5.094 ms | 0 ms (0) | 24.3 s | 5/5 |
| B3P rust-only-tuned | 5 | 24.30 s (17.74–37.16) | 1061.7 MiB (664.5–1089.3) | 5.628 ms | 12 ms (10–13295) | 15.9 s | 5/5 |
| B4P blood-rust-tuned | 5 | 20.86 s (18.09–29.95) | 1086.1 MiB (731.8–1153.8) | 5.864 ms | 10 ms (9–8619) | 7.7 s | 5/5 |

All 25/25 samples completed and verified. Swap median was 0 B for B0/B1/B2/B4P
and -8 MiB for B3P; one B3P sample reached +209 MiB, so swap improvement is not
demonstrated.

Relative to B1 tuned-concurrent:
- B3P: makespan +4.57%, peak RSS +2.11%, responsiveness p95 -14.47%.
- B4P: makespan -10.23%, peak RSS +4.45%, responsiveness p95 -10.88%.

## Gate evaluation

| Gate | B3P | B4P | Result |
|---|---:|---:|---|
| Makespan regression <= 10% | +4.57% | -10.23% | PASS in this run |
| Peak managed memory reduction >= 20% | -2.11% | -4.45% | FAIL (both higher) |
| Responsiveness p95 reduction >= 30% | 14.47% | 10.88% | FAIL |
| Swap growth reduction >= 30% (positive baseline required) | baseline median 0 B | baseline median 0 B | NOT DEMONSTRATED |
| Artifact correctness 100% | 5/5 | 5/5 | PASS |
| Idle combined RSS <= 50 MiB | not captured | not captured | NOT EVALUATED |
| IPC overhead <= 1% makespan | not isolated | not isolated | NOT EVALUATED |

## Findings and limitations

- The H13 configuration mismatch is removed for B3P/B4P: Hope now launches
  tuned Gradle flags and JVM env, shares the warm build-cache state, and uses a
  learned profile so both sessions can run concurrently (queue medians 10–12 ms).
- One B3P sample and one B4P sample queued for 13.3 s / 8.6 s because the
  single-sample profile estimate exceeded half of the 3072 MiB admission cap;
  those outliers are kept in the raw data and inflate medians/ranges.
- Absolute times are higher than the H13 battery run (B0 42.73 s vs 29.14 s);
  this H13.1 run was on AC power with substantial sample variance (e.g., B0
  30.47–64.01 s, B1 20.07–33.72 s). Compare conditions within this run and do
  not claim an absolute cross-run speedup.
- Makespan and responsiveness gates are not a clean claim of optimization:
  responsiveness varies near the 5–10 ms probe quantization; memory is still
  higher than B1 for concurrent runs and sequential tuned B2 is lower only
  because it runs one project at a time. Idle RSS and IPC overhead remain
  unmeasured.
- H14 private alpha remains blocked by the unmet memory/responsiveness gates
  and the need for a scope/pivot decision; this run removes the prior
  config/serialization explanation but does not prove a performance advantage.
