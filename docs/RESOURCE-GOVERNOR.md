# Global resource governor
Rust owns atomic reservations. Define build capacity as physical memory minus estimated non-build demand minus safety reserve, bounded by configured cap. Avoid subtracting running managed memory twice. Track actual pressure and reserved remaining headroom separately; shared memory accounting is approximate. CPU and disk admission use capability-aware limits, not fake hard quotas.
## Pressure policy
Normal: admit within budget. Elevated: reduce new heavy admissions. High: close heavy admissions and defer maintenance. Critical: close all admission, notify user, optionally cancel explicitly opted-in low-priority session after grace period. Never freeze compiler to reclaim RAM. Use hysteresis and minimum dwell time; initial sample interval 1s, recovery after 10 stable samples, tune via benchmarks.
## Platform
macOS: memory pressure, swap, process telemetry and priority hints; no universal hard memory cap. Linux: procfs/PSI and delegated cgroups v2 where available. Windows: future Job Objects. External builds are observed as pressure only. Scope is one OS user, not guaranteed device-wide enforcement across users.
## Tests
Sudden browser workload, underestimated compiler peak, sleep/resume, missing sensors, simultaneous reservations and disk exhaustion.
