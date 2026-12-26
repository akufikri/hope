#!/usr/bin/env bash
# Fetch the OpenTUI 0.9.19 native library archive matching this host.
# Required once per checkout before building hope-top (see README).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="0.9.19"
DEST="$ROOT/vendor/opentui-native"
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64)
        TARGET="darwin-arm64"
        SHA256="101f670350c17bce1d6c286feb1ea6cc3ca537527bb0673b08755f272bebdf7b"
        ;;
    Linux-x86_64)
        TARGET="linux-x64"
        SHA256="0605fc5730ecfbd6a115ae339e1a149c03f6f65df0e3b47304d502f3110d90f3"
        ;;
    *)
        echo "fetch-opentui: unsupported host $(uname -s)-$(uname -m); supported: darwin-arm64, linux-x64" >&2
        exit 1
        ;;
esac
MARKER="$DEST/.opentui-version"
if [ -f "$DEST/opentui.h" ] && [ "$(cat "$MARKER" 2>/dev/null || true)" = "$VERSION-$TARGET" ]; then
    echo "OpenTUI native $VERSION ($TARGET) already present at $DEST"
    exit 0
fi
TMP="$(mktemp -d "${TMPDIR:-/tmp}/opentui-native.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
ASSET="opentui-native-v${VERSION}-${TARGET}.zip"
URL="https://github.com/anomalyco/opentui/releases/download/v${VERSION}/${ASSET}"
echo "Downloading $URL"
curl -fsSL -o "$TMP/$ASSET" "$URL"
ACTUAL="$(shasum -a 256 "$TMP/$ASSET" | awk '{print $1}')"
if [ "$ACTUAL" != "$SHA256" ]; then
    echo "fetch-opentui: sha256 mismatch for $ASSET: got $ACTUAL want $SHA256" >&2
    exit 1
fi
rm -rf "$DEST"
mkdir -p "$DEST"
unzip -q "$TMP/$ASSET" -d "$DEST"
[ -f "$DEST/opentui.h" ] || { echo "fetch-opentui: archive missing opentui.h" >&2; exit 1; }
printf '%s\n' "$VERSION-$TARGET" > "$MARKER"
echo "Installed OpenTUI native $VERSION ($TARGET) to $DEST"
