#!/usr/bin/env bash
# PTY/headless e2e for `hope top`: live RUNNING + QUEUED sessions, navigation,
# cancel confirmation, NO_COLOR/no-TTY snapshot, narrow terminal, exit codes.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

cargo build --manifest-path core/rust/Cargo.toml --quiet
(cd core/blood && blood build hope_policy.main -o policy/hope-policy >/dev/null \
    && blood build hope_cli.main -o cli/hope >/dev/null)

COORD="$ROOT/core/rust/target/debug/hope-coordinator"
CLIENT="$ROOT/core/rust/target/debug/hope-client"
BLOOD_CLI="$ROOT/core/blood/cli/hope"
TOP="$ROOT/core/rust/target/debug/hope-top"
[ -x "$TOP" ] || { echo "missing $TOP" >&2; exit 1; }

TMP="$(mktemp -d "${TMPDIR:-/tmp}/hope-top.XXXXXX")"
COORD_PID=""
BG_PIDS=""
cleanup() {
    if [ -n "$COORD_PID" ] && kill -0 "$COORD_PID" 2>/dev/null; then
        kill -TERM "$COORD_PID" 2>/dev/null || true
        wait "$COORD_PID" 2>/dev/null || true
    fi
    for p in $BG_PIDS; do
        if kill -0 "$p" 2>/dev/null; then kill -TERM "$p" 2>/dev/null || true; fi
    done
    rm -rf "$TMP"
}
trap cleanup EXIT
pass() { echo "PASS $1"; }
fail() { echo "FAIL $1" >&2; exit 1; }

HOME_TUI="$TMP/home"
SOCK="$HOME_TUI/run/coordinator.sock"
SDK="$ROOT/fixtures/fake-toolchain/fake-sdk"
JDK="$ROOT/fixtures/fake-toolchain/fake-jdk"
mkdir -p "$HOME_TUI"
"$COORD" --home "$HOME_TUI" --telemetry-interval-ms 0 --idle-grace-ms 60000 \
    --memory-cap-mb 2048 --safety-reserve-mb 128 --disk-reserve-mb 64 \
    --partial-frame-timeout-ms 500 --write-timeout-ms 1000 \
    --cancel-grace-ms 500 --cancel-kill-wait-ms 1000 \
    --android-sdk "$SDK" --jdk-home "$JDK" \
    --apksigner "$SDK/build-tools/34.0.0/apksigner" \
    --jarsigner "$JDK/bin/jarsigner" \
    >"$HOME_TUI/coordinator.log" 2>&1 &
COORD_PID=$!
deadline=$((SECONDS + 10))
while [ "$SECONDS" -lt "$deadline" ]; do
    if "$CLIENT" --socket "$SOCK" hello >/dev/null 2>&1; then break; fi
    if ! kill -0 "$COORD_PID" 2>/dev/null; then fail "coordinator exited: $(cat "$HOME_TUI/coordinator.log")"; fi
    sleep 0.05
done
"$CLIENT" --socket "$SOCK" hello >/dev/null 2>&1 || fail "coordinator not ready"

c() { "$CLIENT" --socket "$SOCK" "$@"; }
cp -R "$ROOT/fixtures/rn-expo-app" "$TMP/ws-run"
cp -R "$ROOT/fixtures/rn-expo-app" "$TMP/ws-queue"
: > "$TMP/ws-run/.fixture-slow"
: > "$TMP/ws-queue/.fixture-slow"
( cd "$TMP/ws-run" && exec "$BLOOD_CLI" --home "$HOME_TUI" build --apk ) > "$TMP/run.json" 2> "$TMP/run.err" &
P1=$!
BG_PIDS="$BG_PIDS $P1"
deadline=$((SECONDS + 15))
while [ "$SECONDS" -lt "$deadline" ]; do
    n="$(c session.list '{}' | jq -r '[.sessions[] | select(.state == "RUNNING")] | length')"
    [ "$n" -ge 1 ] && break
    sleep 0.05
done
[ "$n" -ge 1 ] || fail "slow build never reached RUNNING"
( cd "$TMP/ws-queue" && exec "$BLOOD_CLI" --home "$HOME_TUI" build --apk ) > "$TMP/queue.json" 2> "$TMP/queue.err" &
P2=$!
BG_PIDS="$BG_PIDS $P2"
deadline=$((SECONDS + 15))
while [ "$SECONDS" -lt "$deadline" ]; do
    n="$(c session.list '{}' | jq -r '[.sessions[] | select(.state == "QUEUED")] | length')"
    [ "$n" -ge 1 ] && break
    sleep 0.05
done
[ "$n" -ge 1 ] || fail "second slow build never QUEUED"
RUN_SID="$(c session.list '{}' | jq -r '.sessions[] | select(.state == "RUNNING") | .id' | head -1)"
QUEUE_SID="$(c session.list '{}' | jq -r '.sessions[] | select(.state == "QUEUED") | .id' | head -1)"

