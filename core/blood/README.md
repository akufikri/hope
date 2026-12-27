# Hope Blood core

Blood 0.0.23 implementation of the planner, scheduler policy, framed policy
worker and `hope` CLI described in `docs/CORE.md`, `docs/CLI-SPEC.md`,
`docs/SCHEDULER-ALGORITHM.md`, `docs/IPC-PROTOCOL.md` and `docs/SECURITY.md`.

## Layout

- `workspace.blood` - workspace with members `planner`, `scheduler`, `policy`, `cli`.
- `planner/` - pure conservative demand planner (`hope_planner`).
- `scheduler/` - pure admission scheduler (`hope_scheduler`).
- `policy/` - framed stdio policy worker (`hope_policy`), binary build output `policy/hope-policy`.
- `cli/` - `hope` CLI (`hope_cli`), binary build output `cli/hope`.

The Rust core in `core/rust/` remains the authoritative owner of reservations,
processes, state and the Unix socket. Blood proposes admissions from immutable
snapshot generations and serves the CLI protocol client.

## Build and test

Run from `core/blood`:

```sh
blood check
blood test --engine native
blood build hope_policy.main -o policy/hope-policy
blood build hope_cli.main -o cli/hope
```

Observed on this checkout (macOS arm64, `blood 0.0.23 (#d1b78d0b)`):

```text
$ blood check
ok: check
$ blood test --engine native
ok listed=0 picked=39 executed=39 passed=39 failed=0 skipped=0 refused=0
$ blood build hope_policy.main -o policy/hope-policy
ok: built hope_policy.main -> policy/hope-policy
$ blood build hope_cli.main -o cli/hope
ok: built hope_cli.main -> cli/hope
```

Per-package tests can be run with `blood test planner --engine native`,
`blood test scheduler --engine native`, `blood test policy --engine native`
and `blood test cli --engine native`.

## Planner (`hope_planner`)

Input is `Demand { framework, variant, declared_memory_bytes, declared_cpu_units,
declared_disk_bytes }`; output is `Estimate.Known { memory_bytes, cpu_units,
disk_bytes }` or `Estimate.Unknown`.

Documented formula (provisional and unvalidated, no fake measured precision):

- Recognised frameworks (case-insensitive): `react-native` (`reactnative`, `rn`),
  `expo`, `android-gradle` (`gradle`, `android`), `flutter`, `kotlin`.
  Any other framework yields `Estimate.Unknown`.
- Baseline when a declared value is absent or zero: memory 2 GiB, CPU 2 units,
  disk 2 GiB.
- Variant margins:
  - `debug`: memory x5/4, disk x3/2, CPU +0
  - `release`: memory x3/2, disk x2, CPU +1
  - `profile`: memory x5/4, disk x3/2, CPU +1
  - unknown variant: memory x3/2, disk x2, CPU +1
- Memory is rounded up to 16 MiB, disk up to 64 MiB, CPU is at least 1.
- `Estimate.Unknown` means the scheduler must run the workload alone
  (conservative single-session policy).

## Scheduler (`hope_scheduler`)

Pure `schedule(snapshot, candidates) -> Vec<Proposal>`, plus pure helpers:

- Priority weights (provisional): `low=1`, `normal=2`, `high=4`, `critical=8`.
- Dominant share in permille: `max(memory_share, cpu_share, io_share_permille
  if provided)`, where shares are `part * 1000 / capacity` capped at 1000.
- Aging boost: `min(age_ms * 1000 / 300000, 1000)` permille. Effective weight is
  `priority_weight * (1000 + age_bonus_permille)`; score is
  `dominant_share_permille * 1_000_000 / effective_weight` (lower wins).
  Ties: older `age_ms`, then higher priority, then `session_id` ascending.
- Admission matrix from snapshot `admission` plus governor-equivalent heavy
  classification using `snapshot.heavy_memory_percent` (default 25, clamped
  1..=100; memory demand above that percent of memory capacity, or memory
  capacity unknown; CPU demand > half CPU capacity):
  - light allowed iff `admission.light == allowed`
  - heavy allowed iff `admission.heavy == allowed`, or `reduced` and
    `heavy_reservations == 0`; `closed` blocks heavy, `closed` light blocks all.
