# Framework adapters

The RN/Expo adapter contract (`docs/FRAMEWORK-ADAPTERS.md`) is implemented in the Rust crate
`hope-adapters` at `core/rust/crates/adapters`:

- read-only detection (`package.json` expo/react-native deps, `android/` + executable
  `android/gradlew`, product flavors, build types, `abiFilters`, applicationId),
- toolchain resolution (Android SDK, JDK, wrapper, apksigner/jarsigner), explicit
  `HOPE_UNSUPPORTED_PROJECT` / `HOPE_TOOLCHAIN_MISSING` failures, no Expo prebuild, no installs,
  no source mutation,
- Gradle plan mapping (`assemble<Variant>`, `bundle<Variant>`, with `<Flavor>` when flavors exist,
  `--console=plain --no-daemon`) and before/after artifact discovery.

Runnable fixtures (fake `gradlew`, fake SDK/JDK/verifiers, fake policy workers) live in
`fixtures/`. The coordinator executes the plan via `hope-process` (see
`core/rust/crates/coordinator/src/engine.rs`). Future Flutter/Kotlin adapters belong in sibling
crates implementing the same detect → plan → execute-via-supervisor → discover → verify contract.
