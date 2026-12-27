#!/usr/bin/env bash
# E2E coverage for hope-admin extended (P1/P2) commands.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> building coordinator, admin helper and Blood CLI"
cargo build --manifest-path core/rust/Cargo.toml --quiet --bin hope-coordinator --bin hope-client --bin hope-admin
(cd core/blood && blood build hope_cli.main -o cli/hope >/dev/null)

COORD="$ROOT/core/rust/target/debug/hope-coordinator"
CLIENT="$ROOT/core/rust/target/debug/hope-client"
ADMIN="$ROOT/core/rust/target/debug/hope-admin"
CLI="$ROOT/core/blood/cli/hope"
for f in "$COORD" "$CLIENT" "$ADMIN" "$CLI"; do [ -x "$f" ] || { echo "missing binary $f" >&2; exit 1; }; done

TMP="$(mktemp -d /tmp/hope-admin.XXXXXX)"
HOME1="$TMP/home"
SOCK="$HOME1/run/coordinator.sock"
COORD_PID=""
PASS_COUNT=0
cleanup() {
    "$CLI" --home "$HOME1" daemon stop >/dev/null 2>&1 || true
    if [ -n "$COORD_PID" ] && kill -0 "$COORD_PID" 2>/dev/null; then kill -TERM "$COORD_PID" 2>/dev/null || true; wait "$COORD_PID" 2>/dev/null || true; fi
    rm -rf "$TMP"
}
trap cleanup EXIT
pass() { echo "PASS $1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { echo "FAIL $1" >&2; exit 1; }
json_ok() { # json_ok <label> <json> <jq-expr>
    local label="$1" data="$2" expr="$3"
    printf '%s' "$data" | jq -e "$expr" >/dev/null || fail "$label unexpected: $data"
}
CLI_H=( "$CLI" --home "$HOME1" )
HCLI=( "$CLIENT" --socket "$SOCK" )

mkdir -p "$HOME1"
"$COORD" --home "$HOME1" \
    --telemetry-interval-ms 0 --idle-grace-ms 60000 \
    --memory-cap-mb 2048 --safety-reserve-mb 128 --disk-reserve-mb 64 \
    --android-sdk "$ROOT/fixtures/fake-toolchain/fake-sdk" \
    --jdk-home "$ROOT/fixtures/fake-toolchain/fake-jdk" \
    --apksigner "$ROOT/fixtures/fake-toolchain/fake-sdk/build-tools/34.0.0/apksigner" \
    --jarsigner "$ROOT/fixtures/fake-toolchain/fake-jdk/bin/jarsigner" \
    --policy-worker "$ROOT/fixtures/policy-workers/valid_worker.py" \
    > "$HOME1/coordinator.log" 2>&1 &
COORD_PID=$!
for _ in $(seq 1 100); do
    [ -S "$SOCK" ] && "$CLI" --home "$HOME1" daemon ping >/dev/null 2>&1 && break
    kill -0 "$COORD_PID" 2>/dev/null || { cat "$HOME1/coordinator.log" >&2; fail "coordinator exited"; }
    sleep 0.05
done
[ -S "$SOCK" ] || fail "coordinator socket not ready"

# --- adapters / config / projects / completion / update ---
ADapters="$("${CLI_H[@]}" adapters list)"
json_ok "adapters list" "$ADapters" '.kind=="adapters" and (.adapters|length)>=3'
ADAPTER="$("${CLI_H[@]}" adapters inspect expo)"
json_ok "adapters inspect" "$ADAPTER" '.adapter.id=="rn-expo" and ((.adapter.frameworks|index("expo"))!=null)'
CHECK="$("${CLI_H[@]}" adapters check expo)"
json_ok "adapters check" "$CHECK" '.adapter=="rn-expo" and (.ready|type)=="boolean"'
pass "adapters list/inspect/check"

CFG="$("${CLI_H[@]}" config show)"
json_ok "config show" "$CFG" '.appearance.theme=="dark"'
"${CLI_H[@]}" config set appearance.theme light >/dev/null
json_ok "config set/get" "$("${CLI_H[@]}" config get appearance.theme)" '.value=="light"'
"${CLI_H[@]}" config validate >/dev/null
CONFIG_PATH="$("${CLI_H[@]}" config path)"
[ "$CONFIG_PATH" = "$HOME1/config.json" ] || fail "config path wrong: $CONFIG_PATH"
"${CLI_H[@]}" config export "$TMP/config-export.json" >/dev/null
"${CLI_H[@]}" config reset >/dev/null
"${CLI_H[@]}" config import "$TMP/config-export.json" >/dev/null
json_ok "config import" "$("${CLI_H[@]}" config get appearance.theme)" '.value=="light"'
set +e
"${CLI_H[@]}" config set daemon.api_token abc >/dev/null 2>&1
SECRET_RC=$?
set -e
[ "$SECRET_RC" -eq 2 ] || fail "config accepted secret key (rc=$SECRET_RC)"
"${CLI_H[@]}" config unset appearance.theme >/dev/null
pass "config show/get/set/unset/validate/path/reset/export/import + secret rejection"

WS="$TMP/ws"
cp -R "$ROOT/fixtures/rn-expo-app" "$WS"
PROJ="$("${CLI_H[@]}" projects add "$WS")"
PID_PROJ="$(printf '%s' "$PROJ" | jq -r '.project.id')"
json_ok "projects add" "$PROJ" '.added==true and (.project.id|startswith("p-"))'
json_ok "projects list" "$("${CLI_H[@]}" projects list)" ".projects|map(select(.id==\"$PID_PROJ\"))|length==1"
json_ok "projects inspect" "$("${CLI_H[@]}" projects inspect "$PID_PROJ")" ".project.id==\"$PID_PROJ\""
json_ok "projects remove" "$("${CLI_H[@]}" projects remove "$PID_PROJ")" '.removed==true'
SCANROOT="$TMP/scanroot"; mkdir -p "$SCANROOT"; cp -R "$ROOT/fixtures/rn-expo-app" "$SCANROOT/app"
SCAN="$("${CLI_H[@]}" projects scan "$SCANROOT")"
json_ok "projects scan" "$SCAN" '(.added|length)==1'
pass "projects add/list/inspect/remove/scan"

"${CLI_H[@]}" completion bash | grep -q "complete -F _hope_complete hope"
"${CLI_H[@]}" completion zsh | grep -q "compdef _hope hope"
"${CLI_H[@]}" completion fish | grep -q "complete -c hope"
json_ok "update" "$("${CLI_H[@]}" update)" '.self_replace==false and .current_version!=null'
pass "completion bash/zsh/fish and update status"

# --- build session -> artifacts, sessions, logs, recovery, security ---
BUILD="$("${CLI_H[@]}" build --workspace "$WS" --apk)"
SID="$(printf '%s' "$BUILD" | jq -r '.session.id')"
json_ok "build" "$BUILD" '.session.state=="SUCCEEDED"'
ART_LIST="$("${CLI_H[@]}" artifacts list)"
ART_ID="$(printf '%s' "$ART_LIST" | jq -r '.artifacts[0].id')"
[ -n "$ART_ID" ] && [ "$ART_ID" != "null" ] || fail "artifacts list empty: $ART_LIST"
json_ok "artifacts list" "$ART_LIST" '.kind=="artifacts" and (.artifacts|length)>=1'
json_ok "artifacts inspect" "$("${CLI_H[@]}" artifacts inspect "$ART_ID")" '.artifact.id!=null'
json_ok "artifacts checksum" "$("${CLI_H[@]}" artifacts checksum "$ART_ID")" '.algorithm=="sha256" and (.sha256|length)==64'
json_ok "artifacts path" "$("${CLI_H[@]}" artifacts path "$ART_ID")" '.exists==true'
json_ok "artifacts verify" "$("${CLI_H[@]}" artifacts verify "$ART_ID")" '.verify.verified==true'
"${CLI_H[@]}" artifacts export "$ART_ID" --output "$TMP/exported.apk" >/dev/null
[ -s "$TMP/exported.apk" ] || fail "artifacts export missing file"
pass "artifacts list/inspect/checksum/path/verify/export"

json_ok "sessions history" "$("${CLI_H[@]}" sessions history --limit 10)" ".sessions|map(select(.id==\"$SID\"))|length==1"
"${CLI_H[@]}" sessions export "$SID" --output "$TMP/session-export.json" >/dev/null
[ -s "$TMP/session-export.json" ] || fail "sessions export missing file"
json_ok "sessions attach" "$("${CLI_H[@]}" sessions attach "$SID")" '.session.id!="none" and .session.state=="SUCCEEDED"'
RETRY="$("${CLI_H[@]}" sessions retry "$SID")"
NEW_SID="$(printf '%s' "$RETRY" | jq -r '.session.id')"
json_ok "sessions retry" "$RETRY" ".retried_from==\"$SID\" and .session.state==\"SUCCEEDED\""
pass "sessions history/export/attach/retry"

# slow session for priority success path
WS2="$TMP/slowws"; cp -R "$ROOT/fixtures/rn-expo-app" "$WS2"; touch "$WS2/.fixture-slow"
SLOW="$("${HCLI[@]}" session.submit "{\"workspace\":\"$WS2\",\"artifact\":\"apk\",\"priority\":\"normal\"}")"
SLOW_ID="$(printf '%s' "$SLOW" | jq -r '.session.id')"
json_ok "sessions priority" "$("${CLI_H[@]}" sessions priority "$SLOW_ID" high)" '.changed==true and .session.spec.priority=="high"'
"${CLI_H[@]}" sessions cancel "$SLOW_ID" >/dev/null
pass "sessions priority updates non-terminal spec"

json_ok "logs export" "$("${CLI_H[@]}" logs export --session "$SID")" '.kind=="session" and .session.id!=null'
json_ok "logs prune dry-run" "$("${CLI_H[@]}" logs prune --days 30 --dry-run)" '.dry_run==true and (.events_would_remove|type)=="number"'
json_ok "daemon logs" "$("${CLI_H[@]}" daemon logs --lines 5)" '(.stdout|type)=="array" and (.stderr|type)=="array"'
json_ok "daemon gc" "$("${CLI_H[@]}" daemon gc)" '.kind=="daemon_gc" and .result.pruned==true'
pass "logs export/prune and daemon logs/gc"

json_ok "governor inspect" "$("${CLI_H[@]}" governor inspect)" '.kind=="governor_inspect" and .snapshot.governor.pressure!=null'
json_ok "governor history" "$("${CLI_H[@]}" governor history)" '(.events|type)=="array"'
json_ok "governor explain" "$("${CLI_H[@]}" governor explain)" '.explanation.pressure!=null'
json_ok "governor reset" "$("${CLI_H[@]}" governor reset)" '.kind=="governor_reset" and (.result.governor.pressure!=null)'
json_ok "scheduler decisions" "$("${CLI_H[@]}" scheduler decisions)" '(.events|type)=="array"'
json_ok "scheduler fairness" "$("${CLI_H[@]}" scheduler fairness)" '(.by_priority|type)=="object"'
json_ok "scheduler policy" "$("${CLI_H[@]}" scheduler policy)" '.policy!=null'
json_ok "scheduler simulate" "$("${CLI_H[@]}" scheduler simulate)" '.simulated==false and (.queued|type)=="array"'
json_ok "scheduler graph" "$("${CLI_H[@]}" scheduler graph "$SID")" '.task!=null and .graph==null'
json_ok "hardware processes" "$("${CLI_H[@]}" hardware processes)" '.kind=="hardware_processes" and (.processes|type)=="array"'
pass "governor inspect/history/explain, scheduler decisions/fairness/policy/simulate/graph, hardware processes"

json_ok "cache list" "$("${CLI_H[@]}" cache list)" '.kind=="cache_entries" and (.entries|type)=="array"'
json_ok "cache verify" "$("${CLI_H[@]}" cache verify)" '.result.checked>=0 and (.result.invalid|type)=="array"'
json_ok "cache prune dry-run" "$("${CLI_H[@]}" cache prune --dry-run)" '.dry_run==true'
json_ok "cache gc" "$("${CLI_H[@]}" cache gc)" '.kind=="cache_gc" and (.result.enabled|type)=="boolean"'
"${CLI_H[@]}" cache export "$TMP/cache-manifest.json" >/dev/null
json_ok "cache import validate" "$("${CLI_H[@]}" cache import "$TMP/cache-manifest.json")" '.validated==true and .imported==false'
pass "cache list/verify/prune/gc/export/import"

json_ok "recovery status" "$("${CLI_H[@]}" recovery status)" '.kind=="recovery_status"'
json_ok "recovery inspect" "$("${CLI_H[@]}" recovery inspect "$SID")" '.kind=="recovery_inspect" and .session.id!=null'
json_ok "recovery journal" "$("${CLI_H[@]}" recovery journal)" '.exists==true'
json_ok "recovery cleanup" "$("${CLI_H[@]}" recovery cleanup)" '.kind=="recovery_cleanup" and .result.cleanup!=null'
json_ok "recovery retry" "$("${CLI_H[@]}" recovery retry "$SID")" '.session.state=="SUCCEEDED"'
pass "recovery status/inspect/journal/cleanup/retry"

json_ok "security permissions" "$("${CLI_H[@]}" security permissions)" '(.checks|length)>=6'
json_ok "security verify-engine" "$("${CLI_H[@]}" security verify-engine)" '.protocol_ok==true'
json_ok "security verify-cache" "$("${CLI_H[@]}" security verify-cache)" '(.cache.invalid|type)=="array"'
json_ok "security inspect-ipc" "$("${CLI_H[@]}" security inspect-ipc)" '.hello.protocol_version==1'
json_ok "security report" "$("${CLI_H[@]}" security report)" '.permissions.checks|length>=6'
pass "security permissions/verify-engine/verify-cache/inspect-ipc/report"

# --- benchmark result queries ---
BR="$TMP/bench"; mkdir -p "$BR/runA" "$BR/runB"
cat > "$BR/runA/summary.json" <<'JSON'
{"tool":"hope-benchmark","version":1,"baseline":"optimized-gradle","workload":"two-warm-rn","repetitions":1,"conditions":{"B0":{"median_makespan_ms":100,"makespan_ms":{"median":100},"peak_managed_memory_bytes":{"median":1000},"responsiveness_p95_ms":{"median":10}},"B1":{"median_makespan_ms":50,"makespan_ms":{"median":50},"peak_managed_memory_bytes":{"median":500},"responsiveness_p95_ms":{"median":10}}}}
JSON
cp "$BR/runA/summary.json" "$BR/runB/summary.json"
printf '%s\n' '{"condition":"B0","makespan_ms":100,"peak_managed_memory_bytes":1000,"cpu_seconds_observed":1.5}' > "$BR/runA/raw.jsonl"
json_ok "benchmark report" "$(HOPE_BENCHMARK_RESULTS="$BR" "${CLI_H[@]}" benchmark report runA)" '.id=="runA" and .summary.conditions.B0.median_makespan_ms==100'
json_ok "benchmark compare" "$(HOPE_BENCHMARK_RESULTS="$BR" "${CLI_H[@]}" benchmark compare runA runB)" '.conditions.B0.makespan_ms.a==100 and .conditions.B0.makespan_ms.delta_percent==0'
json_ok "profile" "$(HOPE_BENCHMARK_RESULTS="$BR" "${CLI_H[@]}" profile runA --memory)" '.metrics.B0.peak_managed_memory_bytes.median==1000'
json_ok "benchmark export" "$(HOPE_BENCHMARK_RESULTS="$BR" "${CLI_H[@]}" benchmark export runA --format json)" '(.raw|length)==1'
pass "benchmark report/compare/export and profile"

# --- toolchain / experimental ---
json_ok "toolchain inspect android" "$("${CLI_H[@]}" toolchain inspect android)" '.key=="android_sdk" and .toolchain!=null'
json_ok "toolchain set" "$("${CLI_H[@]}" toolchain set gradle "$(command -v python3)")" '.saved==true and .applied==false'
json_ok "toolchain install consent" "$("${CLI_H[@]}" toolchain install android)" '.installed==false and .consent_required==true'
json_ok "experimental list" "$("${CLI_H[@]}" experimental list)" '(.features|length)>=4'
json_ok "experimental enable" "$("${CLI_H[@]}" experimental enable ipc-benchmark)" '.enabled==true'
json_ok "experimental metrics" "$("${CLI_H[@]}" experimental list)" '.features|map(select(.name=="ipc-benchmark"))[0].enabled==true'
json_ok "experimental disable" "$("${CLI_H[@]}" experimental disable ipc-benchmark)" '.enabled==false'
json_ok "experimental blood-check" "$("${CLI_H[@]}" experimental blood-check)" '(.found|type)=="boolean"'
json_ok "experimental ipc-benchmark" "$("${CLI_H[@]}" experimental ipc-benchmark --count 5)" '.requests==5 and .p95_ms>=0'
pass "toolchain inspect/set/install and experimental list/enable/disable/blood-check/ipc-benchmark"

echo
echo "ALL EXTENDED CLI E2E CHECKS PASSED ($PASS_COUNT)"
