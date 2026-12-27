#!/usr/bin/env bash
# One-command local installer for Hope.
#
# Builds the Blood CLI and Rust binaries, fetches the pinned OpenTUI native
# library, installs command symlinks into ~/.local/bin (or --prefix), and
# installs a persistent per-user coordinator service on macOS/Linux.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${HOPE_INSTALL_PREFIX:-$HOME/.local/bin}"
STATE_HOME="${HOPE_HOME:-$HOME/.hope}"
INSTALL_SERVICE=1
SKIP_BUILD=0
PROFILE="release"
UNINSTALL=0

usage() {
    cat <<EOF
usage: ./install.sh [options]

Options:
  --prefix DIR      Install command symlinks here (default: ~/.local/bin)
  --home DIR        Coordinator state directory (default: ~/.hope)
  --debug           Build/use debug Rust binaries (default: release)
  --skip-build      Reuse existing built binaries
  --no-service      Install symlinks only; do not configure/start coordinator
  --uninstall       Remove symlinks and stop/remove coordinator service
  -h, --help        Show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix) [ $# -ge 2 ] || { echo "install.sh: --prefix requires a value" >&2; exit 2; }; PREFIX="$2"; shift 2 ;;
        --prefix=*) PREFIX="${1#*=}"; shift ;;
        --home) [ $# -ge 2 ] || { echo "install.sh: --home requires a value" >&2; exit 2; }; STATE_HOME="$2"; shift 2 ;;
        --home=*) STATE_HOME="${1#*=}"; shift ;;
        --debug) PROFILE="debug"; shift ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --no-service) INSTALL_SERVICE=0; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "install.sh: unknown option $1" >&2; usage >&2; exit 2 ;;
    esac
done

SERVICE_LABEL="dev.hope.coordinator"
PLIST="$HOME/Library/LaunchAgents/$SERVICE_LABEL.plist"
SYSTEMD_DIR="$HOME/.config/systemd/user"
SYSTEMD_UNIT="$SYSTEMD_DIR/$SERVICE_LABEL.service"

uninstall() {
    local name target
    for name in hope hope-top hope-coordinator hope-client hope-policy hope-admin; do
        target="$PREFIX/$name"
        if [ -L "$target" ] && readlink "$target" | grep -q "$ROOT"; then
            rm -f "$target"
            echo "Removed $target"
        fi
    done
    if [ "$(uname -s)" = "Darwin" ] && [ -f "$PLIST" ]; then
        launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
        rm -f "$PLIST"
        echo "Removed LaunchAgent $PLIST"
    elif command -v systemctl >/dev/null 2>&1 && [ -f "$SYSTEMD_UNIT" ]; then
        systemctl --user disable --now "$SERVICE_LABEL" 2>/dev/null || true
        rm -f "$SYSTEMD_UNIT"
        systemctl --user daemon-reload 2>/dev/null || true
        echo "Removed systemd user unit $SYSTEMD_UNIT"
    fi
}

if [ "$UNINSTALL" = 1 ]; then
    uninstall
    exit 0
fi

case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) ;;
    Linux-x86_64) ;;
    *) echo "install.sh: unsupported host $(uname -s)-$(uname -m); supported: macOS arm64, Linux x86_64" >&2; exit 3 ;;
esac

mkdir -p "$PREFIX" "$STATE_HOME"

if [ "$SKIP_BUILD" != 1 ]; then
    echo "==> Fetching pinned OpenTUI native library"
    "$ROOT/scripts/fetch-opentui.sh"

    echo "==> Building Rust binaries ($PROFILE)"
    cargo build --manifest-path "$ROOT/core/rust/Cargo.toml" --profile "$PROFILE" --offline \
        -p hope-top -p hope-coordinator

    echo "==> Building Blood CLI and policy worker"
    if command -v blood >/dev/null 2>&1; then
        (
            cd "$ROOT/core/blood"
            blood build hope_cli.main -o cli/hope
            blood build hope_policy.main -o policy/hope-policy
        )
    elif [ ! -x "$ROOT/core/blood/cli/hope" ]; then
        echo "install.sh: blood compiler not found and no prebuilt CLI at core/blood/cli/hope" >&2
        exit 3
    else
        echo "install.sh: blood compiler not on PATH; using existing core/blood/cli/hope" >&2
    fi
fi

if [ "$PROFILE" = "release" ]; then
    RUST_TARGET="$ROOT/core/rust/target/release"
else
    RUST_TARGET="$ROOT/core/rust/target/debug"
fi
for bin in hope-top hope-coordinator hope-client hope-admin; do
    [ -x "$RUST_TARGET/$bin" ] || { echo "install.sh: missing built binary $RUST_TARGET/$bin" >&2; exit 3; }
