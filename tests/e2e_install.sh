#!/usr/bin/env bash
# End-to-end installer smoke: isolated prefix/home, no service mutation.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
TMP="$(mktemp -d /tmp/hope-install.XXXXXX)"
BIN="$TMP/bin"
HOME_DIR="$TMP/home"
PASS_COUNT=0
cleanup() {
    PATH="$BIN:$PATH" "$BIN/hope" --home "$HOME_DIR" daemon stop >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT
pass() { echo "PASS $1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { echo "FAIL $1" >&2; exit 1; }

./install.sh --debug --prefix "$BIN" --home "$HOME_DIR" --no-service > "$TMP/install.log" 2>&1 \
    || { cat "$TMP/install.log" >&2; fail "install.sh failed"; }
for name in hope hope-top hope-coordinator hope-client hope-policy hope-admin; do
    [ -L "$BIN/$name" ] || fail "installer did not link $name"
    [ -x "$BIN/$name" ] || fail "installed $name is not executable"
done
pass "install.sh builds and links hope, hope-top, hope-coordinator, hope-client, hope-policy, hope-admin without manual symlinks"

HELP="$(PATH="$BIN:$PATH" "$BIN/hope" --help)"
printf '%s' "$HELP" | grep -q "daemon start" || fail "installed CLI help missing daemon start"
pass "installed hope CLI resolves from prefix and exposes commands"

START="$(HOPE_COORDINATOR_BIN="$BIN/hope-coordinator" PATH="$BIN:$PATH" "$BIN/hope" --home "$HOME_DIR" daemon start)"
printf '%s' "$START" | jq -e '.started == true' >/dev/null || fail "daemon start from installed path failed: $START"
TOP="$(PATH="$BIN:$PATH" "$BIN/hope" --home "$HOME_DIR" top --once)"
printf '%s' "$TOP" | grep -q "Hope top" || fail "hope top --once failed: $TOP"
STOP="$(PATH="$BIN:$PATH" "$BIN/hope" --home "$HOME_DIR" daemon stop)"
printf '%s' "$STOP" | jq -e '.stopped == true' >/dev/null || fail "daemon stop failed: $STOP"
pass "installed coordinator starts, hope top --once works, daemon stops"

echo
echo "ALL INSTALL E2E CHECKS PASSED ($PASS_COUNT)"
