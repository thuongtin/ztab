#!/bin/bash
# Build a notarized release: dist/ZTab.app (stapled) and dist/ZTab-<version>.dmg (stapled).
#
#   ZTAB_TEAM_ID=<team id> ZTAB_NOTARY_PROFILE=<keychain profile> scripts/release.sh
#
# ZTAB_TEAM_ID (required): the Apple Developer team that signs. The script picks the one
#   "Developer ID Application: ... (<team id>)" identity in the keychain and refuses to run when
#   there is none or more than one, so a release is never signed for another team by mistake.
# ZTAB_NOTARY_PROFILE (required): a notarytool keychain profile for that team, saved once with
#   `xcrun notarytool store-credentials <profile> --apple-id ... --team-id ...`.
# ZTAB_SKIP_NOTARIZE=1: sign only (no upload), to check the signing steps.
#
# Steps: build and sign the app with the hardened runtime and a secure timestamp (bundle.sh);
# notarize a zip of it and staple the ticket to the app; put the stapled app into a compressed
# disk image with an Applications link; sign, notarize and staple the image; check both with
# Gatekeeper (spctl) and stapler. Nothing is installed: everything stays in dist/.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${ZTAB_TEAM_ID:?set ZTAB_TEAM_ID to your Apple Developer team id}"
SKIP_NOTARIZE="${ZTAB_SKIP_NOTARIZE:-0}"
if [ "$SKIP_NOTARIZE" != 1 ]; then
  : "${ZTAB_NOTARY_PROFILE:?set ZTAB_NOTARY_PROFILE to a notarytool keychain profile (or ZTAB_SKIP_NOTARIZE=1)}"
fi
VERSION=$(sed -n '/^version = /{s/^version = "\(.*\)"/\1/p;q;}' Cargo.toml)
PLIST_VERSION=$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' packaging/Info.plist)
[ "$VERSION" = "$PLIST_VERSION" ] || { echo "version mismatch: Cargo.toml $VERSION, Info.plist $PLIST_VERSION" >&2; exit 1; }

# The one valid Developer ID Application identity of this team (by its SHA-1 hash).
pick() {
  security find-identity -v -p codesigning \
    | awk -v want="$1: " -v team="($ZTAB_TEAM_ID)\"" 'index($0, "\"" want) && index($0, team) { print $2 }'
}
APP_IDS=$(pick "Developer ID Application")
[ "$(printf '%s' "$APP_IDS" | grep -c .)" = 1 ] \
  || { echo "release.sh: need exactly one 'Developer ID Application' identity for team $ZTAB_TEAM_ID, found: ${APP_IDS:-none}" >&2; exit 1; }
APP_ID="$APP_IDS"
echo "signing with $(security find-identity -v -p codesigning | grep "$APP_ID" | sed 's/^ *[0-9]*) [0-9A-F]* //')"

APP=dist/ZTab.app
DMG="dist/ZTab-$VERSION.dmg"
ZTAB_SIGN_IDENTITY="$APP_ID" ZTAB_HARDENED=1 scripts/bundle.sh ztab "$APP"
codesign --verify --strict --deep "$APP"
# Read once into a variable: `codesign ... | grep -q` under pipefail fails when grep exits early.
SIG=$(codesign -dv "$APP" 2>&1)
TEAM=$(printf '%s\n' "$SIG" | sed -n 's/^TeamIdentifier=//p')
[ "$TEAM" = "$ZTAB_TEAM_ID" ] || { echo "release.sh: signed for team '$TEAM', expected $ZTAB_TEAM_ID" >&2; exit 1; }
case "$SIG" in *"flags="*"(runtime)"*) ;; *) echo "release.sh: no hardened runtime" >&2; exit 1 ;; esac

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
notarize() {
  xcrun notarytool submit "$1" --keychain-profile "$ZTAB_NOTARY_PROFILE" --wait --output-format json \
    | tee "$WORK/notary.json"
  [ "$(/usr/bin/plutil -extract status raw -o - "$WORK/notary.json")" = Accepted ] \
    || { echo "release.sh: notarization of $1 was not accepted (xcrun notarytool log <id> --keychain-profile ...)" >&2; exit 1; }
}

if [ "$SKIP_NOTARIZE" != 1 ]; then
  ditto -c -k --keepParent "$APP" "$WORK/ZTab.zip"
  notarize "$WORK/ZTab.zip"
  xcrun stapler staple "$APP"
fi

mkdir -p "$WORK/dmg"
ditto "$APP" "$WORK/dmg/ZTab.app"
ln -s /Applications "$WORK/dmg/Applications"
rm -f "$DMG"
hdiutil create -quiet -volname "ZTab $VERSION" -srcfolder "$WORK/dmg" -fs APFS -format UDZO -ov "$DMG"
codesign -f -s "$APP_ID" --timestamp "$DMG"
if [ "$SKIP_NOTARIZE" != 1 ]; then
  notarize "$DMG"
  xcrun stapler staple "$DMG"
  echo "== checks"
  spctl -a -vv -t exec "$APP"
  spctl -a -vv -t open --context context:primary-signature "$DMG"
  xcrun stapler validate "$APP"
  xcrun stapler validate "$DMG"
fi
shasum -a 256 "$DMG"
echo "built $APP and $DMG"
