# Hope Rust core (H03–H12)

Local-first per-user build orchestration core for Hope. This workspace implements the
Rust side of the coordinator, execution pipeline, adapters, artifact verification and cache
layer described in `docs/CORE.md`, `docs/SPEC.md`, `docs/TRD.md`,
`docs/RESOURCE-GOVERNOR.md`, `docs/RECOVERY-ARCH.md`, `docs/SECURITY.md`,
`docs/IPC-PROTOCOL.md`, `docs/DATABASE-DESIGN.md`, `docs/SCHEDULER-ALGORITHM.md` and
`docs/SPEC-TASK.md`:

- **H03** singleton coordinator (per-user OS file lock, private dirs, idle shutdown)
- **H04** versioned local IPC over a Unix domain socket (protocol/handler layer)
- **H05** macOS telemetry with capability detection and honest `null` unknowns
- **H06** process supervision (no shell, process group, start identity, scoped cancellation)
- **H07** atomic resource governor (reservations, capacity, pressure hysteresis, stale snapshot rejection)
- **State journal** (SQLite schema, migrations, WAL validation, monotonic events, startup recovery)
- **H08–H12** orchestration engine: policy worker protocol + bounded fallback, queued admission,
  build execution through the process supervisor, bounded/redacted logs, artifact discovery and
  verification, profile sampling, recovery-aware cancellation
- **H15 adapters**: RN/Expo, Flutter and Kotlin Android read-only detection and plan mapping,
  **artifact verification** (apksigner/jarsigner) and **BLAKE3 content-addressed cache** primitives

## Crates

| Crate | Path | Responsibility |
|---|---|---|
| `hope-ipc` | `crates/ipc` | 4-byte BE length + UTF-8 JSON framing (max 1 MiB), protocol v1 messages, Unix socket server, blocking client helper, bounded event bus |
| `hope-telemetry` | `crates/telemetry` | macOS `sysctl` / `host_statistics64` / `statfs` sampling; capabilities; unknown fields; non-macOS honest stub |
| `hope-process` | `crates/process` | `OwnedProcess` spawn (argv only, own process group), process identity (pid + start time), descendants (pgid ∪ parent chain), graceful-then-SIGKILL cancellation, `terminate_owned` for recovery |
| `hope-governor` | `crates/governor` | Capacity computation, atomic `try_reserve(job, snapshot_generation)`, single-use release, pressure state machine (Normal/Elevated/High/Critical) with hysteresis + dwell |
| `hope-state` | `crates/state` | SQLite journal (`sessions`, `events`, `reservations`, `processes`, `profiles`, `cache_entries`, `leases`), migrations via `user_version`, session state machine, recovery reconciliation, private-filesystem helpers |
| `hope-adapters` | `crates/adapters` | Read-only RN/Expo, Flutter and Kotlin project detection, toolchain resolution (SDK/JDK/wrappers/verifiers/Flutter), build plan mapping, before/after artifact discovery |
| `hope-artifact` | `crates/artifact` | APK verification via `apksigner verify --verbose` and AAB verification via `jarsigner -verify -strict` (unsigned markers rejected), tool resolution, bounded timeout |
| `hope-cache` | `crates/cache` | BLAKE3 key derivation/content digests over canonical JSON, private CAS (staging + atomic rename + verify), singleflight inserts, leases, pressure-gated LRU eviction, orphan staging recovery |
| `hope-coordinator` | `crates/coordinator` | Library (`Core` handler, admission boundary, config, singleton lock, signals, `Engine` execution pipeline, policy worker client, log/redaction store) + `hope-coordinator` binary + `hope-client` helper |

Build toolchain used: `rustc 1.100.1` / `cargo 1.100.1` (stable). Dependencies are minimal and
pinned in the workspace `Cargo.toml`: `serde`, `serde_json`, `libc`, `rusqlite` (bundled SQLite),
`tempfile` (tests only). No async runtime, no framework.

## Build and test

```sh
cd core/rust
cargo build
cargo test
```

Targeted runs:

```sh
cargo test -p hope-governor            # reservation/pressure race tests
cargo test -p hope-process             # supervision/cancellation tests
cargo test -p hope-state               # journal + recovery tests
cargo test -p hope-ipc                 # framing/socket/abuse tests
cargo test -p hope-artifact             # verifier fixtures: accept/reject/missing/timeout/self-signed warnings
cargo test -p hope-adapters             # detection/plan/discovery against fixture projects
cargo test -p hope-cache                # CAS, concurrency, leases, eviction, recovery
cargo test -p hope-coordinator --test core    # in-process handler tests
cargo test -p hope-coordinator --test engine  # execution pipeline, policy worker, cancel/recovery, logs
cargo test -p hope-coordinator --test daemon  # real binary: IPC, policy CLI flags, SIGTERM/crash recovery, logs
```

