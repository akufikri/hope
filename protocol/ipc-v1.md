# Hope local IPC protocol — v1

Transport: Unix domain stream socket at `<home>/run/coordinator.sock` (socket mode `0600`) inside a
private `0700` directory. No TCP listener. Every accepted connection's peer effective uid is checked
against the coordinator's euid; mismatches are closed.

## Framing

- One frame = 4-byte unsigned big-endian length `N` followed by `N` bytes of UTF-8 JSON.
- `N` must be `1..=1048576` (1 MiB). A zero length is `HOPE_FRAME_INVALID`; a larger length is
  rejected from the header alone (`HOPE_FRAME_TOO_LARGE`) before any payload is read, and the
  connection closes.
- Invalid UTF-8/JSON is rejected before dispatch (`HOPE_PARSE_ERROR`, response `request_id: ""`),
  and the connection closes.
- A connection that stalls mid-frame for longer than the configured partial-frame timeout (default
  5 s) is closed. Idle connections at a frame boundary stay open. Socket writes time out (default
  5 s) so slow clients cannot pin a thread.

## Message schemas

Request:
```json
{"version":1,"request_id":"client-unique-id","method":"session.submit","params":{"...":"..."}}
```
Response (exactly one of `result` or `error`):
```json
{"version":1,"request_id":"client-unique-id","result":{"...":"..."}}
{"version":1,"request_id":"client-unique-id","error":{"code":"HOPE_*","message":"...","data":null}}
```
Event (pushed on `events.subscribe` connections after the response):
```json
{"version":1,"session_id":"s-... or null","sequence":42,"type":"session.state_changed","payload":{"...":"..."}}
```

- `version` must be `1`. Any other request version gets `HOPE_PROTOCOL_MISMATCH` and the connection
  closes (fail closed). A `hello` request with the wrong version is answered before closing.
- `request_id` must be 1..=128 bytes without control characters. `method` 1..=64 bytes. `params`
  must be a JSON object (or omitted/null).
- Handshake: a successful `hello` must precede every other method on a connection; otherwise
  `HOPE_HANDSHAKE_REQUIRED`.
- Idempotency: successful responses for non-`hello`, non-streaming methods are cached by
  `(peer uid, request_id)` (bounded FIFO, default 256 entries). A duplicate request id returns the
  cached response without re-execution, including from another connection of the same user.
  `session.submit` additionally dedupes by `request_id` in SQLite (returns the existing session
  even after cache eviction or coordinator restart, with `deduplicated: true`).

## Methods

### `hello`
Params: `{"client":"...", "protocol_version":1, "capabilities":[...]}` (informational).
Result:
```json
{"server":"hope-coordinator","version":"0.1.0","protocol_version":1,
 "coordinator_pid":1234,"capabilities":["session.control","governor.snapshot",
 "governor.set","toolchain.report","cache.stats","cache.clear","events.subscribe","project.plan","artifact.verify","report.get","policy.rust-fallback","policy.worker",
 "adapter.rn-expo","adapter.flutter","adapter.kotlin","artifact.verify"],
 "policy":{"engine":"rust-fallback","healthy":true}}
```
`policy.engine` is the configured Blood policy worker name (from its `hello`) when one is
active/attempted, or `rust-fallback`. `policy.healthy:false` means admission is closed
(`HOPE_POLICY_UNAVAILABLE`) until the worker recovers or an explicit fallback is activated.

### `session.submit`
Params:
- `workspace` (required string): absolute path to a supported project. Canonicalized; must be a
  readable/writable directory.
- `artifact` (required): `"apk"` or `"aab"`.
- `priority` (optional): `"low" | "normal" | "high" | "critical"`, default `"normal"`.
- `variant` (optional): build type; default `"release"`. Must be defined by the project's Gradle
  file (`release`, `debug`, or a declared build type).