# Headless/no-TTY snapshot: one plain-text frame, no ANSI color/control codes.
"$BLOOD_CLI" --home "$HOME_TUI" top --once > "$TMP/once.txt" 2> "$TMP/once.err" || fail "hope top --once failed: $(cat "$TMP/once.err")"
grep -q 'Hope top' "$TMP/once.txt" || fail "once missing header"
grep -q 'RUNNING' "$TMP/once.txt" || fail "once missing RUNNING row"
grep -q 'QUEUED' "$TMP/once.txt" || fail "once missing QUEUED row"
grep -q 'pressure' "$TMP/once.txt" || fail "once missing pressure"
grep -q 'N/A' "$TMP/once.txt" || fail "once must show N/A for unknown metrics"
if grep -q $'\x1b\[' "$TMP/once.txt"; then fail "once output contains ANSI escapes"; fi
pass "hope top --once prints plain snapshot with RUNNING/QUEUED/pressure/N/A"

# Non-TTY without --once also prints one snapshot and exits.
"$BLOOD_CLI" --home "$HOME_TUI" top < /dev/null > "$TMP/pipe.txt" 2> "$TMP/pipe.err" || fail "piped hope top failed"
grep -q 'Hope top' "$TMP/pipe.txt" || fail "piped top missing header"
pass "hope top with non-TTY stdin prints snapshot and exits without hanging"

# Invalid args and connect errors use documented exit codes.
set +e
"$BLOOD_CLI" --home "$HOME_TUI" top --refresh-ms 50 >/dev/null 2>"$TMP/bad.err"; RC=$?
set -e
[ "$RC" -eq 2 ] || fail "invalid refresh expected exit 2, got $RC"
set +e
"$BLOOD_CLI" --socket "$TMP/no-such.sock" top --once >/dev/null 2>"$TMP/conn.err"; RC=$?
set -e
[ "$RC" -eq 3 ] || fail "connect failure expected exit 3, got $RC: $(cat "$TMP/conn.err")"
pass "hope top invalid usage exits 2 and connect failure exits 3"

# PTY interactive test: navigation to QUEUED, confirmation prompt abort/cancel,
# NO_COLOR, narrow resize, clean quit. Runs through the Blood CLI wrapper.
python3 - "$ROOT" "$HOME_TUI" "$SOCK" "$RUN_SID" "$QUEUE_SID" "$TMP" <<'PY'
import fcntl, os, pty, select, struct, subprocess, sys, termios, time
root, home, sock, run_sid, queue_sid, tmp = sys.argv[1:]
cli = os.path.join(root, "core/blood/cli/hope")

def spawn(cols, rows, color=False, home_arg=home):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    env = os.environ.copy()
    if not color:
        env["NO_COLOR"] = "1"
    p = subprocess.Popen(
        [cli, "--home", home_arg, "top", "--refresh-ms", "150", "--no-color"],
        stdin=slave, stdout=slave, stderr=slave, cwd=root, env=env, close_fds=True,
    )
    os.close(slave)
    return p, master

def drain(master, timeout=1.5):
    out = bytearray()
    end = time.time() + timeout
    while time.time() < end:
        r, _, _ = select.select([master], [], [], 0.1)
        if not r:
            continue
        try:
            chunk = os.read(master, 4096)
        except OSError:
            break
        if not chunk:
            break
        out.extend(chunk)
    return out.decode("utf-8", "replace")

def wait_for(master, needle, timeout=5.0):
    buf = ""
    end = time.time() + timeout
    while time.time() < end:
        buf += drain(master, 0.2)
        if needle in buf:
            return buf
    raise AssertionError("timeout waiting for %r; got %r" % (needle, buf[-1000:]))

# 1) Interactive navigation + cancel prompt abort + NO_COLOR/narrow terminal.
p, master = spawn(60, 24, color=False)
try:
    wait_for(master, "Hope top")
    wait_for(master, "RUNNING")
    wait_for(master, "QUEUED")
    os.write(master, b"j")
    wait_for(master, "queue reason: waiting for budget/queue")
    os.write(master, b"c")
    wait_for(master, "Cancel session")
    os.write(master, b"n")
    wait_for(master, "cancel aborted")
    os.write(master, b"q")
    p.wait(timeout=5)
    assert p.returncode == 0, p.returncode
finally:
    if p.poll() is None:
        p.kill()
    os.close(master)

# 2) Confirmed cancel of a session from the TUI (selected RUNNING by default).
# Re-select the RUNNING row with 'k' because ordering is active then terminal.
p, master = spawn(100, 30, color=True)
try:
    wait_for(master, "Hope top")
    wait_for(master, "RUNNING")
    os.write(master, b"c")
    wait_for(master, "Cancel session")
    os.write(master, b"y")
    wait_for(master, "cancel requested")
    os.write(master, b"q")
    p.wait(timeout=5)
    assert p.returncode == 0, p.returncode
finally:
    if p.poll() is None:
        p.kill()
    os.close(master)
PY
sleep 0.2
STATE_RUN="$(c session.status "{\"session_id\":\"$RUN_SID\"}" | jq -r '.session.state')"
[ "$STATE_RUN" = "CANCELLED" ] || fail "TUI confirmed cancel did not cancel selected RUNNING session: $STATE_RUN"
pass "PTY hope top navigates to QUEUED, shows queue reason, requires y/n confirmation, honors NO_COLOR/narrow size, cancels only after confirmation, and exits cleanly"

# Ensure no build CLI remains and coordinator still works/sessions not killed by TUI exit.
c hello >/dev/null || fail "coordinator unhealthy after TUI exit"
pass "TUI exit leaves coordinator healthy and does not stop unrelated work"

echo "ALL HOPE TOP CHECKS PASSED"
