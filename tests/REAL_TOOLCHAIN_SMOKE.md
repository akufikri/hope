# Real toolchain smoke (issue #4)

Evidence for `tests/e2e_real_toolchain.sh`, run on macOS arm64 (Darwin 27.2.1):

- Rust `rustc 1.100.1` / `cargo 1.100.1`; Blood `0.0.23 (#d1b78d0b, store vintage #ce5d0f30)`
- Android SDK: `platforms/android-36` + `build-tools/36.0.0` (real `apksigner 0.9`, `aapt2`, `d8`)
- JDK: Zulu OpenJDK `17.0.14` (`bin/java`, `bin/jarsigner`)
- Gradle `8.14` (installed on PATH to generate the project Gradle 8.14 wrapper)
- AGP `8.12.0`, Kotlin Gradle plugin `2.2.21`, Kotlin `MainActivity` sources
- No Flutter SDK on PATH / `HOPE_REAL_FLUTTER` unset

Command:

```sh
./tests/e2e_real_toolchain.sh
```

Observed result: `ALL REAL TOOLCHAIN CHECKS PASSED (7)`.

| Check | Observed result |
|---|---|
| Coordinator + real Blood policy worker + CLI doctor | `blood-policy` healthy, capabilities `adapter.rn-expo`, `adapter.flutter`, `adapter.kotlin`, `artifact.verify` |
| Kotlin Android APK (`assembleRelease`) | `SUCCEEDED`; `app-release.apk` 652,476 bytes; independent `apksigner verify --verbose` reports `Verifies` (v2 signature true); APK contains `classes.dex` and `AndroidManifest.xml` |
| Kotlin Android AAB (`bundleRelease`) | `SUCCEEDED`; `app-release.aab` 653,421 bytes; signed with debug key; independent `jarsigner -verify` reports `jar verified`; AAB contains `base/manifest/AndroidManifest.xml` |
| RN/Expo-style Android APK (`assembleRelease`) | `SUCCEEDED`; `android/app/build/outputs/apk/release/app-release.apk` 652,464 bytes; `apksigner` verified; adapter `rn-expo`, framework `expo` |
| RN/Expo-style Android AAB (`bundleRelease`) | `SUCCEEDED`; AAB 653,414 bytes; `jarsigner` verified; adapter `rn-expo` |
| Real Gradle compile failure | CLI exit 4; `FAILED` / `HOPE_BUILD_FAILED`; process exit nonzero; no `artifact.verification`; reservation released |
| Real unsigned release artifact | CLI exit 5; `FAILED` / `HOPE_VERIFY_FAILED`; verification `verified:false`; never `SUCCEEDED` |

Observed sizes vary slightly between builds because of timestamps/zip metadata.

## Verifier bug found and fixed

`jarsigner -verify -strict` exits `4` for a valid Android AAB signed with a
self-signed debug/upload certificate, printing `jar verified, with signer
errors.` (untrusted self-signed certificate + no timestamp warning). The
initial verifier accepted only exit `0` and rejected valid AABs.

Fix in `core/rust/crates/artifact/src/lib.rs`:

- require output marker `jar verified`;
- accept strict warning exits `0`, `4`, `8`, `12` (self-signed cert / missing timestamp warning classes);
- reject unsigned archives (`jar is unsigned`, `no manifest`), unsigned entries
  (`unsigned entries which have not been integrity-checked`), digest errors
  (`SecurityException`, `digest error`, `ZipException`), and exits `1`/`2`.

Regression tests added in `core/rust/crates/artifact/tests/artifact.rs`:
`jarsigner_strict_warnings_for_self_signed_android_aab_are_accepted` and
`jarsigner_unsigned_entries_and_digest_errors_are_rejected`.

## Scope caveats / blockers

- **RN/Expo-style** means a real Android Gradle project carrying the
  `package.json` expo/react-native markers and real Android `android/` Gradle
  build. It does **not** run `npm install`, Metro/Hermes JS bundling, or the
  React Native Gradle plugin. Full React Native/Expo JS build smoke remains a
  follow-up gap.
- **Flutter:** no Flutter SDK is installed in this environment, so real
  Flutter smoke was skipped and is not claimed. The Flutter adapter remains
  fixture-verified only; install the Flutter SDK and add a real Flutter project
  smoke to close this.
- The unsigned-release test removes the debug `signingConfig` from the release
  build type; Gradle emits `app-release-unsigned.apk`, which `apksigner`
  rejects (exit 5).
- The script requires network/warm caches for the Gradle 8.14 distribution,
  AGP 8.12.0 and Kotlin plugin 2.2.21 on a fresh machine. It uses isolated temp
  workspaces and does not mutate tracked fixtures.
