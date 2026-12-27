# Security and threat model
## Trust boundaries
Local CLI, coordinator, policy worker, project files, external compilers, cache and signing tools. Project build scripts execute arbitrary code with developer privileges: Hope is not a sandbox. Only build trusted projects.
## Controls
- S-01: Per-user socket in private directory (0700), socket permissions 0600 where supported, peer credential checks, no TCP listener; reject incompatible versions and oversized frames.
- S-02: Spawn executable plus argv, no shell concatenation; canonicalize paths, reject unsafe cache traversal and symlinks; avoid privileged execution.
- S-03: Never log signing passwords, tokens, full environment or secret-bearing arguments. Use existing official signing configuration; redact known secrets and document limits.
- S-04: Verify artifact signatures using official Android tooling; no custom cryptography. Hash cache content and validate metadata before use.
- S-05: Pin dependencies, review licenses, generate SBOM and signed release checksums; verify downloaded toolchain provenance. No automatic arbitrary plugin downloads.
- S-06: Scope cancellation to verified process identities; guard PID reuse; never kill unrelated daemons.
- S-07: Telemetry off by default; local reports may contain paths, provide redacted export and explicit consent.
## Threat tests
Malformed/oversized IPC, socket impersonation, path traversal, cache poisoning, symlink races, PID reuse, secret leakage, cancellation races and malicious project configuration. Fail closed when identity cannot be verified.
## Disclosure
Publish private vulnerability reporting instructions before public release; acknowledge within proposed 7 days. No security audit has been performed.