- `flavor` (optional): required when the project declares `productFlavors`; must match one.
- `framework` (optional): `"auto"` (default), `"expo"`, `"react-native"`, `"rn-expo"`, `"flutter"`,
  `"kotlin"` (`"kotlin-android"` accepted). Explicit `expo`/`react-native` must match a dependency
  in `package.json`; `flutter`/`kotlin` require their project markers. Auto-detection of multiple
  project markers requires explicit selection.
- `mode` (optional label), `toolchain_fingerprint` (optional label).
- `auto_cancel_on_critical` (optional boolean): opt-in for the coordinator's
  Critical-pressure low-priority auto-cancel policy (requires coordinator
  `--critical-autocancel-grace-ms > 0`; stored as spec flag; never opts in
  normal/high sessions).

Validation performed before any session is created:
1. Params and workspace path/access checks (`HOPE_REQUEST_INVALID`, `HOPE_UNSUPPORTED_PROJECT`).
2. Duplicate `request_id` → returns existing session with `deduplicated: true`.
3. Workspace lock: another non-terminal session on the same canonical workspace →
   `HOPE_WORKSPACE_BUSY` with `data.session_id`.
4. Adapter detection (read-only: no prebuild, no installs, no source mutation):
   `HOPE_UNSUPPORTED_PROJECT` for unsupported projects, missing `android/` or `android/gradlew`,
   non-executable/symlinked wrapper, unknown variant/flavor, missing flavor when flavors exist.
   RN/Expo uses `package.json`; Flutter uses `pubspec.yaml` + generated `android/`; Kotlin uses a
   root Gradle project (`gradlew` + `settings.gradle(.kts)` + `app/build.gradle(.kts)`).
   Flutter plans `flutter build apk|appbundle --release --no-pub [--flavor F]`; Kotlin plans
   `assemble/bundle[Flavor][Variant]` via the root wrapper.
5. Toolchain resolution: `HOPE_TOOLCHAIN_MISSING` when Android SDK (platforms/android-*/android.jar),
   JDK (`java`), Flutter (`flutter`/`--flutter`/`$HOPE_FLUTTER` for Flutter projects), or an
   explicitly configured verifier path is missing/invalid.

Result:
```json
{"session": {SessionView}, "deduplicated": false}
```
`SessionView`:
```json
{"id":"s-...","workspace_id":"/canonical/path","state":"QUEUED","generation":2,
 "created_at":1700000000000,"updated_at":1700000000000,"request_id":"...",
 "spec":{"workspace":"/canonical/path","artifact":"apk","priority":"normal",
   "framework":"expo","variant":"release","flavor":"free"?,"adapter":"rn-expo",
   "adapter_version":"1","task":"assembleRelease",
   "profile_fingerprint":"rn-expo:1:expo:com.app:release:-:apk",
   "application_id":"com.app"?,"abis":["arm64-v8a","armeabi-v7a"]?,
   "mode":"..."?,"toolchain_fingerprint":"..."?}}
```
States (`docs/SPEC.md`): `SUBMITTED, VALIDATING, QUEUED, PAUSED, RESERVED, RUNNING, VERIFYING,
SUCCEEDED, FAILED, CANCELLING, CANCELLED`. `PAUSED` means "no new admission", not SIGSTOP.

### `session.list`
Params: optional `state` (state string), `workspace` (exact canonical path), `limit` (default 100,
max 500). Result: `{"sessions":[SessionView...]}` ordered by `created_at, id`.

### `session.status`
Params: `{"session_id":"..."}`. Result:
```json
{"session":{SessionView},"events":[EventRecord...],"reservation":ReservationRecord|null,
 "logs":{"lines":["..."],"bytes":123,"total_lines":45,"truncated":false}}
```
`events` holds the last 100 events for the session ordered by `sequence`. `logs` holds the bounded,
sanitized build log tail (defaults: 400 lines / 64 KiB per session; secrets redacted; oldest lines
dropped with `truncated:true`). `reservation` is the active reservation row, if any.

### `session.pause`
Params: `{"session_id":"..."}`. Only `QUEUED` sessions can be paused → `PAUSED`
(`changed:true`). Already paused → `changed:false`. Other states → `HOPE_INVALID_STATE`
(a running build is never SIGSTOPped). Result: `{"session":SessionView,"changed":bool}`.

