# Implementation backlog
| ID | Priority | Task | Depends | Definition of done |
|---|---|---|---|---|
| H01 | P0 | Blood feasibility spike | — | Native binary, IPC, error and crash tests documented |
| H02 | P0 | Benchmark harness and fixtures | — | Reproducible tuned/default/sequential baselines |
| H03 | P0 | Rust singleton coordinator | — | Concurrent startup test passes |
| H04 | P0 | Versioned IPC | H01,H03 | Peer auth, limits, reconnect tests |
| H05 | P0 | macOS telemetry | H03 | Pressure and capability report validated |
| H06 | P0 | Process supervision | H03 | Scoped cancellation and descendant tests |
| H07 | P0 | Atomic resource governor | H05,H06 | Reservation race and pressure tests |
| H08 | P0 | Blood policy scheduler | H04,H07 | Fairness and stale snapshot tests |
| H09 | P0 | RN/Expo adapter | H06 | APK/AAB fixtures build without source mutation |
| H10 | P0 | Artifact verification | H09 | Invalid/unsigned release handled explicitly |
| H11 | P0 | CLI and local report | H08,H10 | Doctor/build/session workflow passes |
| H12 | P0 | Recovery and security tests | H04,H06,H07 | Crash and abuse tests pass |
| H13 | P0 | Comparative benchmarks | H02,H11,H12 | Raw results and methodology published |
| H14 | P0 | Private alpha | H13 | External feedback and repeat usage recorded |
| H15 | P1 | Flutter/Kotlin adapters | H14 | Compatibility fixtures pass |
| H16 | P1 | Shared cache and TUI | H14 | Cache integrity and UI tests |
| H17 | P1 | Linux support | H14 | Capability and process tests |

H13 raw results are published in [`benchmarks/RESULTS.md`](../benchmarks/RESULTS.md) (2026-12-27, Apple M1 8 GiB, 5 repetitions per B0–B4 condition, 25/25 verified). The proposed performance gates failed (B3/B4 makespan +138%/+140% vs B1; higher peak RSS; responsiveness ~flat; swap baseline zero), so H14 remains blocked pending the BRD scope/pivot decision and no performance claim is made.
## Delivery rules
Each task requires review, tests, docs and no known critical security regressions. Do not proceed to public release until H01–H13 pass or documented scope changes are approved. Owners and estimates remain TBD.
