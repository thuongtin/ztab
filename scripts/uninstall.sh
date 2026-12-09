#!/bin/bash
# Stop ZTab, remove this user's login item and the app in /Applications (and a copy in
# ~/Applications). Settings stay in ~/Library/Application Support/com.thuongtin.ztab (delete that
# folder to reset them). Other users of this Mac keep their login item file
# (~/Library/LaunchAgents/com.thuongtin.ztab.plist), which then starts nothing. The upstream
# ZTab's files (dev.ztab.app) are not touched.

APP="/Applications/ZTab.app"
OLD="$HOME/Applications/ZTab.app"
LABEL=com.thuongtin.ztab
AGENT="$HOME/Library/LaunchAgents/$LABEL.plist"
ours() { [ "$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$1/Contents/Info.plist" 2>/dev/null)" = "$LABEL" ]; }
for a in "$APP" "$OLD"; do
  if ours "$a" && [ -x "$a/Contents/MacOS/ztab" ]; then
    # Without ZTAB_SETTINGS_DIR (exported for tests, it would point at the test directory).
    env -u ZTAB_SETTINGS_DIR "$a/Contents/MacOS/ztab" --set-login off || true
    break
  fi
done
launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
rm -f "$AGENT"
for a in "$APP" "$OLD"; do ours "$a" && pkill -f "^$a/Contents/MacOS/ztab" 2>/dev/null; done
for _ in $(seq 1 50); do pgrep -f "^($APP|$OLD)/Contents/MacOS/ztab" >/dev/null || break; sleep 0.1; done

if [ -d "$OLD" ] && ! [ "$OLD" -ef "$APP" ] && ours "$OLD"; then rm -rf "$OLD" && echo "removed $OLD"; fi
if ours "$APP"; then
  if [ -w /Applications ] && [ -z "$(find "$APP" ! -user "$(id -u)" -print -quit 2>/dev/null)" ]; then
    rm -rf "$APP" && echo "removed $APP"
  else
    echo "$APP belongs to another user: removing it needs an administrator (sudo)."
    sudo rm -rf "$APP" && echo "removed $APP" || echo "not removed; run: sudo rm -rf $APP" >&2
  fi
fi
echo "ZTab removed (privacy grants can be removed in System Settings > Privacy & Security)"
