# Framework adapters

The RN/Expo adapter contract (`docs/FRAMEWORK-ADAPTERS.md`) is implemented in the Rust crate
`hope-adapters` at `core/rust/crates/adapters`:

Implemented adapters (dispatch via `detect_project`, explicit `framework` selection supported):

- **RN/Expo** (`rn-expo`): read-only `package.json` expo/react-native detection, `android/` +
  executable `android/gradlew`, applicationId, product flavors, build types, `abiFilters`;
  plans `assemble<Variant>` / `bundle<Variant>` (+ `<Flavor>`) with `--console=plain --no-daemon`.
- **Flutter** (`flutter`): read-only `pubspec.yaml` flutter marker + generated `android/`
  project, applicationId/package name/flavors/build types; plans
  `flutter build apk|appbundle --release --no-pub [--flavor F]` using `--flutter`,
  `$HOPE_FLUTTER`, or `flutter` on PATH. Release only; never runs `pub get` or prebuild.
- **Kotlin Android** (`kotlin`): read-only single-app root Gradle project (`gradlew` +
  `settings.gradle(.kts)` + `app/build.gradle(.kts)`, Android application + Kotlin plugin or
  `.kt` sources); plans Gradle wrapper tasks like RN/Expo, including product flavors.

All adapters resolve the Android SDK, JDK, Gradle wrapper, verifiers (and Flutter when needed),
fail explicitly with `HOPE_UNSUPPORTED_PROJECT` / `HOPE_TOOLCHAIN_MISSING` for invalid projects,
variants, flavors or toolchains, never mutate projects, and use before/after artifact discovery. Ambiguous
auto-detection requires an explicit `framework`.

Runnable fixtures live in `fixtures/`: `rn-expo-app`, `rn-expo-flavored`, `flutter-app`,
`kotlin-app`, fake `gradlew`/`fake-flutter`, fake SDK/JDK/verifiers and fake policy workers.
`fixtures/real-toolchain/` holds real Android Gradle project sources (Kotlin and RN/Expo-style)
used by `tests/e2e_real_toolchain.sh` with a real SDK/JDK/Gradle; see
`tests/REAL_TOOLCHAIN_SMOKE.md`. The coordinator executes plans via `hope-process` (see
`core/rust/crates/coordinator/src/engine.rs`).
