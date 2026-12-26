#!/usr/bin/env bash
# Hope full integrated e2e: real Rust coordinator + real Blood policy worker
# (core/blood/policy/hope-policy) + real Blood CLI (core/blood/cli/hope), with
# the fake Gradle/SDK/JDK toolchain fixtures. Covers doctor, APK/AAB builds,
# failure/verification exit codes, cancellation, sessions/control commands,
# reports, concurrent admission driven by Blood proposals, queued pause/resume/
# cancel under capacity pressure, and crash/restart recovery.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo build (workspace)"
cargo build --manifest-path core/rust/Cargo.toml --quiet

BLOOD_POLICY="$ROOT/core/blood/policy/hope-policy"
BLOOD_CLI="$ROOT/core/blood/cli/hope"
echo "==> building Blood policy worker and CLI"
(cd "$ROOT/core/blood" && blood build hope_policy.main -o policy/hope-policy \
    && blood build hope_cli.main -o cli/hope)
[ -x "$BLOOD_POLICY" ] || { echo "missing Blood policy worker: $BLOOD_POLICY" >&2; exit 1; }
[ -x "$BLOOD_CLI" ] || { echo "missing Blood CLI: $BLOOD_CLI" >&2; exit 1; }

COORD="$ROOT/core/rust/target/debug/hope-coordinator"
CLIENT="$ROOT/core/rust/target/debug/hope-client"
[ -x "$COORD" ] || { echo "missing coordinator binary: $COORD" >&2; exit 1; }
[ -x "$CLIENT" ] || { echo "missing client binary: $CLIENT" >&2; exit 1; }

SDK="$ROOT/fixtures/fake-toolchain/fake-sdk"
JDK="$ROOT/fixtures/fake-toolchain/fake-jdk"
APKSIGNER="$SDK/build-tools/34.0.0/apksigner"
JARSIGNER="$JDK/bin/jarsigner"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/hope-full.XXXXXX")"
COORD_PID=""
BG_PIDS=""
PASS_COUNT=0

cleanup() {
    if [ -n "$COORD_PID" ] && kill -0 "$COORD_PID" 2>/dev/null; then
        kill -TERM "$COORD_PID" 2>/dev/null || true
        wait "$COORD_PID" 2>/dev/null || true
    fi
    for pid in $BG_PIDS; do
        if kill -0 "$pid" 2>/dev/null; then
            kill -TERM "$pid" 2>/dev/null || true
        fi
    done
    rm -rf "$TMP"
}
trap cleanup EXIT

