#!/usr/bin/env bash
# Cache wiring e2e: opt-in verified-artifact cache with fake toolchain.
# Covers miss/store, hit, changed-input invalidation, tamper recovery, clear,
# cache stats/limits, disabled default, and no-build-bypass scope.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
cargo build --manifest-path core/rust/Cargo.toml --quiet
(cd core/blood && blood build hope_policy.main -o policy/hope-policy >/dev/null \
    && blood build hope_cli.main -o cli/hope >/dev/null)
COORD="$ROOT/core/rust/target/debug/hope-coordinator"
CLIENT="$ROOT/core/rust/target/debug/hope-client"
CLI="$ROOT/core/blood/cli/hope"
SDK="$ROOT/fixtures/fake-toolchain/fake-sdk"
JDK="$ROOT/fixtures/fake-toolchain/fake-jdk"
TMP="$(mktemp -d /tmp/hope-cache.XXXXXX)"
COORD_PID=""
cleanup() {
    if [ -n "$COORD_PID" ] && kill -0 "$COORD_PID" 2>/dev/null; then
        kill -TERM "$COORD_PID" 2>/dev/null || true
        wait "$COORD_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT
pass() { echo "PASS $1"; }
fail() { echo "FAIL $1" >&2; exit 1; }

start_home() { # start_home <home> <extra args...>
    local home="$1"; shift
    mkdir -p "$home"
    "$COORD" --home "$home" --telemetry-interval-ms 0 --idle-grace-ms 60000 \
        --memory-cap-mb 2048 --safety-reserve-mb 128 --disk-reserve-mb 64 \
        --partial-frame-timeout-ms 500 --write-timeout-ms 1000 \
        --cancel-grace-ms 500 --cancel-kill-wait-ms 1000 \
        --android-sdk "$SDK" --jdk-home "$JDK" \
        --apksigner "$SDK/build-tools/34.0.0/apksigner" \
        --jarsigner "$JDK/bin/jarsigner" "$@" >"$home/coordinator.log" 2>&1 &
    COORD_PID=$!
    local deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if "$CLIENT" --socket "$home/run/coordinator.sock" hello >/dev/null 2>&1; then return 0; fi
        if ! kill -0 "$COORD_PID" 2>/dev/null; then fail "coordinator exited: $(cat "$home/coordinator.log")"; fi
        sleep 0.05
    done
    fail "coordinator not ready"
}

wait_cache_event() { # wait_cache_event <home> <sid> <jq predicate> [timeout]
    local home="$1" sid="$2" pred="$3" timeout="${4:-10}"
    local deadline=$((SECONDS + timeout)) out=""
    while [ "$SECONDS" -lt "$deadline" ]; do
        out="$("$CLI" --home "$home" report "$sid" 2>/dev/null || true)"
        if printf '%s' "$out" | jq -e --argjson n 0 "any(.events[]?; .type == \"cache.artifact\" and (.payload | $pred))" >/dev/null 2>&1; then
            printf '%s' "$out" | jq -c '[.events[] | select(.type == "cache.artifact")][-1].payload'
            return 0
        fi
        sleep 0.05
    done
    echo "cache event timeout pred=$pred last=$out" >&2
    return 1
}

# Disabled default: stats disabled, clear is a no-op and doesn't fail.
HOME_OFF="$TMP/home-off"
start_home "$HOME_OFF"
OFF="$("$CLI" --home "$HOME_OFF" cache stats)"
printf '%s' "$OFF" | jq -e '.enabled == false and .max_bytes == 0 and .entries == 0' >/dev/null || fail "default cache not disabled: $OFF"
OFF_CLEAR="$("$CLI" --home "$HOME_OFF" cache clear)"
printf '%s' "$OFF_CLEAR" | jq -e '.enabled == false and .cleared == false and .entries_removed == 0' >/dev/null || fail "disabled clear unexpected: $OFF_CLEAR"
kill -TERM "$COORD_PID"; wait "$COORD_PID"; COORD_PID=""
pass "cache disabled by default (--cache-max-mb 0); stats reports disabled and clear is a safe no-op"

# Enabled cache: 1 MiB cap, explicit dir.
HOME_ON="$TMP/home-on"
CACHE_DIR="$TMP/cache"
start_home "$HOME_ON" --cache-max-mb 1 --cache-dir "$CACHE_DIR"
STATS="$("$CLI" --home "$HOME_ON" cache stats)"
printf '%s' "$STATS" | jq -e '.enabled == true and .max_bytes == 1048576 and .entries == 0 and .total_bytes == 0' >/dev/null || fail "initial stats unexpected: $STATS"

WS="$TMP/ws"
cp -R "$ROOT/fixtures/rn-expo-app" "$WS"

build_once() {
    local out="$TMP/build.json" err="$TMP/build.err" rc=0
    set +e
    ( cd "$WS" && "$CLI" --home "$HOME_ON" build --apk ) >"$out" 2>"$err"
    rc=$?
    set -e
    [ "$rc" -eq 0 ] || fail "build failed rc=$rc: $(cat "$err")"
    jq -r '.session.id' "$out"
}

SID1="$(build_once)"
EV1="$(wait_cache_event "$HOME_ON" "$SID1" '.hit == false and .stored == true and .tampered == false')"
KEY1="$(printf '%s' "$EV1" | jq -r '.key')"
[ "$(printf '%s' "$STATS" | jq -r '.entries')" -eq 0 ] || fail "stats not initial"
S1="$("$CLI" --home "$HOME_ON" cache stats)"
printf '%s' "$S1" | jq -e '.enabled == true and .entries == 1 and .total_bytes > 0 and .max_bytes == 1048576' >/dev/null || fail "stats after first build: $S1"
pass "first build misses and stores verified artifact bytes under BLAKE3 input key ($KEY1)"

SID2="$(build_once)"
EV2="$(wait_cache_event "$HOME_ON" "$SID2" '.hit == true and .stored == false and .tampered == false')"
[ "$(printf '%s' "$EV2" | jq -r '.key')" = "$KEY1" ] || fail "second build key mismatch: $EV2 vs $KEY1"
# Same input still runs the build (no unsound Gradle bypass); verification event exists again.
R2="$("$CLI" --home "$HOME_ON" report "$SID2")"
printf '%s' "$R2" | jq -e 'any(.events[]?; .type == "process.started") and any(.events[]?; .type == "artifact.verification" and .payload.verified == true)' >/dev/null \
    || fail "cache hit incorrectly bypassed build/verification: $R2"
pass "second identical build hits cache event while still executing and verifying the real build (no unsafe bypass)"

# Changed input invalidates the key.
printf '\n// cache invalidation marker\n' >> "$WS/android/app/build.gradle"
SID3="$(build_once)"
EV3="$(wait_cache_event "$HOME_ON" "$SID3" '.hit == false and .stored == true')"
KEY3="$(printf '%s' "$EV3" | jq -r '.key')"
[ "$KEY3" != "$KEY1" ] || fail "changed input did not invalidate cache key"
pass "changed workspace input invalidates key and stores a new entry"

# Tamper cached object: next same-input build reports tampered and repairs (never returns corrupt bytes).
OBJ="$CACHE_DIR/objects/$KEY3"
[ -f "$OBJ" ] || fail "cached object missing: $OBJ"
printf 'TAMPERED' > "$OBJ"
SID4="$(build_once)"
EV4="$(wait_cache_event "$HOME_ON" "$SID4" '.tampered == true and .hit == false and .stored == true')"
[ "$(printf '%s' "$EV4" | jq -r '.key')" = "$KEY3" ] || fail "tamper repair key mismatch: $EV4"
pass "tampered cache object fails closed, is invalidated and repaired with fresh verified artifact bytes"

# Clear removes unleased entries; stats return to zero.
CLEAR="$("$CLI" --home "$HOME_ON" cache clear)"
printf '%s' "$CLEAR" | jq -e '.enabled == true and .cleared == true and .entries_removed >= 1 and .stats.entries == 0 and .stats.total_bytes == 0' >/dev/null \
    || fail "clear unexpected: $CLEAR"
FINAL="$("$CLI" --home "$HOME_ON" cache stats)"
printf '%s' "$FINAL" | jq -e '.entries == 0 and .total_bytes == 0' >/dev/null || fail "post-clear stats: $FINAL"
pass "hope cache clear removes unleased entries safely and resets stats"

# Report summary exposes cache limits/stats.
SUMMARY="$("$CLIENT" --socket "$HOME_ON/run/coordinator.sock" report.get '{}')"
printf '%s' "$SUMMARY" | jq -e '.cache.enabled == true and .cache.max_bytes == 1048576 and .cache.entries == 0' >/dev/null \
    || fail "report summary cache missing/wrong: $SUMMARY"
pass "report.get summary exposes cache enabled/max_bytes/entries/total_bytes"

kill -TERM "$COORD_PID"; wait "$COORD_PID"; COORD_PID=""
echo "ALL CACHE E2E CHECKS PASSED"
