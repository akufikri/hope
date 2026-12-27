# Functional specification
## Session state machine
SUBMITTED -> VALIDATING -> QUEUED -> RESERVED -> RUNNING -> VERIFYING -> SUCCEEDED. FAILED and CANCELLED are terminal from appropriate nonterminal states; CANCELLING waits for cleanup. PAUSED means no new admission, not SIGSTOP. State changes are journaled with monotonically increasing sequence IDs.
## Build request
Canonical workspace, framework, variant, artifact type, priority, mode, toolchain fingerprint and request ID. Validate path, permissions, supported variant and workspace lock before admission. Duplicate request IDs return the existing session.
## Execution
Acquire workspace lock, resolve adapter, estimate demand, reserve atomically, spawn without shell interpolation, stream bounded logs, observe pressure, release after process cleanup, verify artifact, report. Unknown demand uses conservative single-session policy. No automatic retry of signing or arbitrary scripts.
## Errors
HOPE_TOOLCHAIN_MISSING, HOPE_UNSUPPORTED_PROJECT, HOPE_WORKSPACE_BUSY, HOPE_BUDGET_INSUFFICIENT, HOPE_PRESSURE_WAIT, HOPE_PROTOCOL_MISMATCH, HOPE_BUILD_FAILED, HOPE_VERIFY_FAILED, HOPE_CANCELLED. Diagnostics include actionable remedy and sanitized context.
## Acceptance
Two independent CLI clients share one coordinator; concurrent requests cannot over-reserve; cancellation cannot affect unrelated project; malformed IPC cannot spawn processes; failed verification never reports success.