- Bounded backfill: the oldest individually feasible candidate has its demand
  reserved while ranking earlier candidates; a candidate that would leave less
  than that reservation is skipped, so the oldest feasible job is not starved.
  Cumulative planned memory, CPU and disk never exceed snapshot available
  capacity; candidates that do not fit are skipped.
- Unknown demand (`memory_bytes == 0`) is eligible only when
  `active_reservations == 0` and `heavy_reservations == 0`; it is proposed alone
  with all available memory (and available CPU when its CPU demand is zero), or
  skipped when capacity is unknown/zero or pressure blocks it. If it is the
  oldest feasible candidate, the snapshot emits only that exclusive proposal.
- Every proposal carries `snapshot_generation = snapshot.generation`;
  `proposal_is_fresh(proposal, current_generation)` detects stale proposals.
- `candidate_id` defaults to `blood-policy-<session_id>-<generation>` unless a
  candidate supplies one.

Tests cover fairness, aging, bounded backfill, capacity/never-exceed, stale
generation, unknown-once, pressure matrix and oscillation, missing capacity,
optional io share and heavy thresholds.

## Policy worker (`hope_policy`)

Binary: `policy/hope-policy`. Framed stdio protocol v1: 4-byte unsigned
big-endian length + UTF-8 JSON body, max 1 MiB (`MAX_FRAME_BYTES`). The worker
keeps serving sequential requests until EOF or `shutdown`.

Requests and responses:

```json
{"version":1,"request_id":"r1","method":"hello","params":{}}
{"version":1,"request_id":"r1","result":{"worker":"blood-policy","protocol":1}}

{"version":1,"request_id":"r2","method":"policy.propose","params":{
  "snapshot": { "generation": 9, "pressure": "normal",
    "admission": {"light":"allowed","heavy":"allowed","maintenance_deferred":false},
    "heavy_memory_percent": 25,
    "capacity": {"memory_bytes":1000,"cpu_units":10,"memory_cap_bytes":null},
    "reserved_memory_bytes":0,"reserved_cpu_units":0,
    "available_memory_bytes":1000,"available_cpu_units":10,
    "disk_available_bytes":1000,"disk_capacity_bytes":1000,
    "active_reservations":0,"heavy_reservations":0 },
  "candidates": [
    {"session_id":"s1","priority":"high","age_ms":0,"memory_bytes":100,
     "cpu_units":1,"disk_bytes":10}
  ]}}
{"version":1,"request_id":"r2","result":{"proposals":[
  {"snapshot_generation":9,"candidate_id":"blood-policy-s1-9",
   "session_id":"s1","memory_bytes":100,"cpu_units":1,"disk_bytes":10}]}}

{"version":1,"request_id":"r3","method":"shutdown","params":{}}
{"version":1,"request_id":"r3","result":{"shutdown":true}}
```

Optional candidate fields accepted: `candidate_id` (string or null) and
`io_share_permille` (unsigned integer or null). Unknown candidate fields are
ignored.

Error responses use `{"version":1,"request_id":"...","error":{"code":"HOPE_...","message":"..."}}`:

- `HOPE_REQUEST_INVALID` for valid envelopes with invalid/missing policy params
  (worker keeps serving).
- `HOPE_UNKNOWN_METHOD` for unsupported methods (worker keeps serving).
- `HOPE_PROTOCOL_MISMATCH` for a valid envelope with `version != 1`; it writes the
  error response then stops with exit code 1 (fail closed).
- `HOPE_FRAME_TOO_LARGE` for a proposal response that would exceed 1 MiB.

Malformed/oversized frames exit non-zero fail-closed before dispatch (stderr
diagnostic, no response): zero length, length > 1 MiB, truncated header/body,
invalid UTF-8/JSON. A clean EOF at a frame boundary exits 0.

Observed worker checks (run from `core/blood`):

- valid sequential `hello` -> `policy.propose` -> `shutdown`: exit 0 with three
  framed responses; `shutdown` returns `{"shutdown":true}` and exits 0.
- persistent loop: unknown method followed by `hello` on one process returns
  `HOPE_UNKNOWN_METHOD` then a successful `hello` (exit 0); invalid
  `policy.propose` followed by valid `policy.propose` and `shutdown` keeps
  serving and exits 0.
