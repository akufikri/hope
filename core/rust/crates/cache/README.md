# Verified-artifact cache integration (H16 / issue #8)

`hope-cache` implements BLAKE3 content-addressed storage with private staging,
atomic rename, SQLite metadata, singleflight per key, leases, tamper detection,
recovery and pressure-gated LRU eviction.

## Chosen integration point and safety scope

Gradle tasks are opaque and not declared hermetic: external dependency state,
plugin resolution, environment and generated caches are not all represented by
the project files. Using a CAS hit to skip Gradle execution would therefore be
unsafe in the MVP. The cache is wired **after a successful build and artifact
verification** as an opt-in verified-artifact archive:

- Coordinator flags: `--cache-max-mb N` (default `0` = disabled) and
  `--cache-dir PATH` (default `<state>/cache`).
- On success, the coordinator reads the verified artifact and stores its bytes
  under a key derived from declared inputs; it records a `cache.artifact`
  session event (`hit`, `stored`, `tampered`, sizes, eviction result).
- A matching later build records a hit but **still executes and verifies the
  Gradle build**; cached bytes are never returned as a build bypass.
- Objects are protected by leases during store/lookup; eviction is bounded and
  only runs at `Normal` pressure (`enforce_capacity`). Tampered objects fail
  closed (`DigestMismatch`), are invalidated and replaced by fresh verified bytes.
- `cache.stats` / `hope cache stats` expose enabled/max/entries/total bytes;
  `cache.clear` / `hope cache clear` removes unleased entries (active leases are
  preserved and reported). `report.get` summary includes the cache block.
- Staging orphan recovery runs at coordinator startup (`recover_staging`).

## Key schema (`hope-verified-artifact-v1`)

Key = BLAKE3 over canonical JSON of:

- schema version, adapter + adapter_version, framework, artifact, variant,
  flavor, application ID, ABIs, task, profile fingerprint;
- workspace manifest digest (relative path + file bytes over the workspace,
  skipping `.git`, `.gradle`, `build`, `node_modules`, `.idea`, `.cxx`; symlinks
  or >5000 files / >64 MiB make the build uncacheable);
- Gradle wrapper properties digest when present;
- SDK build-tools and platforms directory listings;
- environment allowlist (`ANDROID_HOME`, `ANDROID_SDK_ROOT`, `JAVA_HOME`,
  `GRADLE_OPTS`, `HOPE_GRADLE_OPTS`) — no signing secrets or credential values.

Changed source, toolchain listing, wrapper properties, ABIs, variant/flavor or
artifact type changes the key. Signing secrets are never part of the key or stored
metadata; only verified artifact bytes and their content digest are stored.
