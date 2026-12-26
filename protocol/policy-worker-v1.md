# Hope policy worker protocol — v1

A Blood policy worker is an executable spawned directly by the coordinator (argv only, no shell)
via the process supervisor when the coordinator is started with `--policy-worker <path>`. The
worker speaks the same framed JSON envelope as local IPC over **stdin/stdout**:

- 4-byte unsigned big-endian length + UTF-8 JSON, max 1 MiB in both directions.
- Request:  `{"version":1,"request_id":"pw-N","method":"...","params":{...}}`
- Response: `{"version":1,"request_id":"pw-N","result":{...}}` or
  `{"version":1,"request_id":"pw-N","error":{"code":"HOPE_*","message":"..."}}`
- The worker must answer requests in order on stdout; stderr is captured (bounded tail) for
  diagnostics and never used for protocol.

## Handshake — `hello`

Request: `{"version":1,"request_id":"pw-1","method":"hello","params":{}}`

Result: `{"worker":"<name>","protocol":1}` — `worker` non-empty, `protocol` must be `1`.
A mismatch, malformed frame, EOF/crash, or timeout (default 2000 ms per request) is a worker
failure. The coordinator reports the worker name as `policy.engine` in `hello` / reports /
`governor.snapshot`.

## Planning — `policy.propose`

Request params:
```json
{"snapshot": <GovernorSnapshot JSON>,
 "candidates": [
   {"session_id":"s-...","priority":"low|normal|high|critical","age_ms":123,
    "memory_bytes":536870912,"cpu_units":1,"disk_bytes":0}
 ]}
```
- `snapshot` is the exact `GovernorSnapshot` from `governor.snapshot.governor`
  (`protocol/ipc-v1.md`): `generation`, `pressure`, `admission`, `heavy_memory_percent`,
  `capacity`, `reserved_memory_bytes`, `reserved_cpu_units`, `available_memory_bytes`,
  `available_cpu_units`, `disk_available_bytes`, `disk_capacity_bytes`,
  `active_reservations`, `heavy_reservations`.
- `candidates` lists every `QUEUED` session in the coordinator's priority order
  (critical > high > normal > low, then oldest first). `memory_bytes` is the observed profile
  peak when a profile exists, otherwise **`0` to mark unknown demand** (the Blood convention).
  Workers should treat unknown demand conservatively: Blood proposes it alone with all
  available memory only while `active_reservations == 0` and `heavy_reservations == 0`.
  The coordinator's own `RustFallbackPolicy` uses an internal conservative estimate
  (min of capacity and max(512 MiB, 60% of capacity)) that is not sent over the wire.
  `disk_bytes` is currently 0 (disk headroom is validated at admission).
- A profile-backed candidate's `memory_bytes` may be larger than available headroom; the
  worker decides.

Result:
```json
{"proposals": [
  {"snapshot_generation": 7, "candidate_id": "cand-1", "session_id": "s-...",
   "memory_bytes": 536870912, "cpu_units": 1, "disk_bytes": 0}
]}
```
`PolicyProposal` schema: `snapshot_generation` (u64), `candidate_id` (non-empty string),
`session_id` (string), `memory_bytes` (u64 > 0), `cpu_units` (u32), `disk_bytes` (u64, default 0).

### Validation and final authority

The coordinator validates every returned proposal before applying it:
1. `candidate_id` non-empty.
2. `session_id` is one of the offered candidates and not duplicated in the batch.
3. `memory_bytes > 0` and `<= snapshot.capacity.memory_bytes`.
4. `cpu_units == 0` or `<= snapshot.capacity.cpu_units` (and CPU capacity must be known).
5. `snapshot_generation <= snapshot.generation` (a generation *ahead* of the snapshot is rejected
   immediately as `HOPE_STALE_SNAPSHOT`).

Rejections emit `policy.proposal_rejected` (`source:"policy-worker"` or `"governor"`) with the
error code and reason and do not change state.

Valid proposals are passed to `Core::apply_policy_proposal`, which re-checks session state
(`QUEUED`), workspace lock, and gives `snapshot_generation` to the atomic governor reservation.
**The governor rejects stale generations** with `HOPE_STALE_SNAPSHOT` and reports the current
generation in the error data (`policy.proposal_rejected`, `source:"governor"`). Rust therefore
retains final admission authority; the worker never mutates state.

A proposal response for a session is applied at most once; the scheduler re-plans on the next
pass. Unknown/malformed response shapes (missing `proposals` array, non-object items, missing
required proposal fields) are protocol failures and close admission.

## Shutdown — `shutdown`

Request: `{"version":1,"request_id":"pw-N","method":"shutdown","params":{}}`
The worker should reply `{"shutdown":true}` (any result) and exit. The coordinator waits briefly
(500 ms) then aborts/kills the worker if it has not exited.

## Failure semantics, retries and fallback

- Any spawn error, hello failure, malformed frame, protocol mismatch, timeout, crash/EOF, or
  malformed proposal response closes admission: `policy.healthy = false`; sessions remain
  `QUEUED`; `session.submit` still validates/queues but no reservation/admission occurs
  (invariant: policy worker failure closes admission until recovery or explicit safe fallback).
- A `policy.worker_failed` event is emitted with `{attempt, max_retries, worker, reason}`.
- The coordinator retries the worker up to `--policy-max-retries` times after the first failure
  (total attempts = retries + 1) with 200 ms backoff. The failure counter resets only after a
  successful `policy.propose`.
- If retries are exhausted:
  - Without `--policy-fallback-on-worker-failure` (default): admission stays closed with
    `policy.healthy=false` until the coordinator is restarted / explicitly configured otherwise.
  - With `--policy-fallback-on-worker-failure`: the Rust fallback policy is installed
    (`engine:"rust-fallback"`, `healthy:true`) and a `policy.fallback_activated` event is emitted.
- `--policy-timeout-ms` bounds every request (default 2000 ms).
