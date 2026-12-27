# H14 private alpha onboarding and feedback kit

Status: **blocked / not started**. H14 depends on H13 (issue #6); the measured H13 run failed the proposed scheduling gates (see [`benchmarks/RESULTS.md`](../benchmarks/RESULTS.md)). No external testers have been recruited and no alpha metrics exist. This document is the ready-to-use kit for when the H13 scope/pivot decision allows recruitment.

## Recruitment target

Developers on 8–16 GiB machines maintaining multiple Android projects (per `docs/BRD.md`): 10–20 external testers. Record recruitment source and anonymize identities when publishing.

## Onboarding artifact

1. Tester builds/installs the current revision from a clean checkout:
   ```sh
   ./install.sh
   hope daemon status
   hope doctor
   hope top --once
   ```
2. Read the supported matrix and limitations in [`README.md`](../README.md) and [`benchmarks/RESULTS.md`](../benchmarks/RESULTS.md): macOS arm64 supported; Linux x86_64 CI supported; RN/Expo, Flutter and Kotlin fixtures/adapters implemented; real-network Gradle dependency resolution and Flutter/RN runtime behavior remain tester-environment dependent; Windows unsupported.
3. Privacy note: no mandatory telemetry; local reports are opt-in and stored under the Hope home. Testers must not paste signing secrets, keystores, environment dumps, or private source; sanitize logs before sharing. Report security issues via GitHub Security Advisories (`SECURITY.md`).
4. Feedback channel: GitHub issue template or private form (to be chosen at recruitment); collect sanitized logs only.

## Supported matrix (current revision)

| Area | Status |
|---|---|
| macOS arm64 (Apple Silicon) | Supported host for coordinator, TUI, real benchmark run |
| Linux x86_64 | CI-tested coordinator/tests/e2e (procfs/PSI, OpenTUI, installer) |
| Windows | Not supported (issue #14, deferred) |
| Android adapters | RN/Expo, Flutter, Kotlin fixtures; real-toolchain RN/Expo benchmark measured |
| Gradle integration | Session-level opaque tasks; task graph/daemon tuning is deferred (issue #15) |
| Telemetry | Opt-in/local only; no mandatory telemetry |

## Structured feedback template

```text
Tester ID (anonymous):
Date:
Host OS/arch, RAM, power/thermal state:
Projects tried (framework, size, module count):
Install method / binary revision:
Build command(s):
Build success/failure (include exit code and sanitized error):
Peak memory / pressure observation (from hope report or Activity Monitor):
Repeated use during week (yes/no; how many builds):
Main friction or missing capability:
Sanitized logs/report attachment:
Would you use this next week? (yes/no/maybe)
Funding/paid feature interest (optional):
```

## Metrics log (empty until real testers)

Do not fabricate values. Fill only from tester evidence.

| Metric | Target | Observed |
|---|---|---|
| Activated testers | 10–20 recruited; count that built ≥1 project | 0 (not recruited) |
| Next-week reuse rate | ≥40% among activated testers | N/A |
| Deduplicated issue reports | 50 if feasible | 0 |
| Failure categories | Triage from real logs | N/A |
| Maintainer hours | Recorded from maintainer log | N/A |
| Funding interest | Qualitative from responses | N/A |
| Go/no-go recommendation | After H13 decision + feedback | BLOCKED |

## Current blocker

- **Blocker:** External tester recruitment has not started; H14 depends on H13 and H13's proposed performance gates failed.
- **Impact:** H14 private alpha and public release remain blocked/open; no tester metrics exist.
- **Needed:** Maintainer decision on the BRD scope/pivot path (tune/rerun B0–B4 or document scope change), then recruitment of 10–20 external testers using this kit.