pass() { echo "PASS $1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { echo "FAIL $1" >&2; exit 1; }
note() { echo "  - $1"; }

copy_fixture() { # copy_fixture <fixture> <dest>
    cp -R "$ROOT/fixtures/$1" "$2"
    printf '%s' "$(cd "$2" && pwd -P)"
}

start_coord() { # start_coord <home> <memory-cap-mb> <safety-reserve-mb>
    local home="$1" cap="$2" reserve="$3"
    mkdir -p "$home"
    "$COORD" \
        --home "$home" \
        --telemetry-interval-ms 0 \
        --idle-grace-ms 60000 \
        --memory-cap-mb "$cap" \
        --safety-reserve-mb "$reserve" \
        --disk-reserve-mb 64 \
        --partial-frame-timeout-ms 500 \
        --write-timeout-ms 1000 \
        --cancel-grace-ms 500 \
        --cancel-kill-wait-ms 1000 \
        --android-sdk "$SDK" \
        --jdk-home "$JDK" \
        --apksigner "$APKSIGNER" \
        --jarsigner "$JARSIGNER" \
        --flutter "$ROOT/fixtures/fake-toolchain/fake-flutter" \
        --policy-worker "$BLOOD_POLICY" \
        >"$home/coordinator.log" 2>&1 &
    COORD_PID=$!
    local socket="$home/run/coordinator.sock"
    local deadline=$((SECONDS + 10))
    local hello=""
    while [ "$SECONDS" -lt "$deadline" ]; do
        if hello="$("$CLIENT" --socket "$socket" hello 2>/dev/null)"; then
            if [ "$(printf '%s' "$hello" | jq -r '.policy.engine // empty')" = "blood-policy" ] \
                && [ "$(printf '%s' "$hello" | jq -r '.policy.healthy // empty')" = "true" ]; then
                return 0
            fi
        fi
        if ! kill -0 "$COORD_PID" 2>/dev/null; then
            echo "coordinator exited during startup:" >&2
            sed -n '1,40p' "$home/coordinator.log" >&2 || true
            return 1
        fi
        sleep 0.05
    done
    echo "coordinator did not become ready with healthy blood-policy worker" >&2
    sed -n '1,40p' "$home/coordinator.log" >&2 || true
    return 1
}

stop_coord() { # stop_coord <home>
    local home="$1"
    local socket="$home/run/coordinator.sock"
    kill -TERM "$COORD_PID"
    local rc=0
    wait "$COORD_PID" || rc=$?
    COORD_PID=""
    [ "$rc" -eq 0 ] || fail "coordinator SIGTERM exit code $rc"
    [ ! -S "$socket" ] || fail "socket $socket still present after shutdown"
}

wait_sid_state() { # wait_sid_state <socket> <sid> <regex> [timeout]
    local socket="$1" sid="$2" pattern="$3" timeout="${4:-20}"
    local deadline=$((SECONDS + timeout)) out="" state=""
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

wait_sid_log() { # wait_sid_log <socket> <sid> <text> [timeout]
    local socket="$1" sid="$2" text="$3" timeout="${4:-10}"
    local deadline=$((SECONDS + timeout)) out=""
    while [ "$SECONDS" -lt "$deadline" ]; do
        out="$("$CLIENT" --socket "$socket" session.status "{\"session_id\":\"$sid\"}" 2>/dev/null || true)"
        if printf '%s' "$out" | jq -e --arg t "$text" 'any(.logs.lines[]?; contains($t))' >/dev/null 2>&1; then
            printf '%s' "$out"
            return 0
        fi
        sleep 0.05
    done
    echo "timed out waiting for log line '$text' in session $sid; last: $out" >&2
    return 1
}

wait_list_state() { # wait_list_state <home> <state> <min-count> [timeout]
    local home="$1" state="$2" min="$3" timeout="${4:-15}"
    local deadline=$((SECONDS + timeout)) out=""
    while [ "$SECONDS" -lt "$deadline" ]; do
        out="$("$BLOOD_CLI" --home "$home" sessions list 2>/dev/null || true)"
        if [ "$(printf '%s' "$out" | jq -r --arg s "$state" '[.sessions[]? | select(.state == $s)] | length' 2>/dev/null || echo 0)" -ge "$min" ]; then
            printf '%s' "$out"
            return 0
        fi
        sleep 0.05
    done
    echo "timed out waiting for $min session(s) in $state; last: $out" >&2
    return 1
}

wait_bg() { set +e; wait "$1"; WAIT_RC=$?; set -e; }

fetch_events() { # fetch_events <socket> -> one compact event JSON per line
    local socket="$1"
    "$CLIENT" --socket "$socket" --events 900 --timeout-ms 400 events.subscribe '{"last_seq":0}' 2>/dev/null \
        | grep '^{"version":1,"session_id"' || true
}

# ---------------------------------------------------------------------------
# Section A: HOME1 — doctor, APK/AAB/fail/unsigned/cancel, reports, concurrent
# Blood-driven admission.
# ---------------------------------------------------------------------------
HOME1="$TMP/home1"
SOCK1="$HOME1/run/coordinator.sock"
start_coord "$HOME1" 2048 128 || fail "HOME1 coordinator did not start"

HELLO1="$("$CLIENT" --socket "$SOCK1" hello)"
[ "$(printf '%s' "$HELLO1" | jq -r '.server')" = "hope-coordinator" ] || fail "hello server"
[ "$(printf '%s' "$HELLO1" | jq -r '.policy.engine')" = "blood-policy" ] || fail "hello policy engine: $HELLO1"
[ "$(printf '%s' "$HELLO1" | jq -r '.policy.healthy')" = "true" ] || fail "hello policy healthy: $HELLO1"
GOV1="$("$CLIENT" --socket "$SOCK1" governor.snapshot)"
[ "$(printf '%s' "$GOV1" | jq -r '.policy.engine')" = "blood-policy" ] || fail "governor.snapshot policy engine"
[ "$(printf '%s' "$GOV1" | jq -r '.policy.healthy')" = "true" ] || fail "governor.snapshot policy healthy"
CAPACITY_MEM="$(printf '%s' "$GOV1" | jq -r '.governor.capacity.memory_bytes')"
pass "coordinator runs real Blood worker: hello + governor.snapshot report engine=blood-policy healthy=true"

DOCTOR="$("$BLOOD_CLI" --home "$HOME1" doctor)"
printf '%s' "$DOCTOR" | jq -e '.ok == true and .hello.server == "hope-coordinator" and .hello.policy.engine == "blood-policy" and .hello.policy.healthy == true and (.governor.governor.pressure | type == "string") and (.hello.capabilities | index("toolchain.report") != null) and (.toolchain.android_sdk | type == "object") and (.toolchain.jdk | type == "object") and (.toolchain.compatible | type == "boolean")' >/dev/null \
    || fail "doctor output unexpected: $DOCTOR"
"$BLOOD_CLI" --home "$HOME1" governor snapshot > "$TMP/gov.json"
printf '%s' "$(cat "$TMP/gov.json")" | jq -e '.policy.engine == "blood-policy" and .policy.healthy == true' >/dev/null \
    || fail "hope governor snapshot unexpected"
pass "Blood CLI doctor reports toolchain versions/capabilities + governor snapshot with real Blood worker"

# APK build
WS_APK="$(copy_fixture rn-expo-app "$TMP/ws-apk")"
set +e
(cd "$WS_APK" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/apk.json" 2> "$TMP/apk.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "hope build --apk exited $RC: $(cat "$TMP/apk.err")"
SID_APK="$(jq -r '.session.id' "$TMP/apk.json")"
jq -e '.session.state == "SUCCEEDED"' "$TMP/apk.json" >/dev/null || fail "apk build not SUCCEEDED"
jq -e '[.events[] | select(.type == "session.state_changed") | .payload.to] | index("RESERVED") and index("RUNNING") and index("VERIFYING") and index("SUCCEEDED")' "$TMP/apk.json" >/dev/null \
    || fail "apk lifecycle missing states"
jq -e '[.events[] | select(.type == "reservation.created")] | length == 1 and (.[0].payload.memory_bytes > 0)' "$TMP/apk.json" >/dev/null \
    || fail "apk reservation.created missing"
jq -e '[.events[] | select(.type == "reservation.released")] | length == 1' "$TMP/apk.json" >/dev/null \
    || fail "apk reservation.released missing"
VER_APK="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/apk.json")"
[ "$(printf '%s' "$VER_APK" | jq -r '.payload.verified')" = "true" ] || fail "apk verification failed"
[ "$(printf '%s' "$VER_APK" | jq -r '.payload.artifacts[0].verifier')" = "apksigner" ] || fail "apk verifier"
APK_PATH="$(printf '%s' "$VER_APK" | jq -r '.payload.artifacts[0].path')"
[ -f "$APK_PATH" ] || fail "apk artifact missing: $APK_PATH"
case "$APK_PATH" in
    "$WS_APK"/android/app/build/outputs/apk/release/*.apk) ;;
    *) fail "apk artifact path unexpected: $APK_PATH" ;;
esac
grep -q '^PK-VALID-APK' "$APK_PATH" || fail "apk artifact marker wrong"
[ "$(jq -r '.reservation' "$TMP/apk.json")" = "null" ] || fail "apk reservation not released in status"
pass "hope build --apk exits 0, SUCCEEDED, apksigner verified artifact on disk, reservation released"

# AAB build
WS_AAB="$(copy_fixture rn-expo-app "$TMP/ws-aab")"
set +e
(cd "$WS_AAB" && "$BLOOD_CLI" --home "$HOME1" build --aab > "$TMP/aab.json" 2> "$TMP/aab.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "hope build --aab exited $RC: $(cat "$TMP/aab.err")"
SID_AAB="$(jq -r '.session.id' "$TMP/aab.json")"
jq -e '.session.state == "SUCCEEDED"' "$TMP/aab.json" >/dev/null || fail "aab build not SUCCEEDED"
VER_AAB="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/aab.json")"
[ "$(printf '%s' "$VER_AAB" | jq -r '.payload.verified')" = "true" ] || fail "aab verification failed"
[ "$(printf '%s' "$VER_AAB" | jq -r '.payload.artifacts[0].verifier')" = "jarsigner" ] || fail "aab verifier"
AAB_PATH="$(printf '%s' "$VER_AAB" | jq -r '.payload.artifacts[0].path')"
[ -f "$AAB_PATH" ] || fail "aab artifact missing: $AAB_PATH"
grep -q '^AAB-VERIFIED' "$AAB_PATH" || fail "aab artifact marker wrong"
pass "hope build --aab exits 0, SUCCEEDED, jarsigner verified artifact on disk"

# Flutter APK + AAB builds (P1 adapter, fake flutter executable)
WS_FLUTTER="$(copy_fixture flutter-app "$TMP/ws-flutter")"
set +e
(cd "$WS_FLUTTER" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/flutter-apk.json" 2> "$TMP/flutter-apk.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "flutter build --apk exited $RC: $(cat "$TMP/flutter-apk.err")"
jq -e '.session.state == "SUCCEEDED" and .session.spec.adapter == "flutter" and .session.spec.framework == "flutter"' "$TMP/flutter-apk.json" >/dev/null \
    || fail "flutter apk build unexpected: $(cat "$TMP/flutter-apk.json")"
VER_FAPK="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/flutter-apk.json")"
[ "$(printf '%s' "$VER_FAPK" | jq -r '.payload.verified')" = "true" ] || fail "flutter apk verification failed: $VER_FAPK"
[ "$(printf '%s' "$VER_FAPK" | jq -r '.payload.artifacts[0].verifier')" = "apksigner" ] || fail "flutter apk verifier"
FAPK_PATH="$(printf '%s' "$VER_FAPK" | jq -r '.payload.artifacts[0].path')"
grep -q '^PK-VALID-APK fixture flutter' "$FAPK_PATH" || fail "flutter apk artifact marker wrong: $FAPK_PATH"
set +e
(cd "$WS_FLUTTER" && "$BLOOD_CLI" --home "$HOME1" build --aab > "$TMP/flutter-aab.json" 2> "$TMP/flutter-aab.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "flutter build --aab exited $RC: $(cat "$TMP/flutter-aab.err")"
VER_FAAB="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/flutter-aab.json")"
[ "$(printf '%s' "$VER_FAAB" | jq -r '.payload.verified')" = "true" ] || fail "flutter aab verification failed: $VER_FAAB"
[ "$(printf '%s' "$VER_FAAB" | jq -r '.payload.artifacts[0].verifier')" = "jarsigner" ] || fail "flutter aab verifier"
FAAB_PATH="$(printf '%s' "$VER_FAAB" | jq -r '.payload.artifacts[0].path')"
grep -q '^AAB-VERIFIED fixture flutter' "$FAAB_PATH" || fail "flutter aab artifact marker wrong: $FAAB_PATH"
pass "Flutter adapter: hope build --apk/--aab exits 0, SUCCEEDED, artifacts verified (apksigner/jarsigner)"

# Flutter unsigned artifact -> exit 5
WS_FLUTTER_UNSIGNED="$(copy_fixture flutter-app "$TMP/ws-flutter-unsigned")"
: > "$WS_FLUTTER_UNSIGNED/.fixture-unsigned"
set +e
(cd "$WS_FLUTTER_UNSIGNED" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/flutter-unsigned.json" 2> "$TMP/flutter-unsigned.err")
RC=$?
set -e
[ "$RC" -eq 5 ] || fail "flutter unsigned expected exit 5, got $RC: $(cat "$TMP/flutter-unsigned.err")"
jq -e '.session.state == "FAILED"' "$TMP/flutter-unsigned.json" >/dev/null || fail "flutter unsigned state"
jq -e '[.events[] | select(.type == "session.state_changed" and .payload.to == "FAILED")][-1].payload.error_code == "HOPE_VERIFY_FAILED"' "$TMP/flutter-unsigned.json" >/dev/null \
    || fail "flutter unsigned error code"
jq -e '[.events[].payload.to? // empty] | index("SUCCEEDED") | not' "$TMP/flutter-unsigned.json" >/dev/null || fail "flutter unsigned reached SUCCEEDED"
pass "Flutter unsigned artifact: hope build --apk exits 5, FAILED HOPE_VERIFY_FAILED, never SUCCEEDED"

# Kotlin Android APK + AAB builds (P1 adapter)
WS_KOTLIN="$(copy_fixture kotlin-app "$TMP/ws-kotlin")"
set +e
(cd "$WS_KOTLIN" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/kotlin-apk.json" 2> "$TMP/kotlin-apk.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "kotlin build --apk exited $RC: $(cat "$TMP/kotlin-apk.err")"
jq -e '.session.state == "SUCCEEDED" and .session.spec.adapter == "kotlin" and .session.spec.framework == "kotlin"' "$TMP/kotlin-apk.json" >/dev/null \
    || fail "kotlin apk build unexpected: $(cat "$TMP/kotlin-apk.json")"
VER_KAPK="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/kotlin-apk.json")"
[ "$(printf '%s' "$VER_KAPK" | jq -r '.payload.verified')" = "true" ] || fail "kotlin apk verification failed: $VER_KAPK"
[ "$(printf '%s' "$VER_KAPK" | jq -r '.payload.artifacts[0].verifier')" = "apksigner" ] || fail "kotlin apk verifier"
KAPK_PATH="$(printf '%s' "$VER_KAPK" | jq -r '.payload.artifacts[0].path')"
grep -q '^PK-VALID-APK fixture kotlin' "$KAPK_PATH" || fail "kotlin apk marker wrong: $KAPK_PATH"
set +e
(cd "$WS_KOTLIN" && "$BLOOD_CLI" --home "$HOME1" build --aab > "$TMP/kotlin-aab.json" 2> "$TMP/kotlin-aab.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "kotlin build --aab exited $RC: $(cat "$TMP/kotlin-aab.err")"
VER_KAAB="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/kotlin-aab.json")"
[ "$(printf '%s' "$VER_KAAB" | jq -r '.payload.verified')" = "true" ] || fail "kotlin aab verification failed: $VER_KAAB"
[ "$(printf '%s' "$VER_KAAB" | jq -r '.payload.artifacts[0].verifier')" = "jarsigner" ] || fail "kotlin aab verifier"
KAAB_PATH="$(printf '%s' "$VER_KAAB" | jq -r '.payload.artifacts[0].path')"
grep -q '^AAB-VERIFIED fixture kotlin' "$KAAB_PATH" || fail "kotlin aab marker wrong: $KAAB_PATH"
pass "Kotlin adapter: hope build --apk/--aab exits 0, SUCCEEDED, artifacts verified (apksigner/jarsigner)"

# Kotlin product flavors: explicit --flavor drives assembleFreeRelease
WS_KOTLIN_FLAVOR="$(copy_fixture kotlin-app "$TMP/ws-kotlin-flavor")"
python3 - "$WS_KOTLIN_FLAVOR/app/build.gradle.kts" <<'PYMOD'
import sys
from pathlib import Path
path = Path(sys.argv[1])
text = path.read_text()
block = '''    productFlavors {
        create("free") {
            dimension = "tier"
        }
        create("paid") {
            dimension = "tier"
        }
    }
'''
if "    buildTypes {" not in text:
    raise SystemExit("buildTypes block missing")
path.write_text(text.replace("    buildTypes {", block + "    buildTypes {", 1))
PYMOD
set +e
(cd "$WS_KOTLIN_FLAVOR" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/kotlin-missing-flavor.json" 2> "$TMP/kotlin-missing-flavor.err")
RC=$?
set -e
[ "$RC" -eq 3 ] || fail "kotlin missing flavor expected exit 3, got $RC: $(cat "$TMP/kotlin-missing-flavor.err")"
set +e
(cd "$WS_KOTLIN_FLAVOR" && "$BLOOD_CLI" --home "$HOME1" build --apk --flavor free > "$TMP/kotlin-flavor.json" 2> "$TMP/kotlin-flavor.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "kotlin flavored build exited $RC: $(cat "$TMP/kotlin-flavor.err")"
jq -e '.session.state == "SUCCEEDED" and .session.spec.flavor == "free"' "$TMP/kotlin-flavor.json" >/dev/null || fail "kotlin flavor build state"
VER_KFLAVOR="$(jq -c '[.events[] | select(.type == "artifact.verification")][-1]' "$TMP/kotlin-flavor.json")"
KFLAVOR_PATH="$(printf '%s' "$VER_KFLAVOR" | jq -r '.payload.artifacts[0].path')"
case "$KFLAVOR_PATH" in
    "$WS_KOTLIN_FLAVOR"/app/build/outputs/apk/free/release/app-free-release.apk) ;;
    *) fail "kotlin flavored artifact path unexpected: $KFLAVOR_PATH" ;;
esac
grep -q '^PK-VALID-APK fixture kotlin.*assembleFreeRelease' "$KFLAVOR_PATH" || fail "kotlin flavored marker wrong: $KFLAVOR_PATH"
pass "Kotlin product flavors: missing --flavor rejected (exit 3), --flavor free builds assembleFreeRelease and verifies free APK"

# Gradle failure fixture -> exit 4
WS_FAIL="$(copy_fixture rn-expo-app "$TMP/ws-fail")"
: > "$WS_FAIL/.fixture-fail"
set +e
(cd "$WS_FAIL" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/fail.json" 2> "$TMP/fail.err")
RC=$?
set -e
[ "$RC" -eq 4 ] || fail "failure fixture expected exit 4, got $RC: $(cat "$TMP/fail.err")"
SID_FAIL="$(jq -r '.session.id' "$TMP/fail.json")"
jq -e '.session.state == "FAILED"' "$TMP/fail.json" >/dev/null || fail "failure fixture state"
jq -e '[.events[] | select(.type == "session.state_changed" and .payload.to == "FAILED")][-1].payload.error_code == "HOPE_BUILD_FAILED"' "$TMP/fail.json" >/dev/null \
    || fail "failure fixture error_code"
jq -e '[.events[] | select(.type == "process.exited")][-1].payload.exit_code == 1' "$TMP/fail.json" >/dev/null \
    || fail "failure fixture process exit_code"
jq -e '[.events[] | select(.type == "artifact.verification")] | length == 0' "$TMP/fail.json" >/dev/null \
    || fail "failure fixture must not verify an artifact"
pass "failure fixture: hope build --apk exits 4, FAILED HOPE_BUILD_FAILED, exit_code 1, no verification"

# Unsigned artifact fixture -> exit 5
WS_UNSIGNED="$(copy_fixture rn-expo-app "$TMP/ws-unsigned")"
: > "$WS_UNSIGNED/.fixture-unsigned"
set +e
(cd "$WS_UNSIGNED" && "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/unsigned.json" 2> "$TMP/unsigned.err")
RC=$?
set -e
[ "$RC" -eq 5 ] || fail "unsigned fixture expected exit 5, got $RC: $(cat "$TMP/unsigned.err")"
SID_UNSIGNED="$(jq -r '.session.id' "$TMP/unsigned.json")"
jq -e '.session.state == "FAILED"' "$TMP/unsigned.json" >/dev/null || fail "unsigned fixture state"
jq -e '[.events[] | select(.type == "artifact.verification")][-1].payload.verified == false and ([.events[] | select(.type == "artifact.verification")][-1].payload.code == "HOPE_VERIFY_FAILED")' "$TMP/unsigned.json" >/dev/null \
    || fail "unsigned fixture verification event"
jq -e '[.events[] | select(.type == "session.state_changed" and .payload.to == "FAILED")][-1].payload.error_code == "HOPE_VERIFY_FAILED"' "$TMP/unsigned.json" >/dev/null \
    || fail "unsigned fixture error_code"
jq -e '[.events[].payload.to? // empty] | index("SUCCEEDED") | not' "$TMP/unsigned.json" >/dev/null \
    || fail "unsigned fixture reached SUCCEEDED"
pass "unsigned fixture: hope build --apk exits 5, FAILED HOPE_VERIFY_FAILED, never SUCCEEDED"

# Cancel a running build via Blood CLI Ctrl-C (SIGINT) -> exit 6
WS_SLOW="$(copy_fixture rn-expo-app "$TMP/ws-slow")"
: > "$WS_SLOW/.fixture-slow"
( cd "$WS_SLOW" && exec "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/slow-int.json" 2> "$TMP/slow-int.err" ) &
SLOW_INT_PID=$!
BG_PIDS="$BG_PIDS $SLOW_INT_PID"
LIST1="$(wait_list_state "$HOME1" RUNNING 1 10)" || fail "slow build never reached RUNNING"
SID_SLOW_INT="$(printf '%s' "$LIST1" | jq -r '.sessions[] | select(.state == "RUNNING") | .id' | head -1)"
STATUS_SLOW="$(wait_sid_log "$SOCK1" "$SID_SLOW_INT" "sleeping fixture build" 10)" \
    || fail "slow build log never appeared"
SLOW_INT_PROC="$(printf '%s' "$STATUS_SLOW" | jq -r '[.events[] | select(.type == "process.started")][-1].payload.pid')"
[ -n "$SLOW_INT_PROC" ] && kill -0 "$SLOW_INT_PROC" 2>/dev/null || fail "slow build process not alive"
kill -INT "$SLOW_INT_PID"
wait_bg "$SLOW_INT_PID"
[ "$WAIT_RC" -eq 6 ] || fail "SIGINT cancel expected CLI exit 6, got $WAIT_RC: $(cat "$TMP/slow-int.err")"
jq -e '.session.state == "CANCELLED" and .cleanup.confirmed == true' "$TMP/slow-int.json" >/dev/null \
    || fail "SIGINT cancel output: $(cat "$TMP/slow-int.json")"
INT_STATUS="$("$CLIENT" --socket "$SOCK1" session.status "{\"session_id\":\"$SID_SLOW_INT\"}")"
printf '%s' "$INT_STATUS" | jq -e '.session.state == "CANCELLED" and ([.events[] | select(.type == "process.exited")][-1].payload | .cancelled == true and .cleanup_confirmed == true)' >/dev/null \
    || fail "SIGINT cancel process cleanup not confirmed: $INT_STATUS"
sleep 0.1
if kill -0 "$SLOW_INT_PROC" 2>/dev/null; then fail "cancelled build pid $SLOW_INT_PROC still alive"; fi
pass "Ctrl-C on hope build cancels running build, CLI exits 6, CANCELLED with confirmed cleanup (pid $SLOW_INT_PROC dead)"

# Report json/text
"$BLOOD_CLI" --home "$HOME1" report "$SID_APK" --format json > "$TMP/report.json"
jq -e --arg sid "$SID_APK" '.kind == "session" and .session.id == $sid and .session.state == "SUCCEEDED" and (.events | length) >= 10 and (.logs.lines | length) > 0' "$TMP/report.json" >/dev/null \
    || fail "report json unexpected"
if ! "$BLOOD_CLI" --home "$HOME1" report "$SID_APK" > "$TMP/report-default.json" 2>/dev/null; then fail "report default format failed"; fi
jq -e --arg sid "$SID_APK" '.session.id == $sid' "$TMP/report-default.json" >/dev/null || fail "report default format not json"
"$BLOOD_CLI" --home "$HOME1" report "$SID_APK" --format text > "$TMP/report.txt"
grep -q "^session $SID_APK$" "$TMP/report.txt" || fail "report text missing session line"
grep -q "^state SUCCEEDED$" "$TMP/report.txt" || fail "report text missing state line"
grep -q "^events " "$TMP/report.txt" || fail "report text missing events line"
grep -q "artifact.verification" "$TMP/report.txt" || fail "report text missing artifact.verification event"
pass "hope report --format json/default/text renders SUCCEEDED session with events and logs"

# Sessions list shows all terminal sessions so far
LIST_NOW="$("$BLOOD_CLI" --home "$HOME1" sessions list)"
printf '%s' "$LIST_NOW" | jq -e --arg apk "$SID_APK" --arg aab "$SID_AAB" --arg fail "$SID_FAIL" --arg uns "$SID_UNSIGNED" --arg sl "$SID_SLOW_INT" \
    '([.sessions[].id] | index($apk) and index($aab) and index($fail) and index($uns) and index($sl))' >/dev/null \
    || fail "sessions list missing sessions"
pass "hope sessions list reports all sessions"

# Unknown-demand build runs alone: a never-built fingerprint crosses the wire
# with memory_bytes=0, so Blood holds it behind an active reservation and then
# admits it exclusively with all available memory.
UK_WS="$(copy_fixture rn-expo-app "$TMP/ws-known-slow")"; : > "$UK_WS/.fixture-slow"
UU_WS="$(copy_fixture rn-expo-flavored "$TMP/ws-unknown-slow")"; : > "$UU_WS/.fixture-slow"
( cd "$UK_WS" && exec "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/uk.json" 2> "$TMP/uk.err" ) & UK_PID=$!
BG_PIDS="$BG_PIDS $UK_PID"
wait_list_state "$HOME1" RUNNING 1 10 >/dev/null || fail "known-profile slow build never reached RUNNING"
UK_SID="$(wait_list_state "$HOME1" RUNNING 1 10 | jq -r '.sessions[] | select(.state == "RUNNING") | .id' | head -1)"
wait_sid_log "$SOCK1" "$UK_SID" "sleeping fixture build" 10 >/dev/null || fail "known-profile slow build log missing"

( cd "$UU_WS" && exec "$BLOOD_CLI" --home "$HOME1" build --apk --flavor free > "$TMP/uu.json" 2> "$TMP/uu.err" ) & UU_PID=$!
BG_PIDS="$BG_PIDS $UU_PID"
LIST_U="$(wait_list_state "$HOME1" QUEUED 1 10)" || fail "unknown-demand build was not held behind the active reservation"
SID_UU="$(printf '%s' "$LIST_U" | jq -r '.sessions[] | select(.state == "QUEUED") | .id' | head -1)"
sleep 0.2
UU_ST="$("$CLIENT" --socket "$SOCK1" session.status "{\"session_id\":\"$SID_UU\"}")"
printf '%s' "$UU_ST" | jq -e '.session.state == "QUEUED" and ([.events[] | select(.type == "reservation.created")] | length == 0)' >/dev/null \
    || fail "unknown-demand build was admitted while another reservation was active: $UU_ST"
"$BLOOD_CLI" --home "$HOME1" sessions cancel "$UK_SID" | jq -e '.session.state == "CANCELLED" and .cleanup.confirmed == true' >/dev/null \
    || fail "known-profile slow cancel failed"
wait_bg "$UK_PID"
[ "$WAIT_RC" -eq 6 ] || fail "known-profile slow build expected exit 6, got $WAIT_RC"
LIST_U2="$(wait_list_state "$HOME1" RUNNING 1 10)" || fail "unknown-demand build was not admitted after capacity was released"
SID_UU_RUN="$(printf '%s' "$LIST_U2" | jq -r '.sessions[] | select(.state == "RUNNING") | .id' | head -1)"
[ "$SID_UU_RUN" = "$SID_UU" ] || fail "unexpected running session after release: $SID_UU_RUN vs $SID_UU"
UU_RUN="$(wait_sid_log "$SOCK1" "$SID_UU" "sleeping fixture build" 10)" || fail "unknown-demand build log missing"
UU_PROC="$(printf '%s' "$UU_RUN" | jq -r '[.events[] | select(.type == "process.started")][-1].payload.pid')"
kill -0 "$UU_PROC" 2>/dev/null || fail "unknown-demand build process not alive"
UU_RES="$(printf '%s' "$UU_RUN" | jq -r '[.events[] | select(.type == "reservation.created")][-1].payload.memory_bytes')"
[ "$UU_RES" = "$CAPACITY_MEM" ] || fail "unknown-demand reservation should be all available memory ($CAPACITY_MEM), got $UU_RES"
"$BLOOD_CLI" --home "$HOME1" sessions cancel "$SID_UU" | jq -e '.session.state == "CANCELLED" and .cleanup.confirmed == true' >/dev/null \
    || fail "unknown-demand cancel failed"
wait_bg "$UU_PID"
[ "$WAIT_RC" -eq 6 ] || fail "unknown-demand build expected exit 6, got $WAIT_RC"
sleep 0.1
if kill -0 "$UU_PROC" 2>/dev/null; then fail "unknown-demand cancelled pid $UU_PROC still alive"; fi
pass "unknown-demand build (memory_bytes=0 on wire) is held while active reservation exists, then admitted exclusively by Blood with full available memory ($CAPACITY_MEM)"

# Concurrent sessions admitted through Blood policy proposals.
# ws-apk build recorded an APK profile (~16 MiB), so four 16 MiB slow builds fit
# together and Blood proposes all four at once.
CWS1="$(copy_fixture rn-expo-app "$TMP/ws-c1")"; : > "$CWS1/.fixture-slow"
CWS2="$(copy_fixture rn-expo-app "$TMP/ws-c2")"; : > "$CWS2/.fixture-slow"
CWS3="$(copy_fixture rn-expo-app "$TMP/ws-c3")"; : > "$CWS3/.fixture-slow"
CWS4="$(copy_fixture rn-expo-app "$TMP/ws-c4")"; : > "$CWS4/.fixture-slow"
( cd "$CWS1" && exec "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/c1.json" 2> "$TMP/c1.err" ) & CP1=$!
( cd "$CWS2" && exec "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/c2.json" 2> "$TMP/c2.err" ) & CP2=$!
( cd "$CWS3" && exec "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/c3.json" 2> "$TMP/c3.err" ) & CP3=$!
( cd "$CWS4" && exec "$BLOOD_CLI" --home "$HOME1" build --apk > "$TMP/c4.json" 2> "$TMP/c4.err" ) & CP4=$!
BG_PIDS="$BG_PIDS $CP1 $CP2 $CP3 $CP4"
LIST_C="$(wait_list_state "$HOME1" RUNNING 4 15)" || fail "four concurrent builds did not all reach RUNNING"
CIDS=""
printf '%s' "$LIST_C" | jq -r '.sessions[] | select(.state == "RUNNING") | .id' > "$TMP/cids.txt"
while IFS= read -r line; do
    [ -n "$line" ] && CIDS="$CIDS $line"
done < "$TMP/cids.txt"
CCOUNT=0
for sid in $CIDS; do CCOUNT=$((CCOUNT + 1)); done
[ "$CCOUNT" -eq 4 ] || fail "expected 4 concurrent RUNNING sessions, got $CCOUNT: $LIST_C"
CPIDS=""
for sid in $CIDS; do
    st="$("$CLIENT" --socket "$SOCK1" session.status "{\"session_id\":\"$sid\"}")"
    pid="$(printf '%s' "$st" | jq -r '[.events[] | select(.type == "process.started")][-1].payload.pid')"
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || fail "concurrent build $sid process not alive"
    if [ -z "$CPIDS" ]; then CPIDS="$pid"; else CPIDS="$CPIDS $pid"; fi
done
DISTINCT="$(for p in $CPIDS; do echo "$p"; done | sort -u | wc -l | tr -d ' ')"
[ "$DISTINCT" -eq 4 ] || fail "expected 4 distinct build pids, got $CPIDS"
pass "four concurrent slow builds are all RUNNING simultaneously with distinct live pids via Blood proposals ($CPIDS)"

# Runtime policy update via Blood CLI: unsafe lowering is rejected while
# sessions run, then a safe cap change applies and preserves reservations.
GOV_PRE="$("$CLIENT" --socket "$SOCK1" governor.snapshot)"
PRE_GEN="$(printf '%s' "$GOV_PRE" | jq -r '.governor.generation')"
PRE_RES="$(printf '%s' "$GOV_PRE" | jq -r '.governor.reserved_memory_bytes')"
[ "$PRE_RES" -gt 0 ] || fail "expected active reserved memory before governor.set rejection test: $GOV_PRE"
set +e
"$BLOOD_CLI" --home "$HOME1" governor set --max-memory 32MiB --safety-reserve 0 > "$TMP/gset-err.json" 2> "$TMP/gset-err.err"
RC=$?
set -e
[ "$RC" -eq 2 ] || fail "governor set lowering capacity below reservations expected exit 2 (HOPE_REQUEST_INVALID maps to usage), got $RC: $(cat "$TMP/gset-err.err")"
grep -q 'HOPE_REQUEST_INVALID' "$TMP/gset-err.err" || fail "governor set unsafe rejection missing HOPE_REQUEST_INVALID: $(cat "$TMP/gset-err.err")"
GOV_AFTER_ERR="$("$CLIENT" --socket "$SOCK1" governor.snapshot)"
printf '%s' "$GOV_AFTER_ERR" | jq -e --argjson gen "$PRE_GEN" '.governor.generation == $gen and .governor.reserved_memory_bytes > 0' >/dev/null \
    || fail "rejected governor.set mutated governor state: $GOV_AFTER_ERR"
for sid in $CIDS; do
    st="$("$CLIENT" --socket "$SOCK1" session.status "{\"session_id\":\"$sid\"}")"
    [ "$(printf '%s' "$st" | jq -r '.session.state')" = "RUNNING" ] || fail "rejected governor.set disturbed session $sid"
done
pass "governor.set below active reservations is rejected with exit 2 HOPE_REQUEST_INVALID and leaves generation/reservations/sessions untouched"

# Cancel all four concurrent sessions via hope sessions cancel.
for sid in $CIDS; do
    CANCEL_OUT="$("$BLOOD_CLI" --home "$HOME1" sessions cancel "$sid")"
    printf '%s' "$CANCEL_OUT" | jq -e '.session.state == "CANCELLED" and .cleanup.confirmed == true' >/dev/null \
        || fail "concurrent cancel failed for $sid: $CANCEL_OUT"
done
for n in 1 2 3 4; do
    case "$n" in
        1) bpid="$CP1"; out="$TMP/c1.json" ;;
        2) bpid="$CP2"; out="$TMP/c2.json" ;;
        3) bpid="$CP3"; out="$TMP/c3.json" ;;
        4) bpid="$CP4"; out="$TMP/c4.json" ;;
    esac
    wait_bg "$bpid"
    [ "$WAIT_RC" -eq 6 ] || fail "concurrent build $n expected CLI exit 6, got $WAIT_RC: $(cat "$out.err")"
    jq -e '.session.state == "CANCELLED"' "$out" >/dev/null || fail "concurrent build $n output state"
done
sleep 0.1
for p in $CPIDS; do
    if kill -0 "$p" 2>/dev/null; then fail "concurrent cancelled pid $p still alive"; fi
done
pass "hope sessions cancel terminates all four concurrent builds, cleanup confirmed, CLI exits 6, pids dead"

PRE_SET_GOV="$("$CLIENT" --socket "$SOCK1" governor.snapshot)"
PRE_SET_GEN="$(printf '%s' "$PRE_SET_GOV" | jq -r '.governor.generation')"
SET_OUT="$("$BLOOD_CLI" --home "$HOME1" governor set --max-memory 256MiB --safety-reserve 0)"
printf '%s' "$SET_OUT" | jq -e --argjson gen "$PRE_SET_GEN" '.changed == true and .governor.capacity.memory_cap_bytes == 268435456 and .governor.capacity.memory_bytes == 268435456 and .governor.capacity.safety_reserve_bytes == 0 and .governor.reserved_memory_bytes == 0 and .governor.generation == ($gen + 1)' >/dev/null \
    || fail "governor set output unexpected: $SET_OUT"
SET_GEN="$(printf '%s' "$SET_OUT" | jq -r '.governor.generation')"
SET_AGAIN="$("$BLOOD_CLI" --home "$HOME1" governor set --max-memory 256MiB --safety-reserve 0)"
printf '%s' "$SET_AGAIN" | jq -e --argjson gen "$SET_GEN" '.changed == false and .governor.generation == $gen and .governor.capacity.memory_bytes == 268435456' >/dev/null \
    || fail "idempotent governor set output unexpected: $SET_AGAIN"
set +e
"$BLOOD_CLI" --home "$HOME1" governor set --max-memory 0 > "$TMP/gset-bad.json" 2> "$TMP/gset-bad.err"
RC=$?
set -e
[ "$RC" -eq 2 ] || fail "governor set invalid size expected exit 2, got $RC: $(cat "$TMP/gset-bad.err")"
pass "Blood CLI governor set applies runtime policy, is idempotent, validates args, and updates governor state"

# Global events: Blood proposals really drive admission, no fallback, no policy-worker rejections.
fetch_events "$SOCK1" > "$TMP/events1.ndjson"
grep -q '"type":"policy.worker_ready"' "$TMP/events1.ndjson" || fail "missing policy.worker_ready event"
jq -e 'select(.type == "policy.worker_ready") | .payload.worker == "blood-policy"' "$TMP/events1.ndjson" >/dev/null \
    || fail "policy.worker_ready worker is not blood-policy"
if grep -q '"type":"policy.fallback_activated"' "$TMP/events1.ndjson"; then fail "fallback activated while Blood worker was healthy"; fi
if grep -q '"type":"policy.worker_failed"' "$TMP/events1.ndjson"; then fail "Blood worker failed while healthy"; fi
jq -s 'map(select(.type == "policy.proposal_applied")) | length >= 11' "$TMP/events1.ndjson" >/dev/null \
    || fail "expected >= 11 policy.proposal_applied events (5 earlier + 2 unknown-run + 4 concurrent), got: $(jq -s 'map(select(.type == "policy.proposal_applied")) | length' "$TMP/events1.ndjson")"
jq -s --arg sid "$SID_UU" --arg mem "$CAPACITY_MEM" 'map(select(.type == "policy.proposal_applied" and .payload.session_id == $sid and .payload.memory_bytes == ($mem | tonumber))) | length == 1' "$TMP/events1.ndjson" >/dev/null \
    || fail "unknown-demand session missing blood-policy applied event with full-memory reservation"
jq -s 'map(select(.type == "policy.proposal_applied")) | all(.payload.source == "policy-worker" and (.payload.candidate_id | startswith("blood-policy-")))' "$TMP/events1.ndjson" >/dev/null \
    || fail "policy.proposal_applied not from blood-policy worker: $(jq -c -s 'map(select(.type == "policy.proposal_applied"))' "$TMP/events1.ndjson" | head -c 500)"
jq -s --arg sid "$SID_APK" 'map(select(.type == "policy.proposal_applied" and .payload.session_id == $sid)) | length == 1' "$TMP/events1.ndjson" >/dev/null \
    || fail "apk session has no blood-policy policy.proposal_applied event"
for sid in $CIDS; do
    jq -s --arg sid "$sid" 'map(select(.type == "policy.proposal_applied" and .payload.session_id == $sid and .payload.source == "policy-worker" and (.payload.candidate_id | startswith("blood-policy-")))) | length == 1' "$TMP/events1.ndjson" >/dev/null \
        || fail "concurrent session $sid missing blood-policy applied event"
done
jq -s 'map(select(.type == "policy.proposal_rejected")) | all(.payload.source == "governor")' "$TMP/events1.ndjson" >/dev/null \
    || fail "unexpected rejection source (Blood proposals should only ever be stale-rejected by governor authority)"
jq -s --argjson gen "$PRE_SET_GEN" 'map(select(.type == "governor.policy_changed")) | length == 1 and (.[0].payload.changed == true and .[0].payload.memory_cap_bytes == 268435456 and .[0].payload.previous_generation == $gen and .[0].payload.generation == ($gen + 1))' "$TMP/events1.ndjson" >/dev/null \
    || fail "governor.policy_changed event missing or malformed: $(jq -c -s 'map(select(.type == "governor.policy_changed"))' "$TMP/events1.ndjson")"
pass "events prove Blood policy proposals drive admission (source=policy-worker, candidate_id=blood-policy-*, all 4 concurrent sessions, stale rejections only by governor)"

LIST_END="$("$BLOOD_CLI" --home "$HOME1" sessions list)"
jq -e '[.sessions[] | select(.state == "RUNNING" or .state == "RESERVED" or .state == "VERIFYING" or .state == "QUEUED")] | length == 0' <<<"$LIST_END" >/dev/null \
    || fail "non-terminal sessions remain: $LIST_END"
GOV_END="$("$CLIENT" --socket "$SOCK1" governor.snapshot)"
jq -e '.governor.active_reservations == 0 and .governor.reserved_memory_bytes == 0' <<<"$GOV_END" >/dev/null \
    || fail "governor reservations leaked: $GOV_END"
stop_coord "$HOME1"
pass "HOME1: all sessions terminal, reservations released, graceful SIGTERM shutdown exits 0 and removes socket"

# ---------------------------------------------------------------------------
# Section B: HOME2 — small capacity (31 MiB, no safety reserve). First APK
# build records a ~16 MiB profile; one slow build fits, a second stays QUEUED
# and is controlled with sessions pause/resume/cancel.
# ---------------------------------------------------------------------------
HOME2="$TMP/home2"
SOCK2="$HOME2/run/coordinator.sock"
start_coord "$HOME2" 31 0 || fail "HOME2 coordinator did not start"
GOV2="$("$CLIENT" --socket "$SOCK2" governor.snapshot)"
[ "$(printf '%s' "$GOV2" | jq -r '.governor.capacity.memory_bytes')" = "32505856" ] \
    || fail "HOME2 capacity not 31 MiB: $(printf '%s' "$GOV2" | jq -c '.governor.capacity')"
WS_QUICK="$(copy_fixture rn-expo-app "$TMP/ws-quick")"
set +e
(cd "$WS_QUICK" && "$BLOOD_CLI" --home "$HOME2" build --apk > "$TMP/quick.json" 2> "$TMP/quick.err")
RC=$?
set -e
[ "$RC" -eq 0 ] || fail "quick build failed rc=$RC: $(cat "$TMP/quick.err")"
jq -e '.session.state == "SUCCEEDED"' "$TMP/quick.json" >/dev/null || fail "quick build state"

WS_S1="$(copy_fixture rn-expo-app "$TMP/ws-s1")"; : > "$WS_S1/.fixture-slow"
WS_S2="$(copy_fixture rn-expo-app "$TMP/ws-s2")"; : > "$WS_S2/.fixture-slow"
( cd "$WS_S1" && exec "$BLOOD_CLI" --home "$HOME2" build --apk > "$TMP/s1.json" 2> "$TMP/s1.err" ) & SP1=$!
BG_PIDS="$BG_PIDS $SP1"
LIST_S1="$(wait_list_state "$HOME2" RUNNING 1 10)" || fail "slow1 never RUNNING"
SID_S1="$(printf '%s' "$LIST_S1" | jq -r '.sessions[] | select(.state == "RUNNING") | .id' | head -1)"
STATUS_S1="$(wait_sid_log "$SOCK2" "$SID_S1" "sleeping fixture build" 10)" || fail "slow1 log missing"
PROC_S1="$(printf '%s' "$STATUS_S1" | jq -r '[.events[] | select(.type == "process.started")][-1].payload.pid')"
RES_S1="$(printf '%s' "$STATUS_S1" | jq -r '[.events[] | select(.type == "reservation.created")][-1].payload.memory_bytes')"
[ "$RES_S1" = "16777216" ] || fail "slow1 should use the 16 MiB recorded profile, got reservation $RES_S1"

( cd "$WS_S2" && exec "$BLOOD_CLI" --home "$HOME2" build --apk > "$TMP/s2.json" 2> "$TMP/s2.err" ) & SP2=$!
BG_PIDS="$BG_PIDS $SP2"
LIST_Q="$(wait_list_state "$HOME2" QUEUED 1 10)" || fail "slow2 never queued"
SID_S2="$(printf '%s' "$LIST_Q" | jq -r '.sessions[] | select(.state == "QUEUED") | .id' | head -1)"
[ -n "$SID_S2" ] && [ "$SID_S2" != "$SID_S1" ] || fail "queued session id mismatch"

PAUSE_OUT="$("$BLOOD_CLI" --home "$HOME2" sessions pause "$SID_S2")"
printf '%s' "$PAUSE_OUT" | jq -e '.session.state == "PAUSED" and .changed == true' >/dev/null || fail "pause output: $PAUSE_OUT"
PAUSE_AGAIN="$("$BLOOD_CLI" --home "$HOME2" sessions pause "$SID_S2")"
printf '%s' "$PAUSE_AGAIN" | jq -e '.session.state == "PAUSED" and .changed == false' >/dev/null || fail "pause not idempotent: $PAUSE_AGAIN"
RESUME_OUT="$("$BLOOD_CLI" --home "$HOME2" sessions resume "$SID_S2")"
printf '%s' "$RESUME_OUT" | jq -e '.session.state == "QUEUED" and .changed == true' >/dev/null || fail "resume output: $RESUME_OUT"
CANCEL_Q="$("$BLOOD_CLI" --home "$HOME2" sessions cancel "$SID_S2")"
printf '%s' "$CANCEL_Q" | jq -e '.session.state == "CANCELLED" and .cleanup == null' >/dev/null || fail "queued cancel output: $CANCEL_Q"
wait_bg "$SP2"
[ "$WAIT_RC" -eq 6 ] || fail "queued build CLI expected exit 6, got $WAIT_RC: $(cat "$TMP/s2.err")"
jq -e '.session.state == "CANCELLED"' "$TMP/s2.json" >/dev/null || fail "queued build output state"
QSTATUS="$("$CLIENT" --socket "$SOCK2" session.status "{\"session_id\":\"$SID_S2\"}")"
printf '%s' "$QSTATUS" | jq -e '[.events[] | select(.type == "reservation.created" or (.type == "session.state_changed" and .payload.to == "RESERVED"))] | length == 0' >/dev/null \
    || fail "queued session was admitted despite capacity"
# slow1 must still be running
S1_NOW="$("$CLIENT" --socket "$SOCK2" session.status "{\"session_id\":\"$SID_S1\"}")"
[ "$(printf '%s' "$S1_NOW" | jq -r '.session.state')" = "RUNNING" ] || fail "slow1 should still be RUNNING"
kill -0 "$PROC_S1" 2>/dev/null || fail "slow1 process died unexpectedly"
pass "capacity queue: Blood keeps second 16 MiB build QUEUED beside RUNNING build; sessions pause/pause-again/resume/cancel work, CLI exits 6, queued never RESERVED"

CANCEL_S1="$("$BLOOD_CLI" --home "$HOME2" sessions cancel "$SID_S1")"
printf '%s' "$CANCEL_S1" | jq -e '.session.state == "CANCELLED" and .cleanup.confirmed == true' >/dev/null || fail "running cancel output: $CANCEL_S1"
wait_bg "$SP1"
[ "$WAIT_RC" -eq 6 ] || fail "slow1 build CLI expected exit 6, got $WAIT_RC: $(cat "$TMP/s1.err")"
jq -e '.session.state == "CANCELLED"' "$TMP/s1.json" >/dev/null || fail "slow1 build output state"
sleep 0.1
if kill -0 "$PROC_S1" 2>/dev/null; then fail "slow1 pid $PROC_S1 still alive"; fi

fetch_events "$SOCK2" > "$TMP/events2.ndjson"
jq -s --arg s1 "$SID_S1" --arg s2 "$SID_S2" '
    (map(select(.type == "policy.proposal_applied" and .payload.session_id == $s1 and .payload.source == "policy-worker" and (.payload.candidate_id | startswith("blood-policy-")))) | length == 1)
    and (map(select(.type == "policy.proposal_applied" and .payload.session_id == $s2)) | length == 0)
    and (map(select(.type == "policy.proposal_applied")) | all(.payload.source == "policy-worker" and (.payload.candidate_id | startswith("blood-policy-"))))
' "$TMP/events2.ndjson" >/dev/null || fail "HOME2 policy applied events unexpected: $(cat "$TMP/events2.ndjson")"
pass "HOME2: Blood admission events show slow1 admitted via blood-policy proposal, slow2 never admitted; cancel confirmed (pid $PROC_S1 dead)"

stop_coord "$HOME2"
pass "HOME2: graceful shutdown exits 0 and removes socket"

# ---------------------------------------------------------------------------
# Section C: HOME3 — crash/restart recovery with real Blood worker.
# ---------------------------------------------------------------------------
HOME3="$TMP/home3"
SOCK3="$HOME3/run/coordinator.sock"
start_coord "$HOME3" 2048 128 || fail "HOME3 coordinator did not start"
WS_CRASH="$(copy_fixture rn-expo-app "$TMP/ws-crash")"; : > "$WS_CRASH/.fixture-slow"
( cd "$WS_CRASH" && exec "$BLOOD_CLI" --home "$HOME3" build --apk > "$TMP/crash.json" 2> "$TMP/crash.err" ) & CRASH_BUILD_PID=$!
BG_PIDS="$BG_PIDS $CRASH_BUILD_PID"
LIST_CR="$(wait_list_state "$HOME3" RUNNING 1 10)" || fail "crash build never RUNNING"
SID_CRASH="$(printf '%s' "$LIST_CR" | jq -r '.sessions[] | select(.state == "RUNNING") | .id' | head -1)"
STATUS_CR="$(wait_sid_log "$SOCK3" "$SID_CRASH" "sleeping fixture build" 10)" || fail "crash build log missing"
CRASH_PID="$(printf '%s' "$STATUS_CR" | jq -r '[.events[] | select(.type == "process.started")][-1].payload.pid')"
[ -n "$CRASH_PID" ] && kill -0 "$CRASH_PID" 2>/dev/null || fail "crash build process not alive"
kill -KILL "$COORD_PID"
wait "$COORD_PID" 2>/dev/null || true
COORD_PID=""
sleep 0.15
kill -0 "$CRASH_PID" 2>/dev/null || fail "orphaned build pid $CRASH_PID not alive after SIGKILL"
wait_bg "$CRASH_BUILD_PID"
if [ "$WAIT_RC" -eq 0 ]; then fail "Blood CLI build should fail when coordinator is killed"; fi

start_coord "$HOME3" 2048 128 || fail "HOME3 coordinator did not restart"
HELLO3="$("$CLIENT" --socket "$SOCK3" hello)"
[ "$(printf '%s' "$HELLO3" | jq -r '.policy.engine')" = "blood-policy" ] || fail "restart hello policy engine"
[ "$(printf '%s' "$HELLO3" | jq -r '.policy.healthy')" = "true" ] || fail "restart hello policy healthy"
REC_STATUS="$(wait_sid_state "$SOCK3" "$SID_CRASH" FAILED 10)" || fail "recovered session not FAILED: $REC_STATUS"
[ "$(printf '%s' "$REC_STATUS" | jq -r '.session.state')" = "FAILED" ] || fail "recovered state"
[ "$(printf '%s' "$REC_STATUS" | jq -r '[.events[] | select(.type == "session.interrupted")][-1].payload.reason')" = "coordinator_restart" ] \
    || fail "missing session.interrupted coordinator_restart"
[ "$(printf '%s' "$REC_STATUS" | jq -r '[.events[] | select(.type == "process.reconciliation")][-1].payload.outcome')" = "terminated" ] \
    || fail "process.reconciliation outcome"
[ "$(printf '%s' "$REC_STATUS" | jq -r '[.events[] | select(.type == "process.reconciliation")][-1].payload.confirmed')" = "true" ] \
    || fail "process.reconciliation not confirmed"
[ "$(printf '%s' "$REC_STATUS" | jq -r '[.events[] | select(.type == "process.reconciliation")][-1].payload.pid')" = "$CRASH_PID" ] \
    || fail "process.reconciliation pid mismatch"
[ "$(printf '%s' "$REC_STATUS" | jq -r '.reservation')" = "null" ] || fail "recovered reservation not null"
[ "$(printf '%s' "$REC_STATUS" | jq -r '[.events[].payload.to? // empty] | index("SUCCEEDED") | not')" = "true" ] \
    || fail "interrupted session reached SUCCEEDED"
sleep 0.1
if kill -0 "$CRASH_PID" 2>/dev/null; then fail "orphaned pid $CRASH_PID still alive after recovery"; fi
GOV3="$("$CLIENT" --socket "$SOCK3" governor.snapshot)"
printf '%s' "$GOV3" | jq -e '.governor.active_reservations == 0 and .governor.reserved_memory_bytes == 0' >/dev/null \
    || fail "restart recovery leaked reservations: $GOV3"
pass "HOME3: SIGKILL leaves orphan; restart with real Blood worker kills verified pid $CRASH_PID, marks session FAILED/interrupted, releases reservation, policy healthy"
stop_coord "$HOME3"
pass "HOME3: graceful shutdown exits 0 and removes socket"

echo
echo "ALL FULL E2E CHECKS PASSED ($PASS_COUNT)"
