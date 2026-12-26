#!/usr/bin/env bash
# E2E coverage for the expanded hope CLI against a real coordinator and fake
# toolchain: info/status/plan/analyze/build/verify/logs/scheduler/daemon.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> building coordinator and Blood CLI"
cargo build --manifest-path core/rust/Cargo.toml --quiet
(cd core/blood && blood build hope_cli.main -o cli/hope >/dev/null)

COORD="$ROOT/core/rust/target/debug/hope-coordinator"
CLI="$ROOT/core/blood/cli/hope"
[ -x "$COORD" ] || { echo "missing coordinator binary: $COORD" >&2; exit 1; }
[ -x "$CLI" ] || { echo "missing CLI binary: $CLI" >&2; exit 1; }

TMP="$(mktemp -d /tmp/hope-cli.XXXXXX)"
HOME1="$TMP/home"
SOCK="$HOME1/run/coordinator.sock"
COORD_PID=""
EXTRA_PID=""
PASS_COUNT=0

cleanup() {
    "$CLI" --home "$HOME1" daemon stop >/dev/null 2>&1 || true
    for pid in "$EXTRA_PID" "$COORD_PID"; do
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            kill -TERM "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
    rm -rf "$TMP"
}
trap cleanup EXIT

pass() { echo "PASS $1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { echo "FAIL $1" >&2; exit 1; }

mkdir -p "$HOME1"
"$COORD" \
    --home "$HOME1" \
    --telemetry-interval-ms 0 \
    --idle-grace-ms 60000 \
    --memory-cap-mb 2048 \
    --safety-reserve-mb 128 \
    --disk-reserve-mb 64 \
    --android-sdk "$ROOT/fixtures/fake-toolchain/fake-sdk" \
    --jdk-home "$ROOT/fixtures/fake-toolchain/fake-jdk" \
    --apksigner "$ROOT/fixtures/fake-toolchain/fake-sdk/build-tools/34.0.0/apksigner" \
    --jarsigner "$ROOT/fixtures/fake-toolchain/fake-jdk/bin/jarsigner" \
    --policy-worker "$ROOT/fixtures/policy-workers/valid_worker.py" \
    > "$HOME1/coordinator.log" 2>&1 &
COORD_PID=$!
for _ in $(seq 1 100); do
    if [ -S "$SOCK" ] && "$CLI" --home "$HOME1" daemon ping >/dev/null 2>&1; then break; fi
    kill -0 "$COORD_PID" 2>/dev/null || { sed -n '1,80p' "$HOME1/coordinator.log" >&2; fail "coordinator exited"; }
    sleep 0.05
done
[ -S "$SOCK" ] || fail "coordinator socket not ready"

INFO="$("$CLI" --home "$HOME1" info)"
printf '%s' "$INFO" | jq -e '.ok == true and .kind == "info" and .hello.protocol_version == 1' >/dev/null || fail "hope info unexpected: $INFO"
pass "hope info returns live coordinator hello/governor/toolchain"

STATUS="$("$CLI" --home "$HOME1" status)"
printf '%s' "$STATUS" | jq -e '.kind == "summary" and (.governor.pressure | type) == "string"' >/dev/null || fail "hope status unexpected: $STATUS"
pass "hope status returns report summary"

HW="$("$CLI" --home "$HOME1" hardware pressure)"
printf '%s' "$HW" | jq -e '.view == "pressure" and (.snapshot.governor.pressure | type) == "string"' >/dev/null || fail "hope hardware unexpected: $HW"
TC="$("$CLI" --home "$HOME1" toolchain list)"
printf '%s' "$TC" | jq -e 'type == "object" and (keys | length) > 0' >/dev/null || fail "hope toolchain unexpected: $TC"
pass "hope hardware and toolchain commands return live coordinator data"

WS="$TMP/ws"
cp -R "$ROOT/fixtures/rn-expo-app" "$WS"
PLAN="$("$CLI" --home "$HOME1" plan --workspace "$WS" --apk --release --explain)"
printf '%s' "$PLAN" | jq -e '.kind == "plan" and .project.framework == "expo" and .project.adapter == "rn-expo" and .plan.task == "assembleRelease" and .plan.artifact == "apk"' >/dev/null || fail "hope plan unexpected: $PLAN"
ANALYZE="$("$CLI" --home "$HOME1" analyze --workspace "$WS")"
printf '%s' "$ANALYZE" | jq -e '.kind == "plan" and .project.adapter == "rn-expo"' >/dev/null || fail "hope analyze unexpected: $ANALYZE"
pass "hope plan and analyze use project.plan without creating sessions"

BUILD="$("$CLI" --home "$HOME1" build --workspace "$WS" --apk --auto-cancel-on-critical)"
SID="$(printf '%s' "$BUILD" | jq -r '.session.id')"
printf '%s' "$BUILD" | jq -e '.session.state == "SUCCEEDED" and .session.spec.auto_cancel_on_critical == true' >/dev/null || fail "hope build unexpected: $BUILD"
pass "hope build passes opt-in auto-cancel spec and completes"

INSPECT="$("$CLI" --home "$HOME1" sessions inspect "$SID")"
printf '%s' "$INSPECT" | jq -e '.kind == "session" and .session.state == "SUCCEEDED"' >/dev/null || fail "sessions inspect unexpected: $INSPECT"
WAIT="$("$CLI" --home "$HOME1" sessions wait "$SID")"
printf '%s' "$WAIT" | jq -e '.session.state == "SUCCEEDED"' >/dev/null || fail "sessions wait unexpected: $WAIT"
LOG="$("$CLI" --home "$HOME1" logs --session "$SID" --tail 5)"
printf '%s' "$LOG" | jq -e '.kind == "session" and (.logs.lines | type) == "array"' >/dev/null || fail "hope logs unexpected: $LOG"
EXPLAIN="$("$CLI" --home "$HOME1" scheduler explain "$SID")"
printf '%s' "$EXPLAIN" | jq -e '.session.id == $sid' --arg sid "$SID" >/dev/null || fail "scheduler explain unexpected: $EXPLAIN"
QUEUE="$("$CLI" --home "$HOME1" scheduler queue)"
printf '%s' "$QUEUE" | jq -e '.sessions | type == "array"' >/dev/null || fail "scheduler queue unexpected: $QUEUE"
pass "sessions inspect/wait, logs, scheduler queue/explain work against real session"

printf 'PK-VALID fake apk\n' > "$TMP/valid.apk"
printf 'UNSIGNED fake apk\n' > "$TMP/invalid.apk"
VERIFY="$("$CLI" --home "$HOME1" verify "$TMP/valid.apk")"
printf '%s' "$VERIFY" | jq -e '.verified == true and .artifact.kind == "apk"' >/dev/null || fail "hope verify unexpected: $VERIFY"
set +e
"$CLI" --home "$HOME1" verify "$TMP/invalid.apk" > "$TMP/invalid.out" 2>&1
VRC=$?
set -e
[ "$VRC" -eq 5 ] || { cat "$TMP/invalid.out" >&2; fail "hope verify rejection exit code $VRC != 5"; }
pass "hope verify accepts valid and rejects invalid APK via artifact.verify (exit 5)"

DS="$("$CLI" --home "$HOME1" daemon status)"
printf '%s' "$DS" | jq -e --argjson pid "$COORD_PID" '.running == true and .hello.coordinator_pid == $pid' >/dev/null || fail "daemon status unexpected: $DS"
STOP="$("$CLI" --home "$HOME1" daemon stop)"
printf '%s' "$STOP" | jq -e '.stopped == true' >/dev/null || fail "daemon stop unexpected: $STOP"
wait "$COORD_PID" 2>/dev/null || true
COORD_PID=""
DS2="$("$CLI" --home "$HOME1" daemon status)"
printf '%s' "$DS2" | jq -e '.running == false' >/dev/null || fail "daemon status after stop unexpected: $DS2"
START="$(HOPE_COORDINATOR_BIN="$COORD" "$CLI" --home "$HOME1" daemon start)"
printf '%s' "$START" | jq -e '.started == true' >/dev/null || fail "daemon start unexpected: $START"
EXTRA_PID="$(printf '%s' "$START" | jq -r '.pid')"
RESTART="$(HOPE_COORDINATOR_BIN="$COORD" "$CLI" --home "$HOME1" daemon restart)"
printf '%s' "$RESTART" | jq -e '.stopped == true and .started == true' >/dev/null || fail "daemon restart unexpected: $RESTART"
NEW_PID="$(printf '%s' "$RESTART" | jq -r '.pid')"
if [ "$NEW_PID" != "$EXTRA_PID" ]; then
    EXTRA_PID="$NEW_PID"
fi
"$CLI" --home "$HOME1" daemon stop >/dev/null
EXTRA_PID=""
pass "hope daemon status/stop/start/restart manage coordinator lifecycle"

echo
echo "ALL CLI E2E CHECKS PASSED ($PASS_COUNT)"
