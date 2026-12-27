# Core architecture
```mermaid
flowchart TD
  CLI[Blood CLI] --> IPC[Local IPC]
  IPC --> R[Rust coordinator / safety authority]
  R <--> B[Blood planner and policy]
  R --> S[Process supervisor]
  R --> G[Global resource governor]
  R --> C[Cache and recovery journal]
  S --> A[Framework adapters / official toolchains]
```
## Boundaries
Rust owns the authoritative session registry, reservations, process identities and final state transitions. Blood proposes eligible work and priority decisions from immutable snapshots. A stale proposal is rejected using a snapshot generation number. No duplicate mutable authority.
## Lifecycle
First CLI starts coordinator using an OS lock; subsequent clients attach. Coordinator starts policy worker, validates protocol, registers sessions, schedules, executes, verifies and reports. When all sessions and cleanup finish, idle timer begins; new requests reset it. Shutdown closes socket and releases lock.
## Repository layout
`core/blood/{cli,planner,scheduler,policy}`; `core/rust/crates/{coordinator,governor,process,telemetry,ipc,cache,artifact,recovery}`; `adapters/`; `protocol/`; `fixtures/`; `benchmarks/`; `tests/`; `docs/`.
## Invariants
No execution without reservation; no reservation double release; no cross-workspace writes; no successful terminal state before artifact verification; no unowned process termination. A policy worker failure closes admission until recovery or explicit safe fallback.
