#!/usr/bin/env bash
# Hope local end-to-end harness: builds the workspace, drives the real
# hope-coordinator binary over the framed Unix-socket IPC protocol using
# hope-client, and exercises fixtures (fake Gradle wrapper, fake SDK/JDK
# verifiers, fake Blood policy workers). No real Android SDK/JDK required and
# no network access is needed after cargo build.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo build (workspace)"
cargo build --manifest-path core/rust/Cargo.toml --quiet

COORD="$ROOT/core/rust/target/debug/hope-coordinator"
CLIENT="$ROOT/core/rust/target/debug/hope-client"
[ -x "$COORD" ] || { echo "missing coordinator binary: $COORD" >&2; exit 1; }
[ -x "$CLIENT" ] || { echo "missing client binary: $CLIENT" >&2; exit 1; }

TMP="$(mktemp -d "${TMPDIR:-/tmp}/hope-e2e.XXXXXX")"
COORD_PID=""
PASS_COUNT=0

cleanup() {
    if [ -n "$COORD_PID" ] && kill -0 "$COORD_PID" 2>/dev/null; then
        kill -TERM "$COORD_PID" 2>/dev/null || true
        wait "$COORD_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

pass() { echo "PASS $1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { echo "FAIL $1" >&2; exit 1; }
note() { echo "  - $1"; }

json() { # json <jq-expression> [stdin-json]
    local expr="$1"
    jq -r "$expr"
}

copy_fixture() { # copy_fixture <fixture-name> <dest>
    cp -R "$ROOT/fixtures/$1" "$2"
}

start_daemon() { # start_daemon <home> [extra coordinator args...]
    local home="$1"
    shift
    mkdir -p "$home"
    "$COORD" \
        --home "$home" \
        --telemetry-interval-ms 0 \
        --idle-grace-ms 60000 \
        --memory-cap-mb 2048 \
        --safety-reserve-mb 128 \
        --disk-reserve-mb 64 \
        --partial-frame-timeout-ms 500 \
        --write-timeout-ms 1000 \
        --cancel-grace-ms 500 \
        --cancel-kill-wait-ms 1000 \
        --android-sdk "$ROOT/fixtures/fake-toolchain/fake-sdk" \
        --jdk-home "$ROOT/fixtures/fake-toolchain/fake-jdk" \
        --apksigner "$ROOT/fixtures/fake-toolchain/fake-sdk/build-tools/34.0.0/apksigner" \
        --jarsigner "$ROOT/fixtures/fake-toolchain/fake-jdk/bin/jarsigner" \
        "$@" >"$home/coordinator.log" 2>&1 &
    COORD_PID=$!
    local socket="$home/run/coordinator.sock"
    local deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if "$CLIENT" --socket "$socket" hello >/dev/null 2>&1; then
            return 0
        fi
        if ! kill -0 "$COORD_PID" 2>/dev/null; then
            echo "coordinator exited during startup:" >&2
            sed -n '1,40p' "$home/coordinator.log" >&2 || true
            return 1
        fi
        sleep 0.05
    done
    echo "timed out waiting for coordinator socket $socket" >&2
    sed -n '1,40p' "$home/coordinator.log" >&2 || true
    return 1
}

stop_daemon() { # stop_daemon <home> -> asserts graceful exit 0 + socket removed
    local home="$1"
    local socket="$home/run/coordinator.sock"
    kill -TERM "$COORD_PID"
    local rc=0
    wait "$COORD_PID" || rc=$?
    COORD_PID=""
    [ "$rc" -eq 0 ] || fail "coordinator SIGTERM exit code $rc"
    [ ! -S "$socket" ] || fail "socket $socket still present after shutdown"
}

wait_live_started_pid() { # wait_live_started_pid <socket> <session-id> [timeout-seconds]
    local socket="$1" sid="$2" timeout="${3:-10}"
    local deadline=$((SECONDS + timeout)) out pid state
    while [ "$SECONDS" -lt "$deadline" ]; do
        out="$("$CLIENT" --socket "$socket" session.status "{\"session_id\":\"$sid\"}" 2>/dev/null || true)"
        pid="$(printf '%s' "$out" | jq -r '[.events[]? | select(.type=="process.started")][-1].payload.pid // empty' 2>/dev/null || true)"
        state="$(printf '%s' "$out" | jq -r '.session.state // empty' 2>/dev/null || true)"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            printf '%s' "$pid"
            return 0
        fi
        case "$state" in
            FAILED|SUCCEEDED|CANCELLED) echo "session $sid became $state before process.started pid was live" >&2; return 1 ;;
        esac
        sleep 0.05
    done
    echo "timed out waiting for live process.started pid for session $sid; last: $out" >&2
    return 1
}

wait_state() { # wait_state <socket> <session-id> <expected-regex> [timeout-seconds]
    local socket="$1" sid="$2" pattern="$3" timeout="${4:-20}"
    local deadline=$((SECONDS + timeout)) out state
    while [ "$SECONDS" -lt "$deadline" ]; do
        out="$("$CLIENT" --socket "$socket" session.status "{\"session_id\":\"$sid\"}" 2>/dev/null || true)"
        state="$(printf '%s' "$out" | jq -r '.session.state // empty' 2>/dev/null || true)"
        case "$state" in
            $pattern) printf '%s' "$out"; return 0 ;;
            FAILED|SUCCEEDED|CANCELLED) printf '%s' "$out"; return 1 ;;
        esac
        sleep 0.05
    done
    echo "timed out waiting for session $sid state ~ $pattern; last: $out" >&2
    return 1
}

