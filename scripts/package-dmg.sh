#!/bin/zsh
# Builds a branded, signed, Apple-notarized, and stapled macOS DMG installer from a signed SwarmHub.app.
#
# Usage:
#   ./scripts/package-dmg.sh /path/to/SwarmHub.app /path/to/output.dmg
#
# Uses dmgbuild (pure-Python DS_Store layout, 100% headless over SSH with no Finder GUI needed)
# plus scripts/render-dmg-background.swift for a Retina 2x dark-studio background.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
die() { echo "ERROR: $*" >&2; exit 1; }
[[ $# == 2 ]] || die "usage: $0 /path/to/SwarmHub.app /path/to/output.dmg"

APP_PATH="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
DMG_PATH="$2"
[[ -d "$APP_PATH" && "$APP_PATH" == *.app ]] || die "expected an .app bundle: $APP_PATH"
APP_NAME="$(basename "$APP_PATH" .app)"
mkdir -p "$(dirname "$DMG_PATH")"
DMG_PATH="$(cd "$(dirname "$DMG_PATH")" && pwd)/$(basename "$DMG_PATH")"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/swarmhub-dmg.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

# 1. Render 2x Retina background image with native CoreGraphics/AppKit.
BG_PNG="$WORK/background.png"
/usr/bin/xcrun swift "$ROOT_DIR/scripts/render-dmg-background.swift" "$BG_PNG"

# 2. Ensure headless dmgbuild tool is available in a reusable user cache venv.
VENV="${SWARMHUB_DMG_VENV:-$HOME/.cache/swarmhub-dmg-venv}"
if [[ ! -x "$VENV/bin/dmgbuild" ]]; then
  /usr/bin/python3 -m venv "$VENV"
  "$VENV/bin/pip" install --quiet --upgrade pip dmgbuild
fi

# 3. Write dmgbuild settings (600x380 Finder window, 128px icons, custom volume icon & background).
ICON_ARGS=()
VOL_ICON="$APP_PATH/Contents/Resources/AppIcon.icns"
SETTINGS="$WORK/dmgbuild-settings.py"
cat << PY > "$SETTINGS"
format = "UDZO"
compression_level = 9
size = None
files = [${(qq)APP_PATH}]
symlinks = {"Applications": "/Applications"}
icon_locations = {
    ${(qq)APP_NAME} + ".app": (165, 178),
    "Applications": (435, 178),
}
background = ${(qq)BG_PNG}
window_rect = ((200, 200), (600, 380))
default_view = "icon-view"
show_status_bar = False
show_tab_view = False
show_toolbar = False
show_pathbar = False
show_sidebar = False
arrange_by = None
grid_offset = (0, 0)
grid_spacing = 100
scroll_position = (0, 0)
label_pos = "bottom"
text_size = 13
icon_size = 120
include_icon_view_settings = "auto"
include_list_view_settings = False
PY
if [[ -s "$VOL_ICON" ]]; then
  printf 'icon = %s\n' "${(qq)VOL_ICON}" >> "$SETTINGS"
fi

rm -f "$DMG_PATH"
"$VENV/bin/dmgbuild" -s "$SETTINGS" "$APP_NAME" "$DMG_PATH"

# 4. Codesign the DMG with Developer ID (when SWARMHUB_SIGN_IDENTITY is set and not "-").
SIGN_ID="${SWARMHUB_SIGN_IDENTITY:-}"
if [[ -n "$SIGN_ID" && "$SIGN_ID" != - ]]; then
  SIGN_ARGS=(--force --sign "$SIGN_ID" --timestamp)
  [[ -z "${SWARMHUB_SIGN_KEYCHAIN:-}" ]] || SIGN_ARGS+=(--keychain "$SWARMHUB_SIGN_KEYCHAIN")
  /usr/bin/codesign "${SIGN_ARGS[@]}" "$DMG_PATH"
  /usr/bin/codesign --verify --verbose=2 "$DMG_PATH"
fi

# 5. Notarize and staple the DMG when Apple notary credentials are provided.
NOTARY_ARGS=()
if [[ -n "${SWARMHUB_NOTARY_PROFILE:-}" ]]; then
  NOTARY_ARGS=(--keychain-profile "$SWARMHUB_NOTARY_PROFILE")
  [[ -z "${SWARMHUB_SIGN_KEYCHAIN:-}" ]] || NOTARY_ARGS+=(--keychain "$SWARMHUB_SIGN_KEYCHAIN")
elif [[ -n "${SWARMHUB_NOTARY_KEY:-}" ]]; then
  NOTARY_ARGS=(--key "$SWARMHUB_NOTARY_KEY" --key-id "${SWARMHUB_NOTARY_KEY_ID:?set SWARMHUB_NOTARY_KEY_ID}" --issuer "${SWARMHUB_NOTARY_ISSUER:?set SWARMHUB_NOTARY_ISSUER}")
fi
if (( ${#NOTARY_ARGS[@]} )); then
  /usr/bin/xcrun notarytool submit "$DMG_PATH" "${NOTARY_ARGS[@]}" --wait
  /usr/bin/xcrun stapler staple "$DMG_PATH"
  /usr/bin/xcrun stapler validate "$DMG_PATH"
  /usr/sbin/spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG_PATH"
fi

echo "$DMG_PATH"
