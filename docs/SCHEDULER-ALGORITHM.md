# Multi-project adaptive scheduler
Use session-level admission initially. Each ready job has estimated memory, CPU demand, I/O class, priority and age. Estimate memory using conservative observed upper quantiles plus margin; EMA may update typical demand but is not a peak guarantee. Unknown workloads run alone.
## Policy
Compute dominant share as max(memory share, CPU share, normalized I/O share where measurable). Rank eligible sessions by weighted fairness, age and critical path where DAG visibility exists. Use bounded backfill only if it cannot indefinitely delay the oldest feasible job. Priority weights 1/2/4/8 are provisional.
```text
snapshot = governor.snapshot()
for job in rank(ready, fairness, age):
    if dependencies_ready(job) and workspace_available(job):
        if governor.try_reserve(job, snapshot.generation):
            launch(job)
        else: refresh_snapshot_or_wait()
```
Non-preemptible jobs retain reservations until cleanup. Borrow unused capacity only for future admissions. If no job fits, explain why; never force compiler under minimum requirements. Prevent starvation with reservation windows and aging; oversized jobs require configuration change, not infinite queue. Test fairness, backfill, stale snapshots and pressure oscillation.