End-to-end harnesses (build the binaries, drive a real coordinator over the socket, fake
toolchain fixtures only; `e2e_full.sh` also needs the Blood CLI/policy worker):

```sh
./tests/e2e_core.sh   # Rust coordinator + socket IPC + fake policy workers
./tests/e2e_full.sh   # real Blood policy worker + Blood CLI + RN/Expo/Flutter/Kotlin fixtures
./tests/e2e_real_toolchain.sh # real Android SDK/JDK/Gradle builds (see tests/REAL_TOOLCHAIN_SMOKE.md)
```

Tests run unprivileged on macOS and use `tempfile` directories; no root, no network and no real
Android SDK/JDK/Gradle/Flutter needed. Test fixtures live in `fixtures/` (fake `android/gradlew`,
fake root Kotlin `gradlew`, `fake-flutter`, fake `apksigner`/`jarsigner`/SDK/JDK,
`valid_worker.py`, `stale_worker.py`, `crash_worker.py`). Tests copy fixtures into temporary
directories so fixtures are never mutated.

## Running the coordinator

```sh
cargo run -p hope-coordinator -- --home /tmp/hope-home
cargo run -p hope-coordinator --bin hope-client -- --home /tmp/hope-home hello
cargo run -p hope-coordinator --bin hope-client -- --home /tmp/hope-home session.list '{}'
```

- Default home: `$HOPE_HOME` or `$HOME/.hope`. Directory layout:
  - `<home>/run` (0700), `<home>/run/coordinator.sock` (0600), `<home>/run/coordinator.lock` (0600)
  - `<home>/state` (0700), `<home>/state/journal.db` (0600)
- Singleton (H03): `flock(LOCK_EX | LOCK_NB)` on `<home>/run/coordinator.lock`. The lock file is
  opened with `O_NOFOLLOW`, must be a regular file owned by the current user, and is written with
  the holder pid for diagnostics. It is never unlinked on drop (unlinking a held `flock` file
  would let a second process lock a new inode). The kernel releases it on exit or crash.
  A second coordinator exits with code `3` and prints
  `HOPE_COORDINATOR_ALREADY_RUNNING: coordinator already running (pid N) at <socket>; lock ... is held`.
  The lock is acquired before the socket is bound, so concurrent startup has exactly one winner.
- Stale sockets: after acquiring the lock, an existing path at the socket location is removed only
  if it is a real socket. Symlinks/regular files are refused (exit 1) and never unlinked.
- Idle shutdown: when there are zero non-terminal sessions and no request/connection activity for
  `--idle-grace-ms` (default 60000, TRD T-07 initial 60s), the coordinator stops accepting, removes
  the socket, closes the journal and releases the lock. Any request or accepted connection resets
  the timer; active sessions always block shutdown. `SIGTERM`/`SIGINT` also trigger clean shutdown.
- Exit codes: `0` clean shutdown, `1` startup/runtime error, `2` usage error, `3` already running.

Flags (`--help` prints the full list): `--home`, `--socket`, `--idle-grace-ms`,
`--cancel-grace-ms`, `--cancel-kill-wait-ms`, `--telemetry-interval-ms` (0 disables),
`--memory-cap-mb`, `--safety-reserve-mb`, `--cpu-cap-units`, `--disk-reserve-mb`,
`--partial-frame-timeout-ms`, `--write-timeout-ms`, `--events-bus-capacity`,
`--android-sdk`, `--jdk-home`, `--apksigner`, `--jarsigner`, `--flutter` (toolchain overrides;
env `ANDROID_HOME`/`ANDROID_SDK_ROOT`/`JAVA_HOME`/`HOPE_FLUTTER` and `local.properties` are still
honored, explicit flags win), `--policy-worker` (executable speaking
`protocol/policy-worker-v1.md`),
`--policy-fallback-on-worker-failure`, `--policy-timeout-ms` (default 2000),
`--policy-max-retries` (default 3), `--verification-timeout-ms` (default 30000),
`--log-max-lines` (default 400), `--log-max-bytes` (default 65536).

`hope-client [--socket PATH | --home DIR] [--events N] [--timeout-ms MS] <method> [params-json]`
performs `hello` and one request; `events.subscribe` additionally prints up to `N` streamed events.

## IPC protocol (v1)

Wire format and limits per `docs/IPC-PROTOCOL.md` and `docs/SECURITY.md`:

- Unix domain socket only (no TCP listener), in a private 0700 directory, socket mode 0600.
- Peer credentials checked on every connection (`getpeereid` on macOS, `SO_PEERCRED` on Linux);
  connections whose peer euid differs from the server euid are closed.