done
[ -x "$ROOT/core/blood/cli/hope" ] || { echo "install.sh: missing Blood CLI core/blood/cli/hope" >&2; exit 3; }

link_bin() {
    local name="$1" target="$2"
    if [ ! -x "$target" ]; then
        return 0
    fi
    ln -sf "$target" "$PREFIX/$name"
    echo "Installed $PREFIX/$name -> $target"
}
link_bin hope "$ROOT/core/blood/cli/hope"
link_bin hope-top "$RUST_TARGET/hope-top"
link_bin hope-coordinator "$RUST_TARGET/hope-coordinator"
link_bin hope-client "$RUST_TARGET/hope-client"
link_bin hope-policy "$ROOT/core/blood/policy/hope-policy"
link_bin hope-admin "$RUST_TARGET/hope-admin"

if [ "$INSTALL_SERVICE" = 1 ]; then
    COORD="$RUST_TARGET/hope-coordinator"
    POLICY_ARGS=()
    if [ -x "$ROOT/core/blood/policy/hope-policy" ]; then
        POLICY_ARGS=(--policy-worker "$ROOT/core/blood/policy/hope-policy")
    fi
    ANDROID_ARGS=()
    for cand in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/android-sdk" "$HOME/Library/Android/sdk"; do
        if [ -n "$cand" ] && [ -d "$cand/platforms" ] && [ -d "$cand/build-tools" ]; then
            ANDROID_ARGS=(--android-sdk "$cand")
            break
        fi
    done
    if [ "$(uname -s)" = "Darwin" ]; then
        mkdir -p "$HOME/Library/LaunchAgents"
        cat > "$PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$SERVICE_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$COORD</string>
    <string>--home</string><string>$STATE_HOME</string>
    <string>--idle-grace-ms</string><string>31536000000</string>
$([ "${#POLICY_ARGS[@]}" -gt 0 ] && printf '    <string>%s</string><string>%s</string>\n' "${POLICY_ARGS[0]}" "${POLICY_ARGS[1]}")
$([ "${#ANDROID_ARGS[@]}" -gt 0 ] && printf '    <string>%s</string><string>%s</string>\n' "${ANDROID_ARGS[0]}" "${ANDROID_ARGS[1]}")
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>
  <dict><key>SuccessfulExit</key><false/></dict>
  <key>StandardOutPath</key><string>$STATE_HOME/coordinator.out.log</string>
  <key>StandardErrorPath</key><string>$STATE_HOME/coordinator.err.log</string>
</dict>
</plist>
PLIST
        "$PREFIX/hope" --home "$STATE_HOME" daemon stop >/dev/null 2>&1 || true
        launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
        launchctl bootstrap "gui/$(id -u)" "$PLIST"
        echo "Installed and started LaunchAgent $PLIST"
    elif command -v systemctl >/dev/null 2>&1; then
        mkdir -p "$SYSTEMD_DIR"
        {
            echo "[Unit]"
            echo "Description=Hope local build coordinator"
            echo "After=default.target"
            echo ""
            echo "[Service]"
            echo "Type=simple"
            echo "ExecStart=$COORD --home $STATE_HOME --idle-grace-ms 31536000000 ${POLICY_ARGS[*]:-} ${ANDROID_ARGS[*]:-}"
            echo "Restart=on-failure"
            echo ""
            echo "[Install]"
            echo "WantedBy=default.target"
        } > "$SYSTEMD_UNIT"
        "$PREFIX/hope" --home "$STATE_HOME" daemon stop >/dev/null 2>&1 || true
        systemctl --user daemon-reload
        systemctl --user enable --now "$SERVICE_LABEL"
        echo "Installed and started systemd user unit $SYSTEMD_UNIT"
    else
        echo "install.sh: no launchd/systemd; start coordinator manually: $COORD --home $STATE_HOME --idle-grace-ms 31536000000" >&2
    fi

    # Wait briefly for the socket, then smoke-test the installed CLI.
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        [ -S "$STATE_HOME/run/coordinator.sock" ] && break
        sleep 0.2
    done
    if [ -S "$STATE_HOME/run/coordinator.sock" ]; then
        command -v hope >/dev/null 2>&1 || true
        if command -v hope >/dev/null 2>&1; then
            hope --home "$STATE_HOME" top --once >/dev/null
            echo "Coordinator socket is live; 'hope top --once' succeeded."
        fi
    fi
fi

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *) echo "NOTE: $PREFIX is not in PATH. Add: export PATH=\"$PREFIX:\$PATH\"" >&2 ;;
esac
echo "Hope installed. Run: hope top"