### `session.resume`
Params: `{"session_id":"..."}`. `PAUSED → QUEUED` only; otherwise `HOPE_INVALID_STATE`.
Result: `{"session":SessionView,"changed":true}`.

### `session.cancel`
Params: `{"session_id":"..."}`.
- `CANCELLED` → idempotent `{"session":...,"cleanup":null}`.
- `SUCCEEDED`/`FAILED` → `HOPE_INVALID_STATE`.
- Non-terminal states → transitions through `CANCELLING` where applicable, terminates only owned,
  identity-verified process trees (SIGTERM, bounded grace, SIGKILL escalation), releases the
  reservation, then `CANCELLED` if cleanup is confirmed or `FAILED`
  (`reason:"cleanup_unconfirmed"`) otherwise.
- Result: `{"session":SessionView,"cleanup": CancelCleanup|null}` where
  `CancelCleanup = {"confirmed":bool,"processes":[{"row_id":N,"session_id":"...","pid":P,
  "outcome":"terminated|unconfirmed|identity_mismatch|exited|pending_spawn_gap",
  "confirmed":bool,"detail":"..."}]}`.
- Cancelling a running build is coordinated with the build worker (single owner of the process
  handle); the request waits up to cancel grace + kill wait + 5 s for the worker to finalize. If
  the session completed before cancellation took effect the request returns `HOPE_INVALID_STATE`.

### `governor.snapshot`
Params: none. Result:
```json
{"governor": GovernorSnapshot,
 "telemetry": TelemetrySnapshot|null,
 "policy": {"engine":"...","healthy":true}}
```
`GovernorSnapshot` fields: `generation, pressure (normal|elevated|high|critical), admission
{light,heavy,maintenance_deferred}, heavy_memory_percent, capacity{memory_bytes, cpu_units,
memory_cap_bytes, physical_memory_bytes, non_build_demand_bytes, safety_reserve_bytes,
cpu_cap_units, disk_reserve_bytes}, reserved_memory_bytes, reserved_cpu_units,
available_memory_bytes, available_cpu_units, disk_available_bytes, disk_capacity_bytes,
active_reservations, heavy_reservations`.

### `governor.set`
Params: at least one of:
- `max_memory_bytes` (u64 > 0): configured memory cap.
- `cpu_cap_units` (u32 > 0): configured logical CPU cap.
- `safety_reserve_bytes` (u64, 0 allowed): memory reserve held back from capacity.
- `disk_reserve_bytes` (u64, 0 allowed): disk reserve held back from disk capacity.

The update is applied atomically under the governor's operation lock. Capacity is
recomputed with the existing telemetry inputs; changes that would lower
memory or CPU capacity below active reservations fail with `HOPE_REQUEST_INVALID`
and leave config, generation, reservations and events untouched. A change that
reconfigures policy increments `governor.generation` (making older snapshots
stale), preserves active reservations, emits `governor.policy_changed`, and wakes
the admission engine. An identical update returns `"changed":false` without
bumping generation or emitting an event. Updates are runtime-only and reset to
CLI flags/defaults after coordinator restart.

Result:
```json
{"governor": GovernorSnapshot,
 "changed": true,
 "policy":{"engine":"...","healthy":true}}
```
Event payload (`governor.policy_changed`): `{changed, requested{max_memory_bytes,
cpu_cap_units, safety_reserve_bytes, disk_reserve_bytes}, previous_generation,
generation, memory_cap_bytes, cpu_cap_units, memory_capacity_bytes,
cpu_capacity_units, disk_capacity_bytes, reserved_memory_bytes,
reserved_cpu_units}`.

### `toolchain.report`
Params: none. Read-only toolchain probe used by `hope doctor`: inspects the
coordinator's configured toolchain overrides and environment, runs only
`java -version`, `gradle --version` and `flutter --version` when found, and
never installs or mutates toolchains.