- Frame: 4-byte unsigned big-endian length + UTF-8 JSON payload, max 1 MiB (`MAX_FRAME_BYTES`).
  Zero-length frames and lengths above the limit are rejected from the header alone, before any
  payload is read/allocated, and before dispatch. Invalid JSON/UTF-8 is rejected before dispatch;
  the error response uses `request_id: ""` and the connection closes (fail closed).
- Requests: `{"version":1,"request_id":"...","method":"...","params":{...}}`.
  Responses: `{"version":1,"request_id":"...","result":{...}}` or with `"error":{"code","message","data"?}`.
  Events: `{"version":1,"session_id":str|null,"sequence":N,"type":"...","payload":{...}}`.
  A response carries exactly one of `result` or `error`.
- Version: `request.version != 1` → `HOPE_PROTOCOL_MISMATCH`, error response, connection closes.
  Before a successful `hello`, other methods return `HOPE_HANDSHAKE_REQUIRED`.
- Idempotency: responses to successful non-`hello`, non-streaming requests are cached by
  `(peer uid, request_id)` in a bounded FIFO (`idempotency_capacity`, default 256); duplicates
  return the cached response without re-executing. `session.submit` additionally dedupes durably by
  `request_id` in SQLite (survives restart and cache eviction) and returns the existing session.
- Partial frames: a connection that stalls mid-frame is closed after `partial_frame_timeout`
  (default 5 s). Idle connections at a frame boundary are left open. Socket writes time out after
  `write_timeout` so a slow client cannot pin a thread.
- Events: bounded per-subscriber queues (`events_bus_capacity`, default 64). Publishing never
  blocks; a lagging subscriber is dropped (disconnected) and reconnects via `last_seq`/snapshot.
- Events replay/reconnect (`events.subscribe` params `last_seq?`, `session_id?`):
  - no `last_seq` → response carries `snapshot: {sessions, governor, latest_seq}`; live events follow.
  - `last_seq` → backlog events with `seq > last_seq` are pushed after the response, then live
    events. Filters apply to both backlog and live. If more than 512 events are pending (gap), or
    the client is ahead of the journal, `gap: true` and a fresh `snapshot` is returned instead of
    a partial backlog.

Methods implemented by `Core`: `hello`, `session.submit`, `session.list`, `session.status`,
`session.pause`, `session.resume`, `session.cancel`, `governor.snapshot`, `report.get`,
`events.subscribe`. Error codes used include `HOPE_PROTOCOL_MISMATCH`, `HOPE_PARSE_ERROR`,
`HOPE_FRAME_TOO_LARGE`, `HOPE_FRAME_INVALID`, `HOPE_HANDSHAKE_REQUIRED`, `HOPE_REQUEST_INVALID`,
`HOPE_UNKNOWN_METHOD`, `HOPE_SESSION_NOT_FOUND`, `HOPE_INVALID_STATE`, `HOPE_WORKSPACE_BUSY`,
`HOPE_UNSUPPORTED_PROJECT`, `HOPE_TOOLCHAIN_MISSING`, `HOPE_BUILD_FAILED`, `HOPE_VERIFY_FAILED`,
`HOPE_BUDGET_INSUFFICIENT`, `HOPE_PRESSURE_WAIT`, `HOPE_STALE_SNAPSHOT`, `HOPE_CAPACITY_UNKNOWN`,
`HOPE_POLICY_UNAVAILABLE`, `HOPE_CANCELLED`, `HOPE_INTERNAL`. See `protocol/ipc-v1.md` for the
complete contract, result shapes and events.

`session.submit` params: `workspace` (absolute path; canonicalized; must be a readable/writable
directory), `artifact` (`apk` or `aab`), optional `priority` (`low|normal|high|critical`, default
`normal`), optional `framework` (`auto|expo|react-native|rn-expo`), `variant` (default `release`),
`flavor` (required when the project declares `productFlavors`), `mode`, `toolchain_fingerprint`.
The canonical workspace string is the `workspace_id` / workspace lock key; a second non-terminal
session on the same workspace is rejected with `HOPE_WORKSPACE_BUSY` (no output-directory
isolation is implemented yet, so the lock is exclusive). Submit runs read-only adapter detection
and toolchain resolution **before** creating a session (`HOPE_UNSUPPORTED_PROJECT` /
`HOPE_TOOLCHAIN_MISSING`), then stores the resolved plan (`adapter`, `task`, `variant`, `flavor`,
`profile_fingerprint`, `application_id`, `abis`) in the session spec and journals
`SUBMITTED → VALIDATING → QUEUED`. `session.status` and per-session `report.get` include
`logs: {lines, bytes, total_lines, truncated}` (bounded, sanitized, secrets redacted).