# ---------------------------------------------------------------------------
# 1. Happy path with a valid policy worker: APK + AAB + flavored APK
# ---------------------------------------------------------------------------
HOME1="$TMP/home1"
SOCK1="$HOME1/run/coordinator.sock"
start_daemon "$HOME1" --policy-worker "$ROOT/fixtures/policy-workers/valid_worker.py" \
    || fail "start daemon with valid policy worker"

hello_json="$("$CLIENT" --socket "$SOCK1" hello)"
deadline=$((SECONDS + 5))
while :; do
    hello_json="$("$CLIENT" --socket "$SOCK1" hello)"
    if [ "$(printf '%s' "$hello_json" | jq -r '.policy.engine')" = "fixture-policy" ] \
        && [ "$(printf '%s' "$hello_json" | jq -r '.policy.healthy')" = "true" ]; then
        break
    fi
    [ "$SECONDS" -lt "$deadline" ] || fail "policy worker did not become healthy: $hello_json"
    sleep 0.05
done
pass "daemon boots and Blood policy worker handshake sets policy.engine=fixture-policy (healthy)"

copy_fixture rn-expo-app "$TMP/ws-apk"
WS_APK="$(cd "$TMP/ws-apk" && pwd -P)"
SUBMIT_APK="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_APK" '{workspace:$w, artifact:"apk", priority:"normal"}')")"
SID_APK="$(printf '%s' "$SUBMIT_APK" | jq -r '.session.id')"
STATUS_APK="$(wait_state "$SOCK1" "$SID_APK" SUCCEEDED 20)" \
    || fail "apk build did not succeed: $STATUS_APK"
