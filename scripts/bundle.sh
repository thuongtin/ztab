#!/bin/bash
# Build ZTab.app: release build, bundle, sign.
# Usage: scripts/bundle.sh [bin-name (default ztab)] [app-path (default dist/ZTab.app)]
#
# Signing identity: $ZTAB_SIGN_IDENTITY (a name or SHA-1 hash from `security find-identity -v -p
# codesigning`, for example your "Apple Development: ..." identity), else the self-signed
# `ztab-local-codesign` if it exists, else ad hoc (privacy grants then reset on every rebuild).
# ZTAB_HARDENED=1 adds the hardened runtime and a secure timestamp (needed for notarization; see
# scripts/release.sh). Honours CARGO_TARGET_DIR.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="${1:-ztab}"
BUNDLE_ID=com.thuongtin.ztab
export PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$HOME/.cargo/bin:$PATH"
cargo build --release --bin "$BIN"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
APP="${2:-dist/ZTab.app}"
rm -rf "$APP"
mkdir -p "$(dirname "$APP")" "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$TARGET_DIR/release/$BIN" "$APP/Contents/MacOS/ztab"
cp packaging/Info.plist "$APP/Contents/Info.plist"
[ -f packaging/AppIcon.icns ] && cp packaging/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
PLIST_ID=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$APP/Contents/Info.plist")
[ "$PLIST_ID" = "$BUNDLE_ID" ] || { echo "bundle.sh: Info.plist says $PLIST_ID, expected $BUNDLE_ID" >&2; exit 1; }
OPTS=()
[ "${ZTAB_HARDENED:-0}" = 1 ] && OPTS=(--options runtime --timestamp)
IDENTITY="${ZTAB_SIGN_IDENTITY:-ztab-local-codesign}"
# The identity list is read into a variable first: `... | grep -q` fails under pipefail when grep
# stops reading early (SIGPIPE), which would silently fall back to ad hoc signing.
if [ -n "${ZTAB_SIGN_IDENTITY:-}" ] || [[ "$(security find-identity -p codesigning)" == *"\"$IDENTITY\""* ]]; then
  codesign -f -s "$IDENTITY" --identifier "$BUNDLE_ID" ${OPTS[@]+"${OPTS[@]}"} "$APP"
else
  echo "warning: identity '$IDENTITY' not found; ad-hoc signing (permissions reset on every rebuild)" >&2
  codesign -f -s - --identifier "$BUNDLE_ID" ${OPTS[@]+"${OPTS[@]}"} "$APP"
fi
codesign --verify --strict "$APP"
echo "built $APP"