`session.pause` is only valid for `QUEUED` sessions (idempotent when already `PAUSED`);
`PAUSED` means "no new admission", not SIGSTOP. `session.resume` moves `PAUSED → QUEUED`.
`session.cancel` is idempotent once `CANCELLED`; for an actively supervised build it transitions
to `CANCELLING`, sets the build's cancel flag and waits (bounded) for the build worker to
terminate only owned, identity-verified process trees, release the reservation and finalize as
`CANCELLED` (cleanup confirmed) or `FAILED` (`reason: cleanup_unconfirmed`). The result includes
`cleanup: CancelCleanup`. Non-engine/reserved edge cases use the synchronous reconcile path.
Terminal `SUCCEEDED`/`FAILED` sessions cannot be cancelled; a race where the build finished
before cancellation takes effect returns `HOPE_INVALID_STATE`.

## Telemetry (H05)

`hope_telemetry::sample(disk_path)` returns `TelemetrySnapshot` with per-field `Option` values:

- macOS sources: `sysctl hw.memsize`, `hw.pagesize`, `hw.logicalcpu`, `getloadavg`,
  `kern.memorystatus_vm_pressure_level` (1 → `normal`, 2 → `warning`, 4 → `critical`; any other
  raw value maps to `null` while `pressure_raw` keeps the raw number), `vm.swapusage`,
  `host_statistics64(HOST_VM_INFO64)` page counts, and `statfs` for disk capacity.
- `available_bytes` is a reclaimable estimate: free + inactive + purgeable + speculative pages,
  clamped to total. It is not a hard limit and no universal RAM cap is promised.
- `capabilities` flags record which probes worked. Every failed/unavailable field is `null` and
  its dotted name is listed in `unknown_fields`; values are never fabricated as zero.
- Non-macOS behavior in this build: an honest stub — all platform values `null`, all capability
  flags `false`, and a note that Linux procfs/PSI support is H17. There is no fake data.
- Capability detection is tested on macOS for real values plus an unreadable disk path that
  reports `null`/unknown (not 0).

## Process supervision (H06)

- `OwnedProcess::spawn(SpawnSpec)` runs `Command::new(program).args(argv)` directly — no shell
  ever parses arguments — with stdin `/dev/null`, configurable stdout/stderr mode, and
  `process_group(0)` so the child leads its own process group.
- Start identity: pid + start time (`proc_pidinfo(PROC_PIDTBSDINFO)` on macOS:
  `pbi_start_tvsec * 1e6 + pbi_start_tvusec`; `/proc/<pid>/stat` starttime ticks on Linux).
  Stored/encoded as `v1:<pid>:<start_time_us>`.
- Descendants: process-group members ∪ recursive parent-chain descendants while the root identity
  is verified. Recorded in `OwnedProcess::refresh_descendants()`.
- Cancellation (`cancel(graceful)` / `terminate_owned(identity, pgid, graceful, kill_wait)`):
  1. Rescans descendants; sends SIGTERM to the group when allowed, plus individually verified
     escaped descendants (e.g. a child that called `setpgid`); otherwise signals only individually
     verified processes.
  2. Waits up to `graceful` for all owned identities to be gone (reaping the `Child` handle).
  3. If anything remains, sends SIGKILL the same way and waits up to `kill_wait`.
  4. Returns `CleanupReport` with `signaled_graceful`, `escalated`, `remaining` (unconfirmed
     cleanup), `exit_status`, `identity_mismatch`, `already_cleaned`, `notes`. A second `cancel`
     on a cleaned process returns `already_cleaned: true` with no signals. `Drop` performs a
     bounded best-effort cancellation so tests/processes do not leak.
- PID reuse guard: every signal target is re-verified against its recorded start identity
  immediately before `kill`. Group signalling (kill `-pgid`) is allowed only when the pgid equals
  the recorded root pid and the leader slot is either still our root identity or empty; if the pid
  was reused by an unrelated process, no group signal is sent and only individually verified
  descendants are touched. `terminate_owned` with a mismatched identity sends nothing and reports
  `identity_mismatch: true`.
- Unrelated processes (different process group/parentage) are never signalled. Tested.
- Known platform limit: macOS has no `pidfd`; identity check-then-signal has a small TOCTOU
  window. A descendant that both moves to a new session/group and outlives its parent before any
  scan cannot be attributed; such attribution gaps are disclosed rather than guessed.

## Resource governor (H07)

