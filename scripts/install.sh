#!/bin/bash
# Build ZTab.app and install it to /Applications (for every user of this Mac), then start it.
# An administrator can write to /Applications without sudo; anyone else gets a clear error.
# Usage: scripts/install.sh [--login | --no-login]
#
# Start at login: by default nothing is decided here. A login item that was on (this fork's, or the
# upstream ZTab's for the same /Applications/ZTab.app, which ZTab takes over at launch, or for the
# per-user copy this script removes, which it points at the new copy) stays on; otherwise ZTab's
# first launch asks in its Set up window. --login turns it on now
# (`ztab --set-login on`: writes ~/Library/LaunchAgents/com.thuongtin.ztab.plist and loads it,
# which starts ZTab); --no-login turns it off and records that (`ztab --set-login off`), so the
# first launch does not ask. If launchd refuses the job (for example ZTab is switched off under
# System Settings > General > Login Items > Allow in the Background), ZTab is started directly.
#
# The upstream ZTab (bundle id dev.ztab.app) is replaced: a running copy is stopped, and a
# per-user copy in ~/Applications is removed, so there is exactly one ZTab.
#
# The binary runs without ZTAB_SETTINGS_DIR: exported for tests, it would send the login item
# into the test directory.
set -euo pipefail
cd "$(dirname "$0")/.."
DEST="/Applications/ZTab.app"
OLD="$HOME/Applications/ZTab.app"
AGENT="$HOME/Library/LaunchAgents/com.thuongtin.ztab.plist"
LEGACY_AGENT="$HOME/Library/LaunchAgents/dev.ztab.app.plist"
LOGIN=auto
for a in "$@"; do
  case "$a" in
    --login) LOGIN=on ;;
    --no-login) LOGIN=off ;;
    *) echo "usage: scripts/install.sh [--login | --no-login]" >&2; exit 2 ;;
  esac
done

# Before anything is stopped: can this user replace /Applications/ZTab.app?
if [ ! -w /Applications ]; then
  echo "install.sh: $(id -un) cannot write to /Applications (not an administrator)." >&2
  exit 1
elif [ -e "$DEST" ] && [ -n "$(find "$DEST" ! -user "$(id -u)" -print -quit 2>/dev/null)" ]; then
  echo "install.sh: $DEST belongs to $(stat -f %Su "$DEST") (installed by a package?)." >&2
  echo "  Remove it first: sudo rm -rf $DEST" >&2
  exit 1
fi

scripts/bundle.sh
pkill -x ztab 2>/dev/null || true
for _ in $(seq 1 50); do pgrep -x ztab >/dev/null || break; sleep 0.1; done
rm -rf "$DEST"
cp -R dist/ZTab.app "$DEST"

# A per-user copy (this fork's or the upstream ZTab's; never the copy just installed, should
# ~/Applications lead to /Applications). When the upstream login agent starts it, the login item
# moves to the new copy below (ZTab's own take-over only adopts an agent for its own binary).
LEGACY_OLD=false
if [ -d "$OLD" ] && ! [ "$OLD" -ef "$DEST" ]; then
  case "$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$OLD/Contents/Info.plist" 2>/dev/null)" in
    com.thuongtin.ztab | dev.ztab.app)
      if [ -f "$LEGACY_AGENT" ] && [ "$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:0' "$LEGACY_AGENT" 2>/dev/null || true)" = "$OLD/Contents/MacOS/ztab" ]; then
        LEGACY_OLD=true
      fi
      rm -rf "$OLD" && echo "removed the old copy $OLD"
      ;;
  esac
fi

BIN="$DEST/Contents/MacOS/ztab"
if [ "$LOGIN" = on ] || { [ "$LOGIN" = auto ] && { [ -f "$AGENT" ] || [ "$LEGACY_OLD" = true ]; }; }; then
  # On, or on before: point it at this copy.
  if ! env -u ZTAB_SETTINGS_DIR "$BIN" --set-login on; then
    echo "install.sh: the login item was not loaded; starting ZTab directly" >&2
    open -g "$DEST" --args --background
  fi
else
  [ "$LOGIN" = off ] && { env -u ZTAB_SETTINGS_DIR "$BIN" --set-login off >/dev/null || true; }
  open -g "$DEST"
fi
# The upstream agent for the removed copy: replaced once this fork's agent is written, or retired
# with --no-login (it would only start a program that is gone).
if [ "$LEGACY_OLD" = true ] && { [ "$LOGIN" = off ] || [ -f "$AGENT" ]; }; then
  rm -f "$LEGACY_AGENT" && echo "removed $LEGACY_AGENT (it started the removed copy)"
fi
echo "installed $DEST"