Result:
```json
{"compatible":true,"android_build_ready":true,"gradle_cli_available":true,
 "flutter_available":false,
 "android_sdk":{"found":true,"path":"...","origin":"--android-sdk","platforms":["android-36"],
   "build_tools":["36.0.0"],"apksigner":"...","compatible":true,"missing":[]},
 "jdk":{"found":true,"home":"...","java":"...","version":"openjdk version ...",
   "major":17,"jarsigner":"...","compatible":true,"missing":[]},
 "gradle":{"found":true,"path":"...","version":"Gradle 8.14","compatible":true},
 "flutter":{"found":false,"path":null,"version":null,"compatible":null},
 "missing":[]}
```
`compatible`/`android_build_ready` require a compatible Android SDK
(platform 36 + build-tools 36.0.0 + apksigner) and a compatible JDK 17+ with
jarsigner. Gradle is informational because project wrappers remain
authoritative; Flutter is optional P1. Missing/unreadable sensors report
`found:false` with an explicit `missing` reason, never fabricated versions.

### `cache.stats`
Params: none. Result: `{"enabled":bool,"entries":u64,"total_bytes":u64,
"max_bytes":u64,"root":string|null}` (plus `error` if enabled metadata read
failed). Disabled cache reports `enabled:false` with zero counters; unknown
values are never fabricated.

### `cache.clear`
Params: none. Removes every unleased cache entry regardless of system pressure;
active leases are preserved and returned in `skipped_leased`. Result:
`{"enabled":bool,"cleared":bool,"entries_removed":N,"bytes_freed":N,
"skipped_leased":[keys],"stats":cache.stats-result}`. A disabled cache returns
`cleared:false` without error.

### `report.get`
Params: optional `{"session_id":"..."}`.
- With session id: `{"kind":"session","generated_at":ms,"session":SessionView,
  "events":[EventRecord... (last 200)],"reservation":...,"logs":LogView}`.
- Without: `{"kind":"summary","generated_at":ms,"coordinator_pid":N,"uptime_ms":N,
  "sessions":{"total":N,"active":N,"by_state":{...}},"governor":GovernorSnapshot,
  "telemetry":...,"latest_event_seq":N,"policy":{...},"cancel":{"graceful_ms":N,"kill_wait_ms":N}}`.
Payloads are sanitized: no environment dumps, tokens or signing secrets. Local paths may appear.

### `events.subscribe`
Turns the connection into an event stream: the response is sent first, then events.
Params:
- `last_seq` (optional u64): replay events with `sequence > last_seq`.
- `session_id` (optional): filter backlog and live events to one session.
Result:
```json
{"subscribed":true,"latest_seq":N,"gap":false,"snapshot":{...}|null}
```
- Without `last_seq`: `snapshot = {"sessions":[SessionView...],"governor":GovernorSnapshot,
  "latest_seq":N}` (full snapshot) and only new live events follow.
- With `last_seq`: replay all matching events with `seq > last_seq` (max 512) from the journal,
  then live events. No gaps or duplicates relative to the subscription point.
- If more than 512 matching events are pending, or `last_seq` is ahead of the journal:
  `gap:true`, a fresh snapshot is returned, the backlog is empty and only new live events follow.
- Live fan-out uses a bounded per-subscriber queue (default 64). Publishing never blocks; a
  subscriber whose queue fills is disconnected and reconnects using `last_seq` / snapshot.

## Events

`EventRecord` / event payloads are sanitized. Sequence numbers are globally monotonic
(SQLite `AUTOINCREMENT`, never reused after retention pruning). Types:
- `session.created` — submit created a session.
- `session.state_changed` — payload includes `from`, `to`, `generation`, optional `reason`,
  `error_code`, `message`, `exit_code`, `signal`, `artifacts`, `cleanup_confirmed`,
  `peak_rss_bytes`, `reservation_id`, `task`.
- `session.interrupted` — recovery marked a non-terminal session `FAILED`
  (`reason:"coordinator_restart"`).
- `reservation.created` / `reservation.released` — payload `reservation_id`, plus
  `memory_bytes`/`cpu_units` (created) or `reason` (released).
