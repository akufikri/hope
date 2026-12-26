# Security Policy

## Supported versions

| Version | Supported |
| --- | --- |
| Current `main` (pre-1.0 draft, no tagged releases) | :white_check_mark: |
| Older or untagged snapshots | :x: |

Hope is pre-alpha research software. There is no production support guarantee,
no security audit has been performed, and older snapshots may not receive
patches. If a fix requires coordinated disclosure, details will be published
after a fix and advisory are available where practical.

## Reporting a vulnerability

Do **not** open a public GitHub issue with exploit details, proof-of-concept
payloads, or sensitive logs. Report privately using GitHub Security Advisories:

1. Open the repository **Security** tab and choose **Report a vulnerability**.
2. Or go directly to:
   <https://github.com/akufikri/hope/security/advisories/new>

Please include as much of the following as you can:

- affected commit hash or snapshot;
- affected component and environment (OS, Rust/Blood versions, config flags);
- a clear description of the vulnerability and security impact;
- minimal reproduction steps or proof-of-concept;
- relevant sanitized logs or excerpts — **remove secrets, tokens, signing
  passwords, keystore contents, environment dumps, and personal paths/data**;
- any suggested fix, mitigation, or workaround;
- how you would like to be credited (optional).

Maintainers will make a best-effort acknowledgement within a target of 7 days
(this is a target, not a guaranteed SLA), and investigate the report. This is
an independent project with no guaranteed response timeline or bounty program;
timelines depend on severity, reproducibility, and maintainer availability.
Please keep details private until a fix and coordinated disclosure are ready.

## In scope

Report vulnerabilities in Hope project code and shipped configuration,
including:

- `core/rust/crates/*`: IPC framing/socket server, peer euid checks, singleton
  lock, telemetry, process supervision/cancellation/PID-reuse guards, resource
  governor, SQLite journal/recovery, RN/Expo/Flutter/Kotlin adapters, artifact
  verification, BLAKE3 cache, coordinator, and `hope-client`;
- `core/blood/*`: planner, scheduler, framed policy worker (`hope_policy`), and
  the `hope` CLI (`hope_cli`);
- protocol handling in `protocol/ipc-v1.md` and
  `protocol/policy-worker-v1.md` (frame limits, fail-closed parsing, handshake,
  version mismatch, idempotency, stale snapshot rejection);
- secret handling and redaction in logs and CLI arguments, file permissions on
  runtime directories/socket/journal/cache, and documented local deployment
  assumptions;
- recovery and cancellation logic that could signal unrelated processes, leave
  reservations stuck, or mis-attribute owned processes;
- dependency issues only where Hope configuration or code creates a
  demonstrable security impact.

## Out of scope

- Issues already documented as known limitations in `README.md`,
  `core/rust/README.md`, `core/blood/README.md`, or `adapters/README.md`
  (unless the implementation creates a new security flaw);
- vulnerabilities in the real Android SDK, JDK, Gradle, apksigner, jarsigner,
  bundletool, or official upstream tooling — report those upstream;
- the fake toolchain and fake policy workers under `fixtures/`, which are test
  fixtures only and not production components;
- denial-of-service or resource-exhaustion tests against shared/public
  instances or systems you do not own;
- social engineering, phishing, physical access, or attacks requiring
  compromised developer/admin credentials or a compromised host outside the
  documented threat model;
- missing headers or best-practice hardening findings with no demonstrated
  impact.

## Current security model

- **Local-only transport:** Unix domain stream socket in a private `0700`
  runtime directory, socket mode `0600`, no TCP listener. Every connection's
  peer effective uid is checked against the coordinator's euid and mismatches
  are closed.
- **Bounded framed IPC:** 4-byte unsigned big-endian length + UTF-8 JSON, max
  1 MiB; zero-length and oversized frames are rejected from the header before
  any payload is read; invalid UTF-8/JSON is rejected before dispatch and the
  connection closes (fail closed). Partial-frame and write timeouts bound slow
  clients.
- **Process safety:** builds are spawned argv-only (no shell parsing) in their
  own process group; cancellation signals only identity-verified owned process
  trees with PID-reuse guards and graceful-then-SIGKILL escalation.
- **Secret handling:** signing-secret-looking CLI flags are rejected before
  dispatch with exit 2; logs are bounded and redact known secret-named
  environment values and configured extras. Redaction does not cover arbitrary
  secrets printed from files.
- **Artifact and cache integrity:** artifacts are verified with official
  `apksigner` / `jarsigner` (unsigned markers rejected); cache content is
  BLAKE3-hashed with digest verification, tamper detection, and key validation
  rejecting traversal. No custom cryptography.
- **Telemetry:** off by default; local reports may contain paths, and redacted
  export/explicit consent is required. No mandatory telemetry or cloud.
- **Hope is not a sandbox.** Project build scripts execute arbitrary code with
  developer privileges. Only build trusted projects. Path canonicalization,
  rejecting unsafe cache traversal/symlinks, and avoiding privileged execution
  reduce risk but do not isolate untrusted code.

## Research expectations

- Only test installations you own or are explicitly authorized to test. Use a
  local or staging/test environment whenever possible.
- Do not target third-party systems, users, or data, and do not access,
  modify, retain, or exfiltrate data that is not yours.
- Do not run destructive tests, degrade a developer machine, or use real
  project/signing data for testing.
- Stop testing and report immediately if you encounter real credentials,
  personal data, or evidence of compromise.
- Good-faith research that follows these expectations will not be pursued or
  reported by the maintainer.

## Disclosure and credit

Maintainers will coordinate remediation and disclosure with the reporter
through the private advisory. Reporters may be credited in the advisory and
release notes when requested. Public disclosure before coordinated remediation
can put users at risk; please wait for an agreed disclosure date or a released
fix.

## References

- [`README.md`](README.md) — architecture, verification, and current limits
- [`core/rust/README.md`](core/rust/README.md) — coordinator, IPC, governor, supervisor, cache, known gaps
- [`core/blood/README.md`](core/blood/README.md) — policy worker protocol and CLI limits
- [`protocol/ipc-v1.md`](protocol/ipc-v1.md) — local IPC contract
- [`protocol/policy-worker-v1.md`](protocol/policy-worker-v1.md) — policy worker contract