- Capacity formula (`docs/RESOURCE-GOVERNOR.md`):
  `budget = min(configured_memory_cap, physical_memory - non_build_demand)`;
  `capacity_bytes = budget - safety_reserve_bytes`.
  `non_build_demand_bytes` is supplied by the caller (coordinator estimates
  `total - available` at startup when no managed builds run); running managed reservations are
  tracked separately in `reserved_memory_bytes`, so managed memory is not subtracted twice.
  Unknown physical memory without a configured cap yields `memory_bytes: null` and admission fails
  closed with `HOPE_CAPACITY_UNKNOWN` (never a fake zero).
- CPU units capacity = `min(cpu_cap_units, detected_cores)` (or whichever is known); unknown CPU
  capacity fails closed for `cpu_units > 0` (`CpuCapacityUnknown`) and allows `cpu_units == 0`.
- Disk admission: `disk_capacity = disk_available - disk_reserve` from the latest telemetry.
  Reservations with `disk_bytes > 0` fail closed if disk capacity is unknown (`DiskUnknown`) or
  insufficient (`DiskInsufficient`). Disk is capability-aware headroom checked at reservation
  time, not a durable reservation and not a hard quota.
- `try_reserve(request, snapshot_generation)` is atomic under one mutex:
  validates demand (`memory_bytes > 0`), generation match (`HOPE_STALE_SNAPSHOT` with current
  generation), duplicate active job, pressure gating, memory, CPU and disk headroom; then records
  the reservation and bumps the generation. Failure changes nothing.
  `release`/`release_by_job` release exactly once; a second release returns `AlreadyReleased`
  and never decrements counters twice. A job id can be reserved again only after release.
- Generation bumps on: successful reserve, release, pressure-state change. Failed admissions and
  raw samples that do not change the pressure state do not bump it. Disk availability changes do
  not bump generation (revalidated at reservation time to avoid churn).
- Heavy classification: demand > `heavy_memory_percent` of memory capacity (default 25%) or
  `cpu_units * 2 > cpu_capacity`. Admission matrix:

  | Pressure | Light | Heavy | Maintenance |
  |---|---|---|---|
  | Normal | allowed | allowed | not deferred |
  | Elevated | allowed | reduced (only if no active heavy reservation) | not deferred |
  | High | allowed | closed | deferred |
  | Critical | closed | closed | deferred |

  Existing reservations are retained (non-preemptible) in all states. Optional cancellation of
  opted-in low-priority sessions after a grace period is a scheduler/policy concern and is not
  performed automatically by the governor.
- Pressure inputs: OS level (`MemoryPressureLevel`), available/total memory percentage thresholds
  (`<20%` Elevated, `<12%` High, `<6%` Critical by default), and swap growth between samples
  (`>=32 MiB` Elevated, `>=128 MiB` High by default). All thresholds are configurable in
  `PressurePolicy` (sample interval default 1000 ms, recovery default 10 stable samples,
  minimum dwell default 2 samples, tunable via benchmarks).
- Hysteresis: upward transitions need `min_dwell_samples` consecutive samples at the higher raw
  level and jump directly to that raw level. Downward transitions step one level and need
  `recovery_stable_samples` consecutive samples below the current state (and the dwell). Unknown
  sensors (all `None`) leave the state unchanged and report `unknown: true`.
- Tests cover capacity formula, unknown capacity, exact saturation, stale generations, double
  release, duplicate job ids, CPU/disk limits, ten-sample recovery, anti-flap oscillation, swap
  and available-memory derivation, class gating per state, concurrent same-generation admission
  (exactly one wins), concurrent saturation/release races, and release-by-job races.

## State journal and recovery

SQLite schema in `crates/state/src/lib.rs` matches `docs/DATABASE-DESIGN.md`:
`sessions(id, workspace_id, state, created_at, updated_at, generation)`, `events(session_id, seq,
type, payload_redacted, created_at)` with `UNIQUE(session_id, seq)` and `seq INTEGER PRIMARY KEY
AUTOINCREMENT` (monotonic, never reused after prune), `reservations(id, session_id, memory_bytes,
cpu_units, state)` with a partial unique index for one active reservation per session,
`processes(session_id, pid, start_identity, group_identity, ...)`, `profiles`, `cache_entries`,
`leases`, plus additive columns (`sessions.request_id UNIQUE`, `sessions.spec_json`,
`processes.id/state`, timestamps). Foreign keys are enabled on each connection.

- Single writer: one `Journal` owns the only `Connection`, behind a mutex; every write runs in
  `BEGIN IMMEDIATE` transactions. State transition + event insert, reservation insert + QUEUED →
  RESERVED, and reservation release + event are each single transactions.
- Schema version: `PRAGMA user_version`, currently 1. Fresh/older databases run migration v1 in a
  transaction; `user_version` newer than supported fails closed with `UnsupportedSchemaVersion`.
