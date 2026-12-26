#!/bin/zsh
# Makes "SwarmHub Preview.app", a test build with sample chats that runs beside the installed app: its own bundle id
# and settings, no update feed, no release key. Signed ad hoc, never with a release identity. It installs nothing.
# Usage: scripts/package-preview.sh <products folder of a finished build> <output folder>
set -euo pipefail
BUILD_DIR="$1"; OUT="$2"; ROOT_DIR="${0:A:h:h}"
APP="$OUT/SwarmHub Preview.app"; PLIST="$APP/Contents/Info.plist"
rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks"
cp "$BUILD_DIR/AgentApp" "$APP/Contents/MacOS/AgentApp"
/usr/bin/ditto "$BUILD_DIR/Sparkle.framework" "$APP/Contents/Frameworks/Sparkle.framework"
for BUNDLE in "$BUILD_DIR"/*.bundle; do /usr/bin/ditto "$BUNDLE" "$APP/Contents/Resources/${BUNDLE:t}"; done
# A packaged app reads these straight from Contents/Resources, as in package-release.sh.
for NAME in Avatars Samples BrowserBox ChromeExtension; do /usr/bin/ditto "$ROOT_DIR/Resources/$NAME" "$APP/Contents/Resources/$NAME"; done
/usr/bin/ditto "$ROOT_DIR/docs/releases" "$APP/Contents/Resources/releases"
/usr/bin/ditto "$ROOT_DIR/Resources/AppIcon/ThemeIcons" "$APP/Contents/Resources/ThemeIcons"
cp "$ROOT_DIR/Resources/OperationalApprovals.txt" "$ROOT_DIR/THIRD-PARTY-NOTICES.md" "$APP/Contents/Resources/"
for LPROJ in "$ROOT_DIR"/Packages/SwarmHubCore/Sources/SwarmHubCore/Resources/*.lproj; do
  /usr/bin/ditto "$LPROJ" "$APP/Contents/Resources/SwarmHubCoreL10n/${LPROJ:t}"
done
for LPROJ in "$ROOT_DIR"/Resources/Localization/*.lproj; do /usr/bin/ditto "$LPROJ" "$APP/Contents/Resources/${LPROJ:t}"; done
cp "$ROOT_DIR/Resources/AppIcon/SwarmHub-dark.icns" "$APP/Contents/Resources/AppIcon.icns"
cp "$ROOT_DIR/Resources/AppIcon/SwarmHub-dark.icns" "$APP/Contents/Resources/AppIcon-dark.icns"
cp "$ROOT_DIR/Resources/Info.plist" "$PLIST"
set_value() { /usr/libexec/PlistBuddy -c "Delete :$1" "$PLIST" 2>/dev/null || true; /usr/libexec/PlistBuddy -c "Add :$1 $2 $3" "$PLIST"; }
set_value CFBundleIdentifier string app.swarmhub.preview
set_value CFBundleName string "SwarmHub Preview"
set_value CFBundleDisplayName string "SwarmHub Preview"
set_value SwarmHubPreviewTeam bool true
set_value SUEnableAutomaticChecks bool false
set_value SUAllowsAutomaticUpdates bool false
for KEY in SUFeedURL SUPublicEDKey SUScheduledCheckInterval CFBundleURLTypes NSUserActivityTypes CFBundleIconName; do
  /usr/libexec/PlistBuddy -c "Delete :$KEY" "$PLIST" 2>/dev/null || true
done
# Search paths of the machine that built it have no place in the copy.
/usr/bin/otool -l "$APP/Contents/MacOS/AgentApp" | /usr/bin/awk '$1 == "path" && $2 ~ /^\/(Users|Applications|var)\// { print $2 }' | sort -u | while read -r OLD; do
  /usr/bin/install_name_tool -delete_rpath "$OLD" "$APP/Contents/MacOS/AgentApp" 2>/dev/null
done
/usr/bin/codesign --force --deep --sign - "$APP"
/usr/bin/codesign --verify --deep --strict "$APP"
/usr/bin/ditto -c -k --keepParent "$APP" "$OUT/SwarmHub-Preview.zip"
echo "$OUT/SwarmHub-Preview.zip"
