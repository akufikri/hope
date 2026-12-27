# Framework adapters
Contract: detect, validate, resolve toolchain, plan, estimate, execute via supervisor, discover artifacts, verify. Detection must be read-only; ambiguous projects require explicit selection.
| Adapter | Scope | Command concept |
|---|---|---|
| RN | MVP | android/gradlew assembleRelease or bundleRelease |
| Expo | MVP | Existing generated android project; same Gradle tasks |
| Flutter | P1 | flutter build apk/appbundle --release |
| Kotlin | P1 | project wrapper and explicit variant task |
Respect product flavors, ABI splits, working directory and wrapper versions. Do not silently prebuild Expo, install dependencies, change signing or disable optimizations. Apply worker/JVM settings only through supported options and explicit policy; record effective settings. Treat Gradle as opaque session until integration proves task-level control. Fixtures include native modules, flavors, missing SDK and failed signing.