- Permissions: parent directory must be a real directory owned by the user, tightened to 0700;
  the database/lock files are opened with `O_NOFOLLOW`, verified regular + owned, mode 0600.
- WAL: enabled only when the journal's directory is on a local filesystem (`statfs` type
  allowlist: APFS/HFS/ext*/xfs/btrfs/tmpfs/zfs/overlay) and SQLite confirms `journal_mode=wal`;
  otherwise rollback journal (`DELETE`). In-memory journals report `memory`. `synchronous=FULL`.
- Session state machine enforced on transitions: terminal states (`SUCCEEDED`, `FAILED`,
  `CANCELLED`) have no outgoing transitions; `RUNNING → PAUSED` is rejected (PAUSED is no new
  admission, not SIGSTOP); every non-terminal state can be marked FAILED by recovery.
- Events: `session.created`, `session.state_changed` (payload includes `from`, `to`,
  `generation` and optional reasons), `session.interrupted`, `reservation.created`,
  `reservation.released`, `process.reconciliation`, `governor.pressure_changed`,
  `leases.expired`. Payloads are sanitized (no environment, tokens or secrets).
- Retention: default `DEFAULT_RETENTION_MS` = 30 days; coordinator prunes events older than that
  at startup (`Journal::prune_events`). Profiles/cache/leases helpers exist and are tested.
- Startup recovery (`hope_state::recovery::recover`), run before the coordinator binds its socket:
  1. Reconciles every `pending`/`running` process row against the OS: no identity → `pending_spawn_gap`
     (unconfirmed); undecodable identity → `unverifiable` (no signal); PID missing/zombie → `exited`;
     live identity equal → cancel with bounded grace/escalation (`terminated`, or `unconfirmed`
     with diagnostics if anything remains); live identity different → `identity_mismatch` (PID
     reuse, never signalled). Each outcome is journaled as `process.reconciliation`.
  2. Marks every non-terminal session `FAILED` with a `session.interrupted` event
     (`reason: coordinator_restart`) — interrupted work is never reported as success.
  3. Releases active reservations with `reservation.released` (`reason: recovery`).
  4. Removes expired leases and journals `leases.expired` when any were removed.
  Recovery is idempotent: a second run reports no work and appends no events. Unconfirmed
  cleanups are logged with a clear diagnostic by the coordinator at startup.

## Execution pipeline (H08–H10)

`Engine` (`crates/coordinator/src/engine.rs`) starts with the coordinator and runs the build
pipeline once a policy worker or fallback admits queued sessions:

1. **Scheduler loop**: gathers `QUEUED` sessions ordered by priority (`critical > high > normal >
   low`) then oldest; builds `PolicyCandidate`s with the profile peak (or `memory_bytes = 0`
   for unknown demand on the wire; `RustFallbackPolicy` uses an internal conservative estimate);
   asks the policy worker (or `RustFallbackPolicy`) for proposals; runs
   `validate_proposals`; applies each via `Core::apply_policy_proposal` (final governor authority,
   stale snapshots rejected); records `policy.proposal_rejected` events; spawns one supervised
   build worker per admitted session. Wakes on new submissions, cancellations and pressure changes.
2. **Build worker**: re-resolves the adapter plan from the session spec; snapshots pre-existing
   outputs; transitions `RESERVED → RUNNING` and journals the pending process row; spawns
   `android/gradlew` directly (argv only, `--console=plain --no-daemon`, cwd `android/`, toolchain
   env) inside its own process group; streams sanitized stdout/stderr into the bounded per-session
   log buffer; samples process-tree RSS periodically for profiling.
3. **Cancellation / exit**: cancellation and exit both go through `OwnedProcess::cancel_with`
   (SIGTERM to the verified group/descendants, bounded grace, SIGKILL escalation); confirmation is
   recorded on the process row and in `process.exited`; the reservation is released only after
   cleanup (or recorded as unconfirmed and the session fails). Non-zero exit fails with
   `HOPE_BUILD_FAILED` and `exit_code`.
4. **Discovery and verification**: only new/modified outputs (`discover_artifacts`) are accepted;
   none → `HOPE_BUILD_FAILED` + `artifact.discovery`. APKs are verified with
   `apksigner verify --verbose`; AABs with `jarsigner -verify -strict` plus rejection of unsigned
   output markers. Missing verifier → `HOPE_TOOLCHAIN_MISSING`; rejection/timeout →
   `HOPE_VERIFY_FAILED`; a SUCCEEDED session always has verified artifacts.