- `process.started` — `{process_row, pid, pgid}`.
- `process.exited` — `{process_row, pid, exit_code, signal, cancelled, cleanup_confirmed,
  remaining:[pid...], peak_rss_bytes}`.
- `process.reconciliation` — startup/live recovery outcome for a process row.
- `artifact.discovery` — build produced no artifact (`{found:0, output_dir}`).
- `artifact.verification` — `{verified:true, artifacts:[{path, kind, size, verifier,
  verifier_path, output_excerpt}]}` or `{verified:false, code, message, artifacts:[paths]}`.
- `session.auto_cancel_requested` — `{reason:"pressure_autocancel", priority:"low",
  grace_ms, pressure:"critical"}` emitted when the opt-in policy requests cancellation.
- `governor.pressure_autocancel` — `{reason, grace_ms, sessions:[...]}` global summary
  emitted once per scheduler pass that requested auto-cancel.
- `governor.pressure_changed` — serialized `PressureUpdate` (`state`, `previous`, `raw`,
  `changed`, `unknown`, `signals`, `generation`).
- `governor.policy_changed` — emitted when `governor.set` changes the runtime policy
  config; payload documented above.
- `cache.artifact` — emitted after a successful verified build when cache is
  enabled; payload `{key, hit, stored, tampered, size_bytes, max_bytes,
  evicted_entries, eviction_refused_by_pressure}`. The cache never bypasses
  Gradle execution; see `core/rust/crates/cache/README.md`.
- `policy.worker_ready` / `policy.worker_failed` / `policy.fallback_activated` — policy worker
  lifecycle (`worker`, `attempt`, `max_retries`, `reason`).
- `policy.proposal_applied` — emitted after a proposal from the policy worker (or Rust fallback or
  governor) is accepted: `{candidate_id, session_id, source, snapshot_generation, memory_bytes,
  cpu_units, disk_bytes, reservation_id}`. `source` is `policy-worker` or `rust-fallback` (or
  `governor` for a non-worker engine).
- `policy.proposal_rejected` — `{candidate_id, session_id, code, reason, source}` where `source`
  is `policy-worker`, `rust-fallback`, or `governor`.
- `leases.expired` — recovery removed expired cache leases.

## Error codes

`HOPE_PROTOCOL_MISMATCH`, `HOPE_PARSE_ERROR`, `HOPE_FRAME_TOO_LARGE`, `HOPE_FRAME_INVALID`,
`HOPE_HANDSHAKE_REQUIRED`, `HOPE_REQUEST_INVALID`, `HOPE_UNKNOWN_METHOD`, `HOPE_SESSION_NOT_FOUND`,
`HOPE_INVALID_STATE`, `HOPE_WORKSPACE_BUSY`, `HOPE_UNSUPPORTED_PROJECT`, `HOPE_TOOLCHAIN_MISSING`,
`HOPE_BUDGET_INSUFFICIENT`, `HOPE_PRESSURE_WAIT`, `HOPE_STALE_SNAPSHOT`, `HOPE_CAPACITY_UNKNOWN`,
`HOPE_POLICY_UNAVAILABLE`, `HOPE_BUILD_FAILED`, `HOPE_VERIFY_FAILED`, `HOPE_CANCELLED`,
`HOPE_INTERNAL`.


## Project plan and artifact verify (v1 extensions)

`project.plan` accepts `{ "workspace": "/abs/project", "artifact": "apk"|"aab",
"variant"?: "release", "flavor"?: "prod", "framework"?: "expo" }` and returns
`{ "kind":"plan", "project": {...}, "plan": {...} }` using the exact same
adapter detection and toolchain resolution as `session.submit`; it creates no
session and performs no build.

`artifact.verify` accepts `{ "path": "/abs/file.apk"|".aab" }` and verifies it
with the configured official verifier (`apksigner`/`jarsigner`). It returns
`{"verified":true,"artifact":{...}}` or `HOPE_TOOLCHAIN_MISSING` /
`HOPE_VERIFY_FAILED`.
