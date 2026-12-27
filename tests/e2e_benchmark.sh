#!/usr/bin/env bash
# Benchmark harness/CLI checks that run without network, Android SDK or Gradle:
# dry-run plan, parameter validation, CLI passthrough, and pure harness tests.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BLOOD_CLI="$ROOT/core/blood/cli/hope"
if [ ! -x "$BLOOD_CLI" ]; then
    (cd core/blood && blood build hope_cli.main -o cli/hope)
fi
[ -x "$BLOOD_CLI" ] || { echo "missing Blood CLI binary" >&2; exit 1; }

TMP="$(mktemp -d "${TMPDIR:-/tmp}/hope-bench.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass() { echo "PASS $1"; }

python3 -m unittest discover -s benchmarks -p 'test_*.py' -q
pass "harness unit tests pass (swap/time parsing, deterministic order, summary stats)"

PLAN="$("$BLOOD_CLI" benchmark --dry-run --baseline optimized-gradle --workload two-warm-rn --repetitions 2 --seed 5)"
printf '%s' "$PLAN" | jq -e '.dry_run == true and (.conditions | length == 5)' >/dev/null
printf '%s' "$PLAN" | jq -e '([.order[] | .condition] | length) == 10' >/dev/null
printf '%s' "$PLAN" | jq -e '.conditions[3].id == "B3" and .conditions[4].kind == "hope"' >/dev/null
pass "hope benchmark --dry-run prints machine JSON plan with B0-B4 and repetitions"

PARITY="$("$BLOOD_CLI" benchmark --dry-run --baseline tuned-parity --workload two-warm-rn --repetitions 1 --seed 5)"
printf '%s' "$PARITY" | jq -e '.dry_run == true and ([.conditions[].id] | join(",")) == "B0,B1,B2,B3P,B4P" and .conditions_detail.B3P.gradle_tuning == "tuned" and .conditions_detail.B3P.profile_warm == true and .conditions_detail.B4P.kind == "hope"' >/dev/null
pass "hope benchmark --dry-run supports tuned-parity B3P/B4P with profile warm-up"

set +e
"$BLOOD_CLI" benchmark --baseline bogus >"$TMP/bad.out" 2>"$TMP/bad.err"; RC=$?
set -e
[ "$RC" -eq 2 ] || { echo "invalid baseline expected exit 2, got $RC: $(cat "$TMP/bad.err")" >&2; exit 1; }
grep -q -- '--baseline' "$TMP/bad.err" || { echo "invalid baseline diagnostic missing" >&2; exit 1; }
pass "hope benchmark rejects invalid baseline with exit 2"

cat > "$TMP/fake_harness.py" <<'PY'
import json, sys
print(json.dumps({"argv": sys.argv[1:], "fake": True}))
sys.exit(4)
PY
set +e
OUT="$(HOPE_BENCHMARK_HARNESS="$TMP/fake_harness.py" "$BLOOD_CLI" benchmark --baseline rust-only --workload single-warm-rn --repetitions 1 --seed 9 --artifact aab --out "$TMP/out" --dry-run)"
RC=$?
set -e
[ "$RC" -eq 4 ] || { echo "fake harness exit 4 expected pass-through, got $RC" >&2; exit 1; }
printf '%s' "$OUT" | jq -e '.fake == true and (.argv | index("--baseline") != null) and (.argv | index("rust-only") != null) and (.argv | index("--dry-run") != null)' >/dev/null
pass "hope benchmark invokes harness with parsed args and passes exit code through"

echo "ALL BENCHMARK CHECKS PASSED"
