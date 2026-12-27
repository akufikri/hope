# Product requirements
## Users and jobs
A mobile developer wants to build a release APK/AAB while continuing to use an IDE/browser. A developer maintaining two projects wants one shared resource budget without manual tuning.
## Scope
P0: macOS Apple Silicon, React Native and Expo standalone Android projects with generated native directories, doctor, release build, shared session coordinator, resource-aware admission, cancellation, local report and official artifact verification. P1: Flutter, Kotlin, Linux, interactive TUI, cache extensions. Windows and independent Gradle replacement are research milestones. iOS/web/desktop are not MVP.
## Requirements
| ID | Requirement | Acceptance |
|---|---|---|
| P-01 | Detect project and toolchain | Explain unsupported or ambiguous projects without modifying files |
| P-02 | Build APK/AAB | Correct variant, ABI, signing and output path; verified artifact |
| P-03 | Coordinate concurrent sessions | One per-user coordinator; atomic resource reservation |
| P-04 | Preserve responsiveness | Admission closes on high pressure; report waiting reason |
| P-05 | Control sessions | List, pause admission, resume, cancel own session |
| P-06 | Report outcomes | Duration, pressure, memory, queue time and limitations locally |
| P-07 | Protect privacy | No mandatory network service or telemetry |
## UX
Install native CLI, run doctor, build, inspect report. Never silently rewrite Gradle configuration or run Expo prebuild. Explain required signing setup; never request secrets in command-line arguments.
## Success
First-build success >=95% on supported fixtures; 40% next-week reuse in alpha; benchmark gates in BENCHMARK-SPEC. Targets are unvalidated.