- bad version 2: `HOPE_PROTOCOL_MISMATCH` frame, exit 1.
- malformed JSON, oversized declared length (1048577), zero length, truncated
  header (`0000`), truncated body, invalid UTF-8: exit 1 with diagnostics.

No Blood stdlib blocker was found: persistent framing works with
`std.sys.Stdio.read_in_max` in an exact-length loop over small `Bytes` buffers
(there is no `read_exact` in the stdlib, so the worker implements the bounded
loop itself).

## CLI (`hope_cli`)

Binary: `cli/hope`. Build command: `blood build hope_cli.main -o cli/hope`.

Socket selection precedence:

1. `--socket PATH`
2. `--home DIR` -> `DIR/run/coordinator.sock`
3. `$HOPE_HOME` -> `$HOPE_HOME/run/coordinator.sock`
4. `$HOME` -> `$HOME/.hope/run/coordinator.sock`

Commands implemented per `docs/CLI-SPEC.md`:

```sh
hope doctor
hope info
hope status
hope analyze [--workspace PATH] [--framework NAME]
hope plan [--apk|--aab] [--variant V|--debug|--release] [--flavor F] \
          [--framework NAME] [--workspace PATH] [--explain]
hope build [--apk|--aab] [--variant V] [--flavor F] [--mode eco|balanced|turbo] \
           [--priority low|normal|high|critical] [--workspace PATH] \
           [--auto-cancel-on-critical]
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
hope top|tui|monitor [--refresh-ms N] [--once] [--no-color]
hope cache stats|clear
```

- `doctor` connects, performs `hello`, calls `governor.snapshot` and
  `toolchain.report`, and prints one JSON object to stdout.
- `info` returns `{ok, kind:"info", socket, hello, governor, toolchain}`;
  `status` returns the `report.get` summary.
- `plan` / `analyze` call read-only `project.plan` (same adapter + toolchain
  planning as `build`, no session created); `--debug`/`--release` select
  variant and `--project` is accepted as an alias for `--workspace`.
- `sessions inspect` is `report.get` for a session; `sessions wait` polls
  `session.status` and exits with the build terminal contract (0/4/5/6).
- `governor status`/`pressure` are aliases for `governor snapshot`.
- `scheduler status` prints the summary; `scheduler queue` lists QUEUED
  sessions; `scheduler inspect`/`explain` print the session report.
- `logs` prints the latest or `--session` report (bounded logs/events) and
  `--follow` repeats at 1s; `--tail N` is validated and the coordinator's
  bounded log view is returned (server already caps at `log-max-lines/bytes`).
- `toolchain ...` returns `toolchain.report`; `hardware` wraps
  `governor.snapshot` under its `view` label.
- `daemon ping/status/inspect` report coordinator reachability/hello/info;
  `daemon start` spawns a detached coordinator (detected SDK + policy worker,
  long idle grace); `daemon stop` sends SIGTERM to the hello-reported pid and
  waits for the socket to disappear; `daemon restart` returns one merged JSON
  object with `stopped`, `started`, `pid`, `socket`, `stop`, `start`.
- `verify PATH` / `artifacts verify PATH` call `artifact.verify` (official
  `apksigner`/`jarsigner`); verification rejection exits 5, missing toolchain 3.
- Extended P1/P2 commands are parsed by the Blood CLI and executed by the Rust
  `hope-admin` helper (`HOPE_ADMIN_BIN`, repo build, or PATH): `adapters`,
  `projects`, `config`, `artifacts`, `recovery`, `security`, `completion`,
  `update`, `experimental`, `profile`, plus extra subcommands on `sessions`,
  `governor`, `scheduler`, `hardware`, `cache`, `toolchain`, `daemon`, `logs`,
  and `benchmark`. Read-only queries use SQLite read-only; mutations call
  coordinator IPC (`session.set_priority`, `events.prune`, `recovery.cleanup`,
  `cache.gc`, `governor.reset`). Local config/projects files are private JSON
  under the Hope home.
- `build --auto-cancel-on-critical` stores the session opt-in flag for the
  coordinator's Critical-pressure low-priority auto-cancel policy; it has no
  effect unless the coordinator runs with `--critical-autocancel-grace-ms > 0`.
