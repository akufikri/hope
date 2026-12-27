# Technical requirements
## Architecture
Blood owns planning, scheduling policy and CLI; Rust owns process supervision, resource safety, platform telemetry, daemon lifecycle and durable state. Communicate over versioned local IPC; Rust retains final admission authority. Rust-only fallback is an experimental baseline and contingency, not a claim of existing support.
## Toolchain
Use installed JDK, Android SDK, Gradle wrapper, AGP, Node/Metro/Hermes and project package manager. Pin tested versions in a compatibility matrix. Use official Flutter/Dart and Kotlin tooling when adapters are added. No compiler rewrite in MVP.
## Requirements
- T-01: Atomic per-user singleton startup and authenticated local socket.
- T-02: Session-level admission for opaque Gradle invocations; task-level scheduling only with verified integration.
- T-03: Track descendants and account for persistent compiler daemons; disclose incomplete attribution.
- T-04: Use pressure, swap growth, CPU and disk telemetry with capability detection; no hard RAM limit promise on macOS.
- T-05: Preserve exit codes, logs and artifact integrity; cancellation is bounded and scoped.
- T-06: Version protocol and persist recovery metadata; fail closed on incompatible clients.
- T-07: No idle service after configurable grace period (initial 60s); idle memory target <=50 MiB combined.
## Dependencies
Candidate Rust crates: serde, tokio, sysinfo, nix, libc, tracing, blake3, rusqlite, tempfile, zstd. Evaluate size, licenses and maintenance before adoption. Pin Blood compiler revision after feasibility gate.
## Non-goals
Hard real-time guarantees, arbitrary external process control, cross-user scheduling, remote builds, automatic signing-key management.
