<p align="center">
  <img width="150" height="150" alt="hope_logo" src="https://github.com/user-attachments/assets/f4ba9f49-8d0c-438a-adc8-f70c91d825ed" />
</p>

<h1 align="center">Hope</h1>

<p align="center"><strong>Build more. Consume less.</strong></p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache-2.0"></a>
  <a href="https://github.com/akufikri/hope"><img src="https://img.shields.io/badge/status-pre--alpha-orange.svg" alt="Status: pre-alpha"></a>
  <a href="core/rust/Cargo.toml"><img src="https://img.shields.io/badge/Rust-workspace-orange.svg" alt="Rust workspace"></a>
  <a href="core/blood/workspace.blood"><img src="https://img.shields.io/badge/Blood-0.0.23-blue.svg" alt="Blood 0.0.23"></a>
</p>

Hope is a proposed local-first Android build orchestration engine for
resource-constrained developer machines (8–16 GiB), powered by Blood and Rust.
Its mission is to keep developer machines responsive under concurrent builds,
not to promise faster compilation in every case. All execution is local: there
is no mandatory cloud, telemetry, frontend, or HTTP backend.

## Contents

- [Status](#status)
- [Architecture](#architecture)
- [Quick start](#quick-start)
- [Requirements](#requirements)
- [CLI usage](#cli-usage)
- [Gradle tuning and profiles](#gradle-tuning-and-profiles)
- [Benchmark results](#benchmark-results)
- [Repository layout](#repository-layout)
- [Verification](#verification)
- [Current limits](#current-limits)
- [Contributing workflow](#contributing-workflow)
- [Security reporting](#security-reporting)
- [License](#license)

## Status

Pre-alpha local-first build orchestrator. The Blood CLI/policy worker, Rust
coordinator, telemetry, governor/state, Android adapters, verified-artifact
cache, OpenTUI dashboard, installer, and real Android SDK/Gradle smoke are
implemented. H13 B0–B4 benchmark results are published below and in
[`benchmarks/RESULTS.md`](benchmarks/RESULTS.md), but the proposed scheduling
gates failed; public release and H14 private alpha remain blocked pending a
scope/pivot decision. Design documents in `docs/` are tracked.

## Design docs

The design set lives in [`docs/`](docs/): [PRD](docs/PRD.md),
[TRD](docs/TRD.md), [SPEC](docs/SPEC.md), [SPEC-TASK](docs/SPEC-TASK.md),
[BENCHMARK-SPEC](docs/BENCHMARK-SPEC.md), [CLI-SPEC](docs/CLI-SPEC.md),
[IPC-PROTOCOL](docs/IPC-PROTOCOL.md), [DATABASE-DESIGN](docs/DATABASE-DESIGN.md),
[SECURITY](docs/SECURITY.md), [TESTING-STRATEGY](docs/TESTING-STRATEGY.md),
[BLOOD-FEASIBILITY-RESULT](docs/BLOOD-FEASIBILITY-RESULT.md), the
[private-alpha onboarding/feedback kit](docs/PRIVATE-ALPHA.md), and the
[H13.1 performance hardening specification](docs/H13.1-PERFORMANCE-HARDENING.md). Targets
and measurements marked proposed remain provisional until linked evidence is
committed.

## Architecture

```text
hope build / hope sessions / hope doctor  (Blood CLI, Unix socket client)
        |
        v
Hope Rust coordinator  (singleton per user, Unix domain socket, SQLite journal)
  - IPC v1 framing (4-byte BE length + JSON, max 1 MiB)
  - resource governor (reservations, capacity, pressure hysteresis)
  - process supervisor (argv only, process group, identity-checked cancel)
  - telemetry (macOS sampling, honest null unknowns)
  - state journal, startup recovery, bounded/redacted logs
  - artifact verification (apksigner / jarsigner)
  - RN/Expo, Flutter and Kotlin adapters (detect -> plan -> discover artifacts)
  - BLAKE3 content-addressed verified-artifact cache (opt-in archive; never bypasses Gradle)
        |
        v  framed stdio (protocol/policy-worker-v1.md)
Blood policy worker  (hope_policy: pure scheduler proposals)
```

- **Rust core (`core/rust`)**: authoritative owner of reservations, processes,
  state, and the Unix socket. Crates: `hope-ipc`, `hope-telemetry`,
  `hope-process`, `hope-governor`, `hope-state`, `hope-adapters`,
  `hope-artifact`, `hope-cache`, `hope-coordinator` (plus `hope-client` and
  `hope-top`, an OpenTUI 0.9.19 dashboard crate linked against the native
  OpenTUI library).
- **Blood core (`core/blood`)**: pure demand planner (`hope_planner`), pure
  admission scheduler (`hope_scheduler`), framed stdio policy worker
  (`hope-policy`), and the `hope` CLI (`hope`).
- **Adapter contract (`adapters/README.md`)**: read-only RN/Expo, Flutter and
  Kotlin Android detection, toolchain resolution, build command planning, and
  artifact discovery; no source mutation, no Expo prebuild, no `pub get`, no
  installs.
- **Protocols (`protocol/`)**: `ipc-v1.md` (local Unix-socket contract) and
  `policy-worker-v1.md` (framed stdio worker contract).

## Quick start

Rust workspace (fetch the OpenTUI 0.9.19 native library once first; it is
SHA-256 pinned by the script and extracted to git-ignored `vendor/opentui-native`):

```bash
./scripts/fetch-opentui.sh
cd core/rust
cargo build
cargo test
```

Blood workspace (requires the `blood` compiler, 0.0.23):

```bash
cd core/blood
blood check
blood test --engine native
blood build hope_policy.main -o policy/hope-policy
blood build hope_cli.main -o cli/hope
```

End-to-end harnesses from the repository root:

```bash
./tests/e2e_core.sh          # Rust coordinator + socket IPC + fake policy worker
./tests/e2e_full.sh          # real coordinator + real Blood policy worker + Blood CLI
./tests/e2e_real_toolchain.sh # real Android SDK/JDK/Gradle builds (Kotlin + RN/Expo-style)
./tests/e2e_benchmark.sh     # benchmark dry-run, parser, harness unit tests (no SDK needed)
./tests/e2e_top.sh           # OpenTUI hope top PTY/headless dashboard checks with fake toolchain
./tests/e2e_cli.sh           # expanded CLI commands against real coordinator
./tests/e2e_admin.sh         # P1/P2 extended commands via hope-admin + real coordinator
./tests/e2e_install.sh       # one-command installer isolated prefix/home smoke test
./tests/e2e_cache.sh         # verified-artifact cache hit/miss/tamper/clear checks
```

Run the coordinator and drive it with the client helper:

```bash
cargo run --manifest-path core/rust/Cargo.toml -p hope-coordinator -- --home /tmp/hope-home
cargo run --manifest-path core/rust/Cargo.toml -p hope-coordinator --bin hope-client -- --home /tmp/hope-home hello
cargo run --manifest-path core/rust/Cargo.toml -p hope-coordinator --bin hope-client -- --home /tmp/hope-home session.list '{}'
```

Default home is `$HOPE_HOME` or `$HOME/.hope`; runtime files live under
`<home>/run` (`0700`, socket/lock `0600`) and `<home>/state` (`0700`, journal
`0600`).

## Requirements

- macOS arm64 (verified environment) or Linux x86_64 (verified in CI; see
  `.github/workflows/linux-ci.yml`)
- Rust stable toolchain with `cargo` (built with `rustc 1.100.1` / `cargo 1.100.1`)
- OpenTUI 0.9.19 native library via `./scripts/fetch-opentui.sh` (macOS arm64
  and Linux x86_64 archives from the pinned `anomalyco/opentui` v0.9.19 release;
  `cargo` crate `opentui = 0.9.19`; native files are git-ignored)
- Blood compiler `0.0.23` on `PATH` for `core/blood` and `tests/e2e_full.sh`
- Python 3 for the fake policy workers and fixture checks in the e2e harnesses
- `jq` and `unzip` for the e2e harnesses
- Flutter SDK executable on `PATH`, `$HOPE_FLUTTER`, or passed with `--flutter`
  only when building Flutter projects (Kotlin Android projects use their root
  `gradlew`; Hope never installs SDKs/toolchains)
- For `tests/e2e_real_toolchain.sh`: real Android SDK with `platforms/android-36`
  and `build-tools/36.0.0`, JDK 17+ (`bin/java`, `bin/jarsigner`), Gradle 8.14
  on `PATH` to generate wrappers, and network/warm caches for Gradle 8.14,
  AGP 8.12.0 and Kotlin plugin 2.2.21

## Install

One command builds the Blood CLI, Rust coordinator/dashboard/client, fetches the
pinned OpenTUI native library, installs command symlinks into `~/.local/bin`
(`hope`, `hope-top`, `hope-coordinator`, `hope-client`, `hope-policy`, `hope-admin`), and
starts a persistent per-user coordinator service (launchd on macOS; systemd
user unit on Linux):

```sh
./install.sh
hope daemon status
hope top
```

Options: `--prefix DIR`, `--home DIR`, `--debug`, `--skip-build`,
`--no-service`, `--uninstall`. The installer is idempotent; re-run it after
pulling updates. No manual symlink or LaunchAgent editing is required.

## CLI usage

The `hope` CLI (`core/blood/cli/hope`) connects to an already-running
coordinator; it does not start one. Socket selection: `--socket PATH`, then
`--home DIR`, then `$HOPE_HOME`, then `$HOME/.hope`.

```sh
hope info
hope status
hope analyze [--workspace PATH] [--framework NAME]
hope plan [--apk|--aab] [--variant V|--debug|--release] [--flavor F] \
          [--framework NAME] [--workspace PATH] [--explain]
hope doctor
hope build [--apk|--aab] [--variant V|--debug|--release] [--flavor F] [--mode eco|balanced|turbo] \
           [--priority low|normal|high|critical] [--workspace PATH] \
           [--auto-cancel-on-critical]
hope benchmark --baseline tuned-parity ...   # H13.1 parity conditions B3P/B4P
hope sessions list|inspect ID|wait ID|pause ID|resume ID|cancel ID
hope report SESSION_ID [--format json|text]
hope governor snapshot|status|pressure
hope governor set [--max-memory SIZE] [--cpu-cap-units N] \
                  [--safety-reserve SIZE] [--disk-reserve SIZE]
hope scheduler status|queue|inspect ID|explain ID
hope logs [--session ID] [--tail N] [--follow]
hope toolchain list|detect|check|inspect NAME
hope hardware info|capabilities|pressure
hope daemon start|stop|restart|status|inspect|ping
hope verify PATH
hope artifacts verify PATH
hope benchmark [--baseline optimized-gradle|all|default-gradle|tuned-concurrent|\
                tuned-sequential|rust-only|blood-rust] \
               [--workload single-warm-rn|two-warm-rn] [--repetitions N] \
               [--seed N] [--cache-mode warm|cold] [--artifact apk|aab] \
               [--out DIR] [--dry-run]
hope top|tui|monitor [--refresh-ms N] [--once] [--no-color]
hope cache stats
hope cache clear
```

`hope doctor` connects, calls `hello`, `governor.snapshot` and `toolchain.report`;
the `toolchain` object reports Android SDK/platform/build-tools, JDK version/
major/jarsigner, Gradle and optional Flutter versions plus compatibility and
missing items without installing or mutating toolchains.

`governor set` updates runtime admission caps atomically (binary sizes such as
`4GiB`, `512MiB`, plain bytes accepted) and preserves active reservations; an
unsafe change that would revoke reservations is rejected by the coordinator
(`HOPE_REQUEST_INVALID`, CLI exit 2). The update is runtime-only and is not
persisted across coordinator restarts.

`--mode` presets are implemented in coordinator scheduling: `eco` demotes
effective priority one step and reserves a 10% memory margin on profile-backed
demands; `balanced` is unchanged; `turbo` promotes effective priority one step
without shrinking demand. All modes preserve the governor safety reserve and
original session spec values remain in reports/receipts.

Opt-in Critical pressure auto-cancel requires BOTH coordinator
`--critical-autocancel-grace-ms MS` (>0; default 0 disabled) and session opt-in
`hope build --auto-cancel-on-critical`. After the grace period at authoritative
Critical pressure, only RUNNING/VERIFYING `priority=low` sessions that opted in
are cancelled (`session.auto_cancel_requested`,
`governor.pressure_autocancel`, state reason `pressure_autocancel`); normal/
high/non-opted-in sessions are untouched, pressure recovery before grace
cancels nothing, and cleanup remains ownership-verified (unconfirmed cleanup
finalizes FAILED).
`hope info`/`status` expose coordinator identity and summary state.
`hope plan`/`analyze` call read-only `project.plan` (same adapter detection and
toolchain resolution as build, no session/build). `hope verify` and
`hope artifacts verify` call `artifact.verify` with the official configured
verifier. `hope scheduler` reads summary/queued sessions or a session report.
`hope toolchain` returns the doctor toolchain report. `hope hardware` wraps the
telemetry/governor snapshot. `hope tui`/`monitor` are aliases for `hope top`.
`hope daemon` manages the local coordinator (`start` spawns a detached
coordinator with the detected SDK/policy worker; `stop` sends SIGTERM to the
pid reported by hello and waits for the socket to disappear).

`hope cache stats|clear` reads/clears the optional verified-artifact cache
(enabled with coordinator `--cache-max-mb N --cache-dir PATH`, default disabled
`0`). `report.get` summary includes cache stats/limits.

`hope benchmark` invokes the reproducible harness in `benchmarks/harness.py`
(see [`benchmarks/README.md`](benchmarks/README.md)); `--dry-run` prints the
plan without toolchain access, and build/artifact failures return exit 4.
`hope top` launches the optional interactive terminal dashboard (`hope-top`,
built by the Rust workspace with OpenTUI 0.9.19; found via `HOPE_TOP_BIN`,
`core/rust/target/debug/hope-top`, or `PATH`). The dashboard follows the
supplied Hope TUI dark/light token set (square 1-cell panels, mint accent,
JetBrains Mono-compatible terminal typography) and uses real coordinator IPC
data only: Overview, Sessions, Scheduler, Resources, Cache, Logs, Benchmark and
Settings panels. It shows pressure, sessions, reserved/observed memory, queue
reasons, artifact verification, events and build-log tails, cache stats,
telemetry/unknown fields, and runtime governor settings. Keys: `1`–`8`/Tab
switch panels, up/down or j/k select, Enter inspect, `c` then `y/n` confirm
`session.cancel`, `p` pause, `s` resume, `x` then `y/n` clear unleased cache
entries, `r` refresh, `t` light/dark theme, `q` quit. `--once` or a non-TTY
stdin prints one plain snapshot with no ANSI codes. `NO_COLOR`/`--no-color`
disables color (monochrome fallbacks, text labels always carry state); unknown
metrics show `N/A`; cancel and cache-clear are never sent without confirmation;
the Benchmark tab does not fabricate samples and points at the H02/H13
harness. Secret-looking
flags (password, token, keystore,
signing keys, etc.) are rejected before dispatch with exit 2; signing secrets
are never accepted as CLI arguments. Exit codes: 0 success, 2 usage/unsupported,
3 environment/connect failure or unsupported project/toolchain, 4 build
failure, 5 verification failure, 6 cancellation, 7 coordinator/protocol error.

### Building an existing Expo project (TamuLIGS example)

TamuLIGS (`TamuLIGS` checkout, Expo `~57`, RN `0.86.3`, generated `android/`
with executable `android/gradlew`, application ID `com.coedev.eveamarket`) is
accepted directly by the RN/Expo adapter:

```sh
hope analyze --workspace /path/to/TamuLIGS
hope plan --workspace /path/to/TamuLIGS --apk --release
hope build --workspace /path/to/TamuLIGS --apk --release
```

`hope plan` reports `adapter=rn-expo`, `framework=expo`, `task=assembleRelease`
and `output_dir=android/app/build/outputs/apk/release`; `hope build` runs the
project's existing Gradle wrapper and signs with the project's existing release
configuration. For a standalone preview APK use `--apk --release`; `--debug` /
`--variant debug` builds an `assembleDebug` APK that normally expects the
Metro dev server and is not a standalone preview. Hope never runs `expo
prebuild`, `npm install`, or installs SDKs; if a managed Expo project has no
generated `android/` directory, run `npx expo prebuild` yourself first.
Detection and planning for the TamuLIGS checkout are verified
(`adapter=rn-expo`, `task=assembleRelease`); a full release build on the 8 GiB
benchmark machine was cancelled after exceeding 15 minutes, so end-to-end
completion for a real React Native/Expo app remains unverified.

## Gradle tuning and profiles

The coordinator default is `--gradle-tuning tuned` for Gradle-backed plans
(RN/Expo and Kotlin; Flutter plans are unchanged). It appends
`--parallel --max-workers=N --build-cache` and sets
`GRADLE_OPTS=-Xmx768m -Dorg.gradle.workers.max=N` at launch without modifying
project files. These options target the Gradle launcher; the build daemon and
workers may use different JVM settings. Configure with coordinator flags `--gradle-tuning tuned|off`,
`--gradle-max-workers N` (1..=64, default 2), and `--gradle-jvm-xmx-mib MB`
(256..=8192, default 768). The tuning key, effective args and plan environment
are included in plan fingerprints and verified-artifact cache keys.

Tuning never edits tracked project files; tuned flags remain on the
supervised Gradle argv/env. Resource profiles are learned after successful
builds and keyed by framework/task/artifact/tuning rather than application ID,
so the next project with the same build shape can use the learned estimate;
unknown demand remains run-alone until a profile exists. `--gradle-tuning off`
restores the previous default Gradle invocation.

## Benchmark results

### H13.1 tuned-parity run (2026-12-27)

[`benchmarks/RESULTS-H13.1.md`](benchmarks/RESULTS-H13.1.md) publishes the
follow-up run with Hope default tuned Gradle, warmed Gradle build-cache,
generalized resource profiles and corrected concurrent RSS sampling. Conditions
B0/B1/B2/B3P/B4P, 5 repetitions, seed `20261227`, 25/25 verified:

| Condition | Makespan median | Peak managed RSS median | Responsiveness p95 | Verified |
|---|---:|---:|---:|---:|
| B0 default-gradle | 42.73 s | 1051.5 MiB | 5.323 ms | 5/5 |
| B1 tuned-concurrent | 23.24 s | 1039.8 MiB | 6.580 ms | 5/5 |
| B2 tuned-sequential | 33.47 s | 742.0 MiB | 5.094 ms | 5/5 |
| B3P rust-only-tuned | 24.30 s | 1061.7 MiB | 5.628 ms | 5/5 |
| B4P blood-rust-tuned | 20.86 s | 1086.1 MiB | 5.864 ms | 5/5 |

Relative to B1, B3P makespan is +4.57% and B4P −10.23%; peak memory remains
higher (+2.11% / +4.45%) and responsiveness reduction is 14.47% / 10.88%,
so memory/responsiveness gates still fail and ranges overlap. Absolute values
are AC-power/high-variance and not directly comparable to the H13 battery run
below. The old config/serialization gap is removed, but no performance
advantage is claimed; H14 remains blocked pending the gate/scope decision.

### H13 historical run (2026-12-27)

Measured 2026-12-27 on MacBookAir10,1 (Apple M1, 8 logical cores, 8 GiB RAM,
macOS 27.2.1), Android SDK build-tools 36.0.0 / platform android-36, JDK
17.0.14 Zulu, Gradle 8.14, AGP 8.12.0, Kotlin 2.2.21 and Blood 0.0.23.
Workload `two-warm-rn` (two isolated copies of `fixtures/real-toolchain/rn-expo-app`),
warm cache, artifact APK, 5 repetitions per condition, seed `20261227`; all
25/25 samples completed and passed official artifact verification. Full
protocol, reproduction command and raw files: [`benchmarks/RESULTS.md`](benchmarks/RESULTS.md)
and [`benchmarks/results/2026-12-27-apple-silicon/`](benchmarks/results/2026-12-27-apple-silicon/).

| Condition | Makespan median (range) | Peak managed RSS median (range) | Responsiveness p95 median | Swap delta median | Verified |
|---|---:|---:|---:|---:|---:|
| B0 default-gradle | 29.14 s (27.69–30.60) | 1123.4 MiB (1088.2–1198.0) | 10.044 ms | 0.0 MiB | 5/5 |
| B1 tuned-concurrent | 13.02 s (11.87–13.85) | 608.7 MiB (533.8–685.1) | 5.181 ms | 0.0 MiB | 5/5 |
| B2 tuned-sequential | 17.76 s (17.71–20.58) | 763.5 MiB (712.4–769.1) | 10.042 ms | 0.0 MiB | 5/5 |
| B3 rust-only | 30.99 s (28.40–35.05) | 1172.5 MiB (923.6–1213.4) | 5.059 ms | 0.0 MiB | 5/5 |
| B4 blood-rust | 31.20 s (26.70–35.17) | 1125.6 MiB (1034.8–1219.3) | 5.054 ms | 0.0 MiB | 5/5 |

Gate evaluation against B1 tuned-concurrent: **FAIL** on peak memory reduction,
makespan regression (+138.1% B3, +139.7% B4), responsiveness reduction
(~2.4%), and swap-growth reduction (baseline median zero, not demonstrated).
Idle combined RSS and isolated IPC overhead were not captured. `disk_io_bytes`
and `energy_joules` are `null` (not measured). Do not claim a performance
advantage from this run; next step is a scope/pivot decision or Gradle tuning
changes before rerunning B0–B4.

## Repository layout

```text
core/rust/          Rust workspace (IPC, telemetry, process, governor, state,
                    adapters, artifact, cache, coordinator + hope-client,
                    and the standalone OpenTUI hope-top crate)
core/blood/         Blood workspace (planner, scheduler, policy worker, CLI, spike)
adapters/           Framework adapter contract and fixture notes
protocol/           IPC v1 and policy-worker v1 protocol specifications
fixtures/           Fake toolchain (SDK/JDK/flutter/apksigner/jarsigner), fake
                    RN/Expo/Flutter/Kotlin projects and fake policy workers
benchmarks/         reproducible benchmark harness, probe and harness tests
scripts/            fetch-opentui.sh (pinned OpenTUI native library downloader)
tests/              e2e_core/full/real_toolchain/benchmark/top/cache/cli/admin/install harnesses
docs/               Tracked design documents (see Design docs)
```

## Verification

Observed on this checkout (macOS arm64, `blood 0.0.23`):

- `./scripts/fetch-opentui.sh && cd core/rust && cargo build && cargo test`:
  171 Rust tests pass (includes OpenTUI `hope-top` unit + headless render tests).
- `cd core/blood && blood check && blood test --engine native`: 45/45 Blood
  tests pass.
- `./tests/e2e_core.sh`: 13 PASS (real coordinator binary over Unix socket IPC,
  fake Gradle/SDK/JDK fixtures, fake policy workers).
- `./tests/e2e_full.sh`: 25 PASS (real coordinator + real Blood policy worker +
  real Blood CLI; covers doctor, RN/Expo/Flutter/Kotlin APK/AAB builds, flavors,
  failure and verification exit codes, cancellation, sessions/control,
  concurrent admission under capacity pressure, and crash/restart recovery).
- `./tests/e2e_top.sh`: 5 PASS (OpenTUI dashboard PTY/headless: `--once` plain
  snapshot, non-TTY, tabs, queue reason, cancel y/n confirm, narrow 60x24,
  NO_COLOR; VT parser handles diffed OpenTUI frames).
- `./tests/e2e_cache.sh`: 7 PASS (verified-artifact cache miss/hit/key
  invalidation/tamper recovery/clear/disabled/default stats).
- `./tests/e2e_real_toolchain.sh`: 7 PASS on macOS arm64 with real Android SDK
  36/build-tools 36.0.0, JDK 17, Gradle 8.14, AGP 8.12.0, Kotlin 2.2.21; covers
  real Kotlin Android APK/AAB, RN/Expo-style Android APK/AAB, real Gradle
  compile failure (exit 4) and real unsigned artifact rejection (exit 5). See
  [`tests/REAL_TOOLCHAIN_SMOKE.md`](tests/REAL_TOOLCHAIN_SMOKE.md).

Most execution tests use the fake toolchain in `fixtures/`. Real Gradle/AGP
Android builds are exercised on macOS by `tests/e2e_real_toolchain.sh`; full
React Native/Expo JS bundling and real Flutter builds remain unverified.

## Current limits

- **Real toolchain coverage is partial:** `tests/e2e_real_toolchain.sh` runs
  real Kotlin Android and RN/Expo-style Android Gradle builds (APK/AAB) with
  AGP 8.12.0, Gradle 8.14, Android SDK 36 and JDK 17. Full React Native/Expo JS
  bundling/Metro/Hermes and a real Flutter build are not verified; no Flutter
  SDK is installed in the smoke environment. AAB verification accepts
  `jarsigner -verify -strict` warning exits only when output confirms
  `jar verified` and rejects unsigned entries/digest errors. APK verification
  records application ID/version/ABI metadata via SDK `aapt2` and checks the
  expected application ID; AAB `bundletool validate` runs when `HOPE_BUNDLETOOL`
  (or `bundletool` on PATH) is configured, otherwise
  `metadata.bundletool_validated` is absent/null and signature verification only
  applies.
- **Flutter adapter** builds release only (`flutter build apk|appbundle
  --release --no-pub`, optional `--flavor`); debug/profile variants and native
  Flutter-specific checks are not implemented. **Kotlin adapter** targets
  single-app root Gradle projects (`gradlew` + `settings.gradle(.kts)` +
  `app/build.gradle(.kts)`) with Kotlin plugin or `.kt` sources; multi-module
  Kotlin builds are not supported yet.
- **Platforms:** telemetry is implemented and verified on macOS and Linux
  (Linux `/proc/meminfo`, `/proc/loadavg`, `/proc/pressure/*` PSI, `statvfs` +
  `/proc/mounts`); Windows remains an honest all-unknown stub. Linux CI runs the
  Rust workspace tests, Blood tests/check and e2e core/full/cache/top scripts;
  see `.github/workflows/linux-ci.yml`. Linux pressure uses explicit PSI `some
  avg10` thresholds (<15 normal, 15..<40 warning, >=40 critical); missing PSI
  stays unknown, and fields with no Linux equivalent stay null in
  `unknown_fields`.
- **Cache scope decision:** `hope-cache` BLAKE3 CAS is wired as an opt-in
  verified-artifact archive (`--cache-max-mb`, `--cache-dir`, `cache.stats/
  clear`, `cache.artifact` events). It never skips/bypasses Gradle execution
  because Gradle tasks are opaque/non-hermetic; changed workspace/toolchain/
  spec inputs invalidate keys, tampered objects fail closed and are repaired,
  leases block eviction, and eviction only runs at Normal pressure. See
  [`core/rust/crates/cache/README.md`](core/rust/crates/cache/README.md).
- **TUI dependency:** `hope-top` links OpenTUI 0.9.19 native library; run
  `./scripts/fetch-opentui.sh` once per checkout (macOS arm64 / Linux x86_64).
  Benchmark tab is informational because no live benchmark IPC exists yet.
  See [`core/rust/crates/top/README.md`](core/rust/crates/top/README.md).
- **Governor:** Critical pressure closes admission; optional auto-cancel is
  off by default and requires both `--critical-autocancel-grace-ms > 0` and
  per-session `--auto-cancel-on-critical` (low priority only). Disk admission
  is re-checked at reservation time, not a durable reservation.
- **Pause/resume:** only `QUEUED` sessions can be paused; running builds are
  never SIGSTOPped.
- **Workspace lock:** exclusive per canonical workspace path; isolated output
  directories are not supported.
- **Process supervision:** no `pidfd` on macOS (small identity-check/signal
  TOCTOU window); escaped setsid daemons that outlive their parent before any
  scan cannot be attributed.
- **Logs:** in-memory bounded tail per session (not persisted); redaction
  covers secret-named environment values and configured extras, not arbitrary
  secrets printed from files.
- **Policy worker:** one process per coordinator, no hot-reload; failures close
  admission unless the explicit Rust fallback flag is enabled.
- **Governor runtime policy:** `governor set` changes caps in memory only;
  coordinator restart returns to CLI flags/defaults.
- **Planner/scheduler constants** (demand margins, priority weights, aging) are
  provisional heuristics, not benchmarked measurements.
- **Benchmark status:** [`benchmarks/RESULTS.md`](benchmarks/RESULTS.md)
  publishes measured H13 B0–B4 results, raw data and environment metadata for
  MacBookAir10,1 (Apple M1, 8 GiB, macOS 27.2.1: 25/25 runs verified). The
  scheduling gates are **not met**: B3/B4 makespan regressed about +138/+140%
  vs B1 and peak RSS was higher; swap growth could not be demonstrated on a
  zero-swap baseline. Public release and H14 private alpha remain blocked
  pending a scope/pivot decision; disk I/O and energy are reported as null.
- **Extended commands:** P1/P2 admin groups (`adapters`, `projects`, `config`,
  `artifacts`, `recovery`, `security`, `logs export/prune`, `daemon logs/gc`,
  `cache inspect/list/verify/prune/gc`, `sessions attach/retry/priority/history/export`,
  `governor inspect/history/explain/reset`, `scheduler decisions/fairness/policy/simulate/graph`,
  `hardware processes`, `benchmark report/compare/export`, `profile`, `toolchain inspect/set/install`,
  `completion`, `update`, `experimental`) are routed by the Blood CLI to the
  Rust `hope-admin` helper (`core/rust/crates/coordinator/src/bin/hope-admin.rs`).
  Read-only state inspection is SQLite read-only; mutations use coordinator IPC.
  Remaining honest limits: `sessions prune`/`artifacts prune` are dry-run/safe
  candidates (no destructive deletion), `cache export/import` transfers metadata
  manifests (not object bytes), `cache set` requires coordinator restart, and
  Gradle task graphs remain opaque (issue #15).
- **Not implemented yet:** Windows support, H14 private alpha, and the proposed
  CI/TUI `init` file workflow.

## Contributing workflow

Read [`CONTRIBUTING.md`](CONTRIBUTING.md) for the full contributor guide.
Every change goes through a new branch from up-to-date `main` and a pull
request; do not push development changes directly to `main`.

```bash
git switch main
git pull --ff-only
git switch -c feat/<short-slug>   # or fix/, docs/, refactor/
```

## Security reporting

Please report vulnerabilities privately through
[GitHub Security Advisories](https://github.com/akufikri/hope/security/advisories/new)
rather than public issues. See [`SECURITY.md`](SECURITY.md) for reporting
scope, the current security model, and research expectations.

## License

Hope is licensed under the Apache License, Version 2.0; see [`LICENSE`](LICENSE).
The design docs list Apache-2.0 as the proposed license with legal review still
pending; the repository now ships the standard Apache-2.0 license text.