5. **Success**: `VERIFYING → SUCCEEDED` with artifact list, cleanup confirmation, peak RSS and
   duration; a profile is recorded in `profiles` keyed by the plan fingerprint
   (`rn-expo:1:<framework>:<appIdOrPackage>:<variant>:<flavor|->:<artifact>`).
6. **Shutdown / crash**: coordinator shutdown cancels every active build and waits bounded; a
   SIGKILL leaves orphaned children, and the next startup recovery terminates verified owned
   processes, marks non-terminal sessions `FAILED` with `session.interrupted`
   (`reason: coordinator_restart`) and records `process.reconciliation`.

Read-only adapters (`core/rust/crates/adapters/src/lib.rs`):

- `rn-expo`: `package.json` expo/react-native detection, `android/` + executable `android/gradlew`
  (symlink/non-executable rejected), `applicationId`, build types (default `release`/`debug` plus
  declared), `productFlavors`, `abiFilters`, `PlanRequest → assemble/bundle + <Flavor><Variant>`
  output directories.
- `flutter`: `pubspec.yaml` flutter marker + generated `android/` + `android/gradlew`; plans
  `flutter build apk|appbundle --release --no-pub [--flavor F]` via resolved Flutter executable
  (`--flutter`, `$HOPE_FLUTTER`, PATH). Release-only. Never runs `pub get` or prebuild.
- `kotlin`: single-app root Gradle project (`gradlew` + `settings.gradle(.kts)` +
  `app/build.gradle(.kts)`) with Android application and Kotlin plugin/sources; plans Gradle
  wrapper tasks exactly like RN/Expo, including product flavors/ABIs/applicationId.
- Auto-detection (`detect_project`) rejects ambiguous projects without explicit `framework`;
  all adapters never install/download toolchains or mutate project source.
 Logs are sanitized: control chars stripped, environment values of
secret-like names (`*SECRET*`, `*TOKEN*`, `*PASSWORD*`, `*API_KEY*`, … with length ≥ 6) and
configured extras replaced with `[REDACTED]`, lines bounded to 512 bytes, per-session buffer
bounded by `--log-max-lines` / `--log-max-bytes` (oldest lines dropped, `truncated: true`).

## Policy worker boundary (Rust fallback + Blood worker)

`hope_coordinator::policy::PolicyEngine` is a pure planner interface taking an immutable
`GovernorSnapshot` and candidates, returning proposals. Rust keeps final authority:
`validate_proposals` rejects malformed/unknown/duplicate/zero-memory/over-capacity/future-generation
proposals, and `Core::apply_policy_proposal` re-checks session state, workspace lock and the
governor's atomic generation check (`HOPE_STALE_SNAPSHOT`). Proposal rejections emit
`policy.proposal_rejected`.

- **External worker** (`policy_worker.rs`): spawned from `--policy-worker` (argv only, framed
  4-byte length JSON over stdin/stdout, stderr captured) with `hello` (`{"worker": name,
  "protocol": 1}`), `policy.propose`, and `shutdown`. Full contract in
  `protocol/policy-worker-v1.md`. Each request is bounded by `--policy-timeout-ms`; malformed
  frames/schema, EOF, crash or timeout closes admission (`policy.healthy = false`), emits
  `policy.worker_failed` and retries up to `--policy-max-retries` (consecutive failure count resets
  only after a successful `policy.propose`). After retry exhaustion: admission stays closed unless
  `--policy-fallback-on-worker-failure` was passed, in which case `RustFallbackPolicy` is installed
  (`policy.engine = "rust-fallback"`, `healthy = true`, `policy.fallback_activated` event).
- **Rust fallback** (`policy.rs`): deterministic priority-ordered admission under the same
  governor rules; profile-backed builds use their recorded peak estimate, unknown-demand builds
  use a conservative estimate (`min(cap, max(512 MiB, 60% of cap))`) and are admitted only when
  no other reservations are active (run alone), ending the batch. Pressure gates admission
  (Normal/Elevated/High/Critical with heavy-allow / maintenance-deferred behavior).

## Cache primitives (H16 basics)

`hope-cache` is a standalone BLAKE3 content-addressed store built on the journal's
`cache_entries` and `leases` tables: canonical-JSON key derivation, private 0700 object/staging
directories, staged write + fsync + digest re-verify + atomic rename (`0600`, first committed
writer wins), per-key singleflight insert, validation of keys (`[A-Za-z0-9_-]{1,128}`, no
traversal), tamper/truncation detection with invalidation (`DigestMismatch`), leases with expiry,
pressure-gated LRU eviction that skips leased entries, capacity enforcement and orphan-staging /
missing-blob recovery. Per `docs/CACHE-ARCH.md`, the MVP defers shared-cache use to Gradle's own
caches; the crate is ready for the future CAS integration but is not wired into the Gradle build
path yet.