- `build` submits `session.submit` with canonical/absolute workspace (default
  current directory), artifact (default `apk`), priority, mode and optional
  variant. Foreground mode polls `session.status` every 200 ms until terminal.
  Ctrl-C (SIGINT/SIGTERM) sends `session.cancel` for that session and exits 6.
  Terminal `SUCCEEDED` prints final status JSON and exits 0; `FAILED` prints
  status and exits 4 (or 5 when events indicate verification failure:
  `HOPE_VERIFY_FAILED`, reason/type containing verification failure, or
  stage/phase `verify`); `CANCELLED` prints status and exits 6.
- `sessions list|pause|resume|cancel` map to the corresponding protocol methods
  and print result JSON.
- `doctor` calls `hello`, `governor.snapshot` and `toolchain.report`, and prints
  coordinator/policy state plus Android SDK/build-tools, JDK version/major,
  Gradle and optional Flutter versions/compatibility (read-only probes).
- `report ID` calls `report.get`; `--format json` (default) prints the raw result
  JSON, `--format text` prints stable `key value` lines plus event list.
- `governor snapshot` calls `governor.snapshot` and prints result JSON.
- `governor set` calls `governor.set` and prints result JSON. At least one of
  `--max-memory SIZE`, `--cpu-cap-units N`, `--safety-reserve SIZE`,
  `--disk-reserve SIZE` is required; sizes accept binary units (`KiB`, `MiB`,
  `GiB`, optional `B`) or plain bytes. `--max-memory` and `--cpu-cap-units`
  must be > 0; reserves may be 0. Invalid values exit 2 before connecting;
  coordinator rejection (e.g. capacity below active reservations) returns
  `HOPE_REQUEST_INVALID`, which maps to CLI exit 2. Updates are runtime-only,
  preserve active reservations, and are not persisted across coordinator restarts.
- `benchmark [flags]` invokes `benchmarks/harness.py` with Python 3, prints the
  harness JSON to stdout and diagnostics to stderr, and passes harness exit
  codes through (2 usage, 3 environment, 4 build/artifact failure). `--dry-run`
  prints the benchmark plan without SDK/Gradle access. See
  `benchmarks/README.md`.
- `cache stats` / `cache clear` call `cache.stats` / `cache.clear` and print
  JSON; the cache is enabled only when the coordinator starts with
  `--cache-max-mb N > 0` (default disabled) and stores verified artifact bytes
  keyed by declared inputs without bypassing Gradle.
- `top [--refresh-ms N] [--once] [--no-color]` launches the Rust OpenTUI
  `hope-top` binary with inherited stdio (lookup: `HOPE_TOP_BIN`, repo target
  builds, `PATH`); it displays live coordinator state across 1-8 panels (see
  `core/rust/crates/top/README.md`), supports keyboard navigation and confirmed
  cancellation/cache clear, and prints one plain snapshot on `--once`/non-TTY.
  Build `hope-top` after running `./scripts/fetch-opentui.sh` once. Exit codes
  follow the child (2 usage, 3 connect/environment, 7 coordinator); TUI failure
  never cancels or stops coordinator builds.
- Secret-looking flags (containing password/passwd/secret/token/keystore/
  storepass/keypass/signing-key/api-key/private-key) are rejected before
  dispatch with exit 2. Signing secrets are never accepted as CLI arguments.

Output/exit contract:

- stdout carries machine-readable JSON (or explicit `report --format text`
  output); diagnostics go to stderr.
- Exit codes: 0 success, 2 usage/unsupported, 3 environment/connect failure or
  unsupported project/toolchain, 4 build failure, 5 verification, 6 cancellation,
  7 coordinator/protocol failure or other coordinator-reported errors.
- Requests use unique `request_id`s including pid, wall-clock stamp and a
  monotonic nanos suffix; responses are validated for version 1, matching
  `request_id`, and exactly one of `result`/`error` before use.

## Observed verification summary

- `blood check` and `blood test --engine native`: 39/39 tests pass.
- Policy worker framed checks listed above: all passed/rejected as documented.
- CLI against absent socket: `hope doctor` prints reachability diagnostic to
  stderr and exits 3.