[ "$(printf '%s' "$STATUS_APK" | jq -r '.session.state')" = "SUCCEEDED" ] || fail "apk state"
VERIFY_APK="$(printf '%s' "$STATUS_APK" | jq -c '[.events[] | select(.type=="artifact.verification")][-1]')"
[ "$(printf '%s' "$VERIFY_APK" | jq -r '.payload.verified')" = "true" ] || fail "apk verification not true: $VERIFY_APK"
[ "$(printf '%s' "$VERIFY_APK" | jq -r '.payload.artifacts[0].verifier')" = "apksigner" ] || fail "apk verifier"
APK_PATH="$(printf '%s' "$VERIFY_APK" | jq -r '.payload.artifacts[0].path')"
[ -f "$APK_PATH" ] || fail "apk artifact missing at $APK_PATH"
case "$APK_PATH" in
    "$WS_APK"/android/app/build/outputs/apk/release/*.apk) ;;
    *) fail "apk path not under expected output dir: $APK_PATH" ;;
esac
grep -q '^PK-VALID-APK' "$APK_PATH" || fail "apk artifact content not the fixture marker"
[ "$(printf '%s' "$STATUS_APK" | jq -r '.reservation')" = "null" ] || fail "reservation not released"
[ "$(printf '%s' "$STATUS_APK" | jq -r '.logs.lines | length')" -gt 0 ] || fail "build logs empty"
printf '%s' "$STATUS_APK" | jq -e '[.events[].payload.to? // empty] | index("RESERVED") and index("RUNNING") and index("VERIFYING")' >/dev/null \
    || fail "apk session did not traverse RESERVED/RUNNING/VERIFYING"
pass "APK build succeeds through RESERVED→RUNNING→VERIFYING→SUCCEEDED with verified artifact and released reservation"

WS_AAB="$TMP/ws-aab"
copy_fixture rn-expo-app "$WS_AAB"
SUBMIT_AAB="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_AAB" '{workspace:$w, artifact:"aab"}')")"
SID_AAB="$(printf '%s' "$SUBMIT_AAB" | jq -r '.session.id')"
STATUS_AAB="$(wait_state "$SOCK1" "$SID_AAB" SUCCEEDED 20)" || fail "aab build did not succeed: $STATUS_AAB"
VERIFY_AAB="$(printf '%s' "$STATUS_AAB" | jq -c '[.events[] | select(.type=="artifact.verification")][-1]')"
[ "$(printf '%s' "$VERIFY_AAB" | jq -r '.payload.verified')" = "true" ] || fail "aab verification failed: $VERIFY_AAB"
[ "$(printf '%s' "$VERIFY_AAB" | jq -r '.payload.artifacts[0].verifier')" = "jarsigner" ] || fail "aab verifier"
AAB_PATH="$(printf '%s' "$VERIFY_AAB" | jq -r '.payload.artifacts[0].path')"
[ -f "$AAB_PATH" ] || fail "aab artifact missing at $AAB_PATH"
grep -q '^AAB-VERIFIED' "$AAB_PATH" || fail "aab artifact content not the fixture marker"
pass "AAB build succeeds and passes jarsigner verification"

copy_fixture rn-expo-flavored "$TMP/ws-flavor"
WS_FLAVOR="$(cd "$TMP/ws-flavor" && pwd -P)"
ERR_FLAVOR="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_FLAVOR" '{workspace:$w, artifact:"apk"}')" 2>&1 >/dev/null || true)"
[ "$(printf '%s' "$ERR_FLAVOR" | jq -r '.error.code // empty')" = "HOPE_UNSUPPORTED_PROJECT" ] \
    || fail "missing flavor should fail with HOPE_UNSUPPORTED_PROJECT, got: $ERR_FLAVOR"
SUBMIT_FLAVOR="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_FLAVOR" '{workspace:$w, artifact:"apk", flavor:"free"}')")"
SID_FLAVOR="$(printf '%s' "$SUBMIT_FLAVOR" | jq -r '.session.id')"
STATUS_FLAVOR="$(wait_state "$SOCK1" "$SID_FLAVOR" SUCCEEDED 20)" || fail "flavored build failed: $STATUS_FLAVOR"
FLAVOR_PATH="$(printf '%s' "$STATUS_FLAVOR" | jq -r '[.events[] | select(.type=="artifact.verification")][-1].payload.artifacts[0].path')"
case "$FLAVOR_PATH" in
    "$WS_FLAVOR"/android/app/build/outputs/apk/free/release/*.apk) ;;
    *) fail "flavored apk path unexpected: $FLAVOR_PATH" ;;
esac
[ -f "$FLAVOR_PATH" ] || fail "flavored artifact missing"
pass "flavored React Native project requires flavor, builds assembleFreeRelease, verifies free APK"

WS_UNSIGNED="$TMP/ws-unsigned"
copy_fixture rn-expo-app "$WS_UNSIGNED"
: > "$WS_UNSIGNED/.fixture-unsigned"
SUBMIT_UNSIGNED="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_UNSIGNED" '{workspace:$w, artifact:"apk"}')")"
SID_UNSIGNED="$(printf '%s' "$SUBMIT_UNSIGNED" | jq -r '.session.id')"
STATUS_UNSIGNED="$(wait_state "$SOCK1" "$SID_UNSIGNED" FAILED 20)" || fail "unsigned build did not fail: $STATUS_UNSIGNED"
[ "$(printf '%s' "$STATUS_UNSIGNED" | jq -r '.session.state')" = "FAILED" ] || fail "unsigned state"
VERIFY_UNSIGNED="$(printf '%s' "$STATUS_UNSIGNED" | jq -c '[.events[] | select(.type=="artifact.verification")][-1]')"
[ "$(printf '%s' "$VERIFY_UNSIGNED" | jq -r '.payload.verified')" = "false" ] || fail "unsigned verification should be false"
[ "$(printf '%s' "$VERIFY_UNSIGNED" | jq -r '.payload.code')" = "HOPE_VERIFY_FAILED" ] || fail "unsigned error code"
printf '%s' "$STATUS_UNSIGNED" | jq -e '[.events[].payload.to? // empty] | index("SUCCEEDED") | not' >/dev/null \
    || fail "unsigned build must never reach SUCCEEDED"
pass "unsigned artifact fails verification with HOPE_VERIFY_FAILED and never reaches SUCCEEDED"

WS_FAIL="$TMP/ws-fail"
copy_fixture rn-expo-app "$WS_FAIL"
: > "$WS_FAIL/.fixture-fail"
SUBMIT_FAIL="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_FAIL" '{workspace:$w, artifact:"apk"}')")"
SID_FAIL="$(printf '%s' "$SUBMIT_FAIL" | jq -r '.session.id')"
STATUS_FAIL="$(wait_state "$SOCK1" "$SID_FAIL" FAILED 20)" || fail "failing gradle build did not fail: $STATUS_FAIL"
[ "$(printf '%s' "$STATUS_FAIL" | jq -r '[.events[] | select(.type=="session.state_changed" and .payload.to=="FAILED")][-1].payload.error_code')" = "HOPE_BUILD_FAILED" ] \
    || fail "gradle failure should report HOPE_BUILD_FAILED"
[ "$(printf '%s' "$STATUS_FAIL" | jq -r '[.events[] | select(.type=="process.exited")][-1].payload.exit_code')" = "1" ] \
    || fail "gradle failure should record process exit_code 1"
[ "$(printf '%s' "$STATUS_FAIL" | jq -r '.reservation')" = "null" ] || fail "failed build reservation not released"
pass "failing Gradle build records HOPE_BUILD_FAILED, exit_code 1, released reservation, no artifact verification"

EMPTY_WS="$TMP/empty-ws"
mkdir -p "$EMPTY_WS"
ERR_PROJECT="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$EMPTY_WS" '{workspace:$w, artifact:"apk"}')" 2>&1 >/dev/null || true)"
[ "$(printf '%s' "$ERR_PROJECT" | jq -r '.error.code // empty')" = "HOPE_UNSUPPORTED_PROJECT" ] \
    || fail "non RN/Expo project should be rejected, got: $ERR_PROJECT"
pass "unsupported project rejected before session creation with HOPE_UNSUPPORTED_PROJECT"

WS_SLOW="$TMP/ws-slow"
copy_fixture rn-expo-app "$WS_SLOW"
: > "$WS_SLOW/.fixture-slow"
SUBMIT_SLOW="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_SLOW" '{workspace:$w, artifact:"apk"}')")"
SID_SLOW="$(printf '%s' "$SUBMIT_SLOW" | jq -r '.session.id')"
wait_state "$SOCK1" "$SID_SLOW" RUNNING 10 >/dev/null || fail "slow build never reached RUNNING"
SLOW_PID="$(wait_live_started_pid "$SOCK1" "$SID_SLOW" 10)" || fail "slow build process not alive"
BUSY_ERR="$("$CLIENT" --socket "$SOCK1" session.submit "$(jq -n --arg w "$WS_SLOW" --arg rid "busy-dup-$RANDOM" '{workspace:$w, artifact:"apk"}')" 2>&1 >/dev/null || true)"
[ "$(printf '%s' "$BUSY_ERR" | jq -r '.error.code // empty')" = "HOPE_WORKSPACE_BUSY" ] \
    || fail "second submit on busy workspace should fail HOPE_WORKSPACE_BUSY, got: $BUSY_ERR"
CANCEL_OUT="$("$CLIENT" --socket "$SOCK1" session.cancel "{\"session_id\":\"$SID_SLOW\"}")"
[ "$(printf '%s' "$CANCEL_OUT" | jq -r '.session.state')" = "CANCELLED" ] || fail "cancel state: $CANCEL_OUT"
[ "$(printf '%s' "$CANCEL_OUT" | jq -r '.cleanup.confirmed')" = "true" ] || fail "cancel cleanup not confirmed: $CANCEL_OUT"
sleep 0.1
if kill -0 "$SLOW_PID" 2>/dev/null; then fail "slow build pid $SLOW_PID still alive after cancel"; fi
CANCEL_AGAIN="$("$CLIENT" --socket "$SOCK1" session.cancel "{\"session_id\":\"$SID_SLOW\"}")"
[ "$(printf '%s' "$CANCEL_AGAIN" | jq -r '.session.state')" = "CANCELLED" ] || fail "cancel not idempotent"
pass "running build cancel terminates owned process tree, confirms cleanup, is idempotent (pid $SLOW_PID dead)"

HELLO1="$("$CLIENT" --socket "$SOCK1" hello)"
printf '%s' "$HELLO1" | jq -e '.capabilities | index("governor.set")' >/dev/null || fail "hello missing governor.set capability"
GOV_BEFORE="$("$CLIENT" --socket "$SOCK1" governor.snapshot)"
GEN_BEFORE="$(printf '%s' "$GOV_BEFORE" | jq -r '.governor.generation')"
BAD_SET="$("$CLIENT" --socket "$SOCK1" governor.set '{"max_memory_bytes":0}' 2>&1 >/dev/null || true)"
[ "$(printf '%s' "$BAD_SET" | jq -r '.error.code // empty')" = "HOPE_REQUEST_INVALID" ] || fail "governor.set zero cap must fail HOPE_REQUEST_INVALID: $BAD_SET"
EMPTY_SET="$("$CLIENT" --socket "$SOCK1" governor.set '{}' 2>&1 >/dev/null || true)"
[ "$(printf '%s' "$EMPTY_SET" | jq -r '.error.code // empty')" = "HOPE_REQUEST_INVALID" ] || fail "governor.set empty must fail HOPE_REQUEST_INVALID: $EMPTY_SET"
GOV_SET="$("$CLIENT" --socket "$SOCK1" governor.set '{"max_memory_bytes":1073741824,"cpu_cap_units":3,"safety_reserve_bytes":0,"disk_reserve_bytes":1048576}')"
printf '%s' "$GOV_SET" | jq -e --argjson gen "$GEN_BEFORE" '.changed == true and .governor.capacity.memory_bytes == 1073741824 and .governor.capacity.memory_cap_bytes == 1073741824 and .governor.capacity.safety_reserve_bytes == 0 and .governor.capacity.disk_reserve_bytes == 1048576 and .governor.generation == ($gen + 1)' >/dev/null \
    || fail "governor.set result unexpected: $GOV_SET"
GEN_AFTER=$((GEN_BEFORE + 1))
GOV_AGAIN="$("$CLIENT" --socket "$SOCK1" governor.set '{"max_memory_bytes":1073741824,"cpu_cap_units":3,"safety_reserve_bytes":0,"disk_reserve_bytes":1048576}')"
printf '%s' "$GOV_AGAIN" | jq -e --argjson gen "$GEN_AFTER" '.changed == false and .governor.generation == $gen' >/dev/null \
    || fail "governor.set idempotent result unexpected: $GOV_AGAIN"
pass "governor.set protocol updates caps atomically, is idempotent, rejects empty/zero params, hello advertises capability"

SUMMARY1="$("$CLIENT" --socket "$SOCK1" report.get)"
[ "$(printf '%s' "$SUMMARY1" | jq -r '.sessions.by_state.SUCCEEDED')" -ge 3 ] || fail "summary SUCCEEDED count"
[ "$(printf '%s' "$SUMMARY1" | jq -r '.sessions.active')" = "0" ] || fail "summary active sessions not zero"
[ "$(printf '%s' "$SUMMARY1" | jq -r '.governor.reserved_memory_bytes')" = "0" ] || fail "governor reservation leak"
[ "$(printf '%s' "$SUMMARY1" | jq -r '.policy.engine')" = "fixture-policy" ] || fail "summary policy engine"
pass "report.get summary accounts sessions, governor reservation released, policy engine reported"

stop_daemon "$HOME1"
pass "graceful SIGTERM shutdown exits 0 and removes socket"

# ---------------------------------------------------------------------------
# 2. Policy worker crash with explicit Rust fallback
# ---------------------------------------------------------------------------
HOME2="$TMP/home2"
SOCK2="$HOME2/run/coordinator.sock"
start_daemon "$HOME2" \
    --policy-worker "$ROOT/fixtures/policy-workers/crash_worker.py" \
    --policy-fallback-on-worker-failure \
    --policy-max-retries 1 \
    || fail "start daemon with crashing policy worker and fallback"
WS_FALLBACK="$TMP/ws-fallback"
copy_fixture rn-expo-app "$WS_FALLBACK"
SUBMIT_FB="$("$CLIENT" --socket "$SOCK2" session.submit "$(jq -n --arg w "$WS_FALLBACK" '{workspace:$w, artifact:"apk"}')")"
SID_FB="$(printf '%s' "$SUBMIT_FB" | jq -r '.session.id')"
STATUS_FB="$(wait_state "$SOCK2" "$SID_FB" SUCCEEDED 20)" || fail "fallback build failed: $STATUS_FB"
HELLO_FB="$("$CLIENT" --socket "$SOCK2" hello)"
[ "$(printf '%s' "$HELLO_FB" | jq -r '.policy.engine')" = "rust-fallback" ] || fail "fallback engine not active: $HELLO_FB"
[ "$(printf '%s' "$HELLO_FB" | jq -r '.policy.healthy')" = "true" ] || fail "fallback not healthy"
[ "$(printf '%s' "$STATUS_FB" | jq -r '.session.state')" = "SUCCEEDED" ] || fail "fallback build state"
pass "crashing policy worker with --policy-fallback-on-worker-failure activates rust-fallback and build succeeds"
stop_daemon "$HOME2"

# ---------------------------------------------------------------------------
# 3. Hard coordinator crash (SIGKILL) + restart recovery
# ---------------------------------------------------------------------------
HOME3="$TMP/home3"
SOCK3="$HOME3/run/coordinator.sock"
start_daemon "$HOME3"
WS_CRASH="$TMP/ws-crash"
copy_fixture rn-expo-app "$WS_CRASH"
: > "$WS_CRASH/.fixture-slow"
SUBMIT_CRASH="$("$CLIENT" --socket "$SOCK3" session.submit "$(jq -n --arg w "$WS_CRASH" '{workspace:$w, artifact:"apk"}')")"
SID_CRASH="$(printf '%s' "$SUBMIT_CRASH" | jq -r '.session.id')"
wait_state "$SOCK3" "$SID_CRASH" RUNNING 10 >/dev/null || fail "crash build never reached RUNNING"
CRASH_PID="$(wait_live_started_pid "$SOCK3" "$SID_CRASH" 10)" || fail "crash build process not alive"
kill -KILL "$COORD_PID"
wait "$COORD_PID" 2>/dev/null || true
COORD_PID=""
sleep 0.15
kill -0 "$CRASH_PID" 2>/dev/null || fail "orphaned build process expected alive after SIGKILL"
start_daemon "$HOME3"
STATUS_REC="$(wait_state "$SOCK3" "$SID_CRASH" FAILED 10)" || fail "recovered session should be FAILED: $STATUS_REC"
[ "$(printf '%s' "$STATUS_REC" | jq -r '[.events[] | select(.type=="session.interrupted")][-1].payload.reason')" = "coordinator_restart" ] \
    || fail "recovered session missing session.interrupted coordinator_restart"
[ "$(printf '%s' "$STATUS_REC" | jq -r '[.events[] | select(.type=="process.reconciliation")][-1].payload.outcome')" = "terminated" ] \
    || fail "recovered process not reconciled as terminated"
[ "$(printf '%s' "$STATUS_REC" | jq -r '[.events[] | select(.type=="process.reconciliation")][-1].payload.confirmed')" = "true" ] \
    || fail "recovered process termination not confirmed"
sleep 0.1
if kill -0 "$CRASH_PID" 2>/dev/null; then fail "orphaned pid $CRASH_PID still alive after restart recovery"; fi
[ "$(printf '%s' "$STATUS_REC" | jq -r '.reservation')" = "null" ] || fail "recovery left reservation"
[ "$(printf '%s' "$STATUS_REC" | jq -r '[.events[].payload.to? // empty] | index("SUCCEEDED") | not')" = "true" ] \
    || fail "interrupted session must never reach SUCCEEDED"
pass "SIGKILL crash leaves orphan; restart recovery reconciles owned identity, terminates pid $CRASH_PID, marks session FAILED, releases reservation"
stop_daemon "$HOME3"

echo
echo "ALL E2E CHECKS PASSED ($PASS_COUNT)"