## Protocols and fixtures

- `protocol/ipc-v1.md` — complete local IPC contract (framing, methods, results, events, errors).
- `protocol/policy-worker-v1.md` — framed stdio policy worker contract, validation, retries and
  fallback semantics.
- `adapters/README.md` — framework adapter contract and fixture overview.
- `fixtures/rn-expo-app`, `fixtures/rn-expo-flavored` — runnable fake projects whose
  `android/gradlew` writes marker artifacts consumed by the fake verifiers. Marker files in the
  project root select failure paths: `.fixture-fail`, `.fixture-no-artifact`, `.fixture-unsigned`,
  `.fixture-corrupt`, `.fixture-slow`, `.fixture-spam`, `.fixture-secret`.
- `fixtures/flutter-app` — Flutter fixture with `pubspec.yaml` + `android/`; builds run
  `fixtures/fake-toolchain/fake-flutter` (writes marker apk/aab). `fixtures/kotlin-app` — Kotlin
  Android fixture with root `gradlew`, `settings.gradle.kts` and `app/build.gradle.kts`.
- `fixtures/real-toolchain/{kotlin-app,rn-expo-app}` — real Android Gradle project sources
  (no wrapper committed; `tests/e2e_real_toolchain.sh` generates the Gradle 8.14 wrapper in a temp
  copy).
- `fixtures/fake-toolchain` — fake SDK (`platforms/android-34/android.jar`,
  `build-tools/34.0.0/apksigner`), fake JDK (`bin/java`, `bin/jarsigner`), fake `fake-flutter`.
- `fixtures/policy-workers` — `valid_worker.py`, `stale_worker.py`, `crash_worker.py` (Python 3).

## Known limits / gaps

- **Real toolchain coverage is partial:** `tests/e2e_real_toolchain.sh` exercises real Android
  SDK 36 + JDK 17 + Gradle 8.14 + AGP 8.12.0 builds for Kotlin Android and RN/Expo-style Android
  projects (APK/AAB, Gradle failure, unsigned artifact). Full React Native/Expo JS bundling and a
  real Flutter build (no Flutter SDK in the smoke environment) remain unverified. Other tests use
  fake wrappers/fake-flutter/fake verifiers. Toolchain resolution checks `platforms/*/android.jar`
  and JDK/verifier presence but no JDK-version/SDK-license checks; the Flutter adapter is
  release-only and never runs `pub get`. AAB verification uses `jarsigner -verify -strict`:
  self-signed debug/upload certificates produce warning exit 4 (`jar verified, with signer
  errors`), which is accepted only when output confirms `jar verified` and contains no unsigned
  entries/digest errors; bundletool validation is not implemented.
- **Cache crate is not wired into Gradle execution** (standalone H16 basics); no daemon cache of
  build artifacts across runs; Gradle's own caches remain the MVP cache.
- **No automatic cancellation at Critical pressure**: the governor closes admission and reports
  `maintenance_deferred`; killing a running build under pressure is left to the policy layer.
- **Pause/resume semantics:** only `QUEUED` sessions can be paused; running builds are never
  SIGSTOPped and cannot be paused mid-flight.
- **Workspace lock** is exclusive per canonical workspace path; isolated output directories are
  not supported.
- **Policy worker failures** close admission; retries then either remain closed or activate the
  explicit Rust fallback. Worker lifecycle is one process per coordinator; no hot-reload of a
  changed worker executable.
- **Process supervision** limits: no `pidfd` on macOS (small identity-check/signal TOCTOU window);
  escaped double-fork/setsid daemons that outlive their parent before any scan cannot be
  attributed. `spawn` requires a start identity to be captured; if the kernel gives no identity
  after spawn the child is killed and an error returned.
- **Telemetry** is macOS-only; other platforms return an honest all-unknown stub until H17.
  There is no hard RAM limit promise; available memory is an estimate and pressure relies on OS
  levels plus swap growth. RSS sampling is periodic, so short spikes may be under-recorded.
- **Disk admission** is not a durable reservation across restarts and does not bump snapshot
  generation; it is re-checked at reservation time.
- **Linux code paths** (`/proc` process identity, `SO_PEERCRED`, `statfs` magic, `/proc/pid/statm`)
  compile by inspection but have not been run/tested on Linux in this environment.
- **Logs** are in-memory bounded tail per session (not persisted to disk; gone after restart);
  log redaction covers secret-named environment values and configured extras, not arbitrary
  secrets printed from files.
- Tests use real local processes (`/bin/sleep`, `/bin/sh`, `env python3` for policy workers) and
  real sockets under `tempfile`; they do not require root, network or an Android SDK.