- Real integration (Rust coordinator at
  `core/rust/target/debug/hope-coordinator --policy-worker
  core/blood/policy/hope-policy`, fake SDK/JDK/verifiers from `fixtures/`,
  temp copy of `rn-expo-app` / `rn-expo-flavored`):
  - `hope doctor`: exit 0, `ok=true`, `hello.policy = {engine:"blood-policy",
    healthy:true}`, platform `macos`, governor capacity memory 2013265920
    (1920 MiB), CPU 8, heavy_memory_percent 25.
  - `hope governor snapshot`: exit 0. Feeding the real snapshot plus a
    coordinator-style unknown-demand candidate (60% of capacity =
    1207959552 bytes) to `policy/hope-policy` produced
    `{"proposals":[{"snapshot_generation":0,"candidate_id":"blood-policy-s-real-0",
    "session_id":"s-real","memory_bytes":1207959552,"cpu_units":1,"disk_bytes":0}]}`
    and `shutdown` returned `{"shutdown":true}`, exit 0.
  - `hope build --apk` on `rn-expo-app`: exit 0, state `SUCCEEDED`, transitions
    `QUEUED -> RESERVED -> RUNNING -> VERIFYING -> SUCCEEDED`, reservation null,
    `artifact.verification.verified=true` (`apksigner`, `app-release.apk`).
  - `hope build --aab` on `rn-expo-app`: exit 0, state `SUCCEEDED`,
    `artifact.verification.verified=true` (`jarsigner`, `app-release.aab`).
  - unsigned fixture (`.fixture-unsigned`): exit 5, state `FAILED`,
    `artifact.verification.code=HOPE_VERIFY_FAILED`, never `SUCCEEDED`.
  - failing Gradle fixture (`.fixture-fail`): exit 4, state `FAILED`,
    `error_code=HOPE_BUILD_FAILED`, exit_code 1, reservation null.
  - slow fixture (`.fixture-slow`): reached `RUNNING`, SIGINT sent
    `session.cancel`, exit 6, state `CANCELLED`, `cleanup.confirmed=true`.
  - `hope report <sid> --format json|text` and `sessions list` rendered the
    session, events, logs and final states.
  - `rn-expo-flavored`: without `--flavor` exit 3 with `HOPE_UNSUPPORTED_PROJECT`;
    with `--flavor free` exit 0, `SUCCEEDED`, artifact
    `android/app/build/outputs/apk/free/release/app-free-release.apk`.
  - Coordinator log showed the configured policy worker; after SIGTERM the
    coordinator exited 0 and its worker process exited.
- CLI against a mock Unix socket coordinator (earlier pass): build success exit
  0, build failure exit 4, verification failure exit 5, Ctrl-C cancellation exit
  6, malformed coordinator response exit 7; `doctor`, `sessions pause`, `report
  --format text`, `governor snapshot` all produced expected JSON/text.

## Limits and notes

- The Rust coordinator now runs the Blood policy worker over framed stdio and
  executes builds through adapters/verifiers; this pass verified
  `policy.engine = "blood-policy"` with proposals admitted to `SUCCEEDED`.
- The CLI connects to an existing coordinator; it does not start one.
- Proposal batches share one snapshot generation; the coordinator applies
  proposals sequentially and re-plans, so a batch with multiple fitting jobs may
  see later proposals rejected as stale by the governor (expected protocol
  behavior; no state corruption).
- Planner constants and priority weights are provisional heuristics, not
  benchmarked measurements.
- Verification-failure classification (exit 5) is based on session status
  events as documented above until the Rust report schema adds an explicit
  verification error code.
- Blood 0.0.23 has no `read_exact`; exact reads are bounded loops. Persistent
  framed loops were verified for sequential requests; concurrent clients are the
  coordinator's responsibility.
- `hope benchmark` delegates to the repository harness (requires Python 3 and
  the harness path from the repository root or `HOPE_BENCHMARK_HARNESS`);
  `hope top` requires the `hope-top` binary from the Rust workspace (or
  `HOPE_TOP_BIN`/`PATH`).
- `governor set` changes in-memory caps only; it does not persist across
  coordinator restarts (CLI flags/defaults apply again).
