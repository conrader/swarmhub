#!/bin/zsh
# One release, on the Mac that holds the keys: a signed and notarized app with its appcast, and the workspace
# server's signed manifest. It builds and checks everything and uploads nothing; the last lines print the commands
# that publish it: the update files go to the fixed `updates` release, the DMG (and the Linux server program) to the
# versioned release people download from.
#
#   SWARMHUB_SIGN_IDENTITY='Developer ID Application: Your Name (TEAMID)' \
#   SWARMHUB_NOTARY_PROFILE='swarmhub-notary' ./scripts/release.sh v<version>
#
# Notarization can sign in with an App Store Connect API key instead of a Keychain profile:
#   SWARMHUB_NOTARY_KEY=<AuthKey file> SWARMHUB_NOTARY_KEY_ID=<id> SWARMHUB_NOTARY_ISSUER=<issuer id>
#
# Before: set CFBundleShortVersionString and raise CFBundleVersion in Resources/Info.plist, write
# docs/releases/v<version>.md, run python3 scripts/release_sync.py readme, commit, and (for a release with a new
# workspace server) fill dist/workspace: bring the output of scripts/package-workspace.sh from the Linux build
# machine, and run it here, with the same signing and notary settings, for the two macOS programs. docs/updates.md
# has every step.
set -euo pipefail
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"
die() { echo "ERROR: $*" >&2; exit 1; }
SECONDS=0
CHECKS_SECONDS=0 APP_SECONDS=0 APPCAST_SECONDS=0 MANIFEST_SECONDS=0
WORKSPACE_PID="" DMG_PID="" RELEASE_WORK=""
join_release_job() {
  local name="$1" pid="$2" result=0
  wait "$pid" || result=$?
  if (( result != 0 )); then
    echo "ERROR: $name failed (exit $result)." >&2
  fi
  return "$result"
}
finish_release() {
  local result=$?
  # Foreground failure must still drain and check every job before removing its staging files.
  if [[ -n "$WORKSPACE_PID" ]]; then join_release_job workspace "$WORKSPACE_PID" || result=1; fi
  if [[ -n "$DMG_PID" ]]; then join_release_job dmg "$DMG_PID" || result=1; fi
  printf 'timing: checks=%ss app=%ss appcast=%ss manifest=%ss' \
    "$CHECKS_SECONDS" "$APP_SECONDS" "$APPCAST_SECONDS" "$MANIFEST_SECONDS"
  if [[ -n "$RELEASE_WORK" ]]; then
    local stage
    for stage in workspace dmg; do
      if [[ -f "$RELEASE_WORK/$stage.seconds" ]]; then
        printf ' %s=%ss' "$stage" "$(<"$RELEASE_WORK/$stage.seconds")"
      fi
    done
    rm -rf "$RELEASE_WORK"
  fi
  printf ' total=%ss\n' "$SECONDS"
  return "$result"
}
stop_release_job() {
  local pid="$1" child
  local -a children
  children=(${(f)"$(pgrep -P "$pid" || true)"})
  for child in "${children[@]}"; do
    stop_release_job "$child"
  done
  kill -TERM "$pid" 2>/dev/null || true
}
interrupt_release() {
  trap '' INT TERM HUP
  local pid
  for pid in "$WORKSPACE_PID" "$DMG_PID"; do
    [[ -z "$pid" ]] || stop_release_job "$pid"
  done
  for pid in "$WORKSPACE_PID" "$DMG_PID"; do
    [[ -z "$pid" ]] || wait "$pid" 2>/dev/null || true
  done
  WORKSPACE_PID="" DMG_PID=""
  exit "$1"
}
trap finish_release EXIT
trap 'interrupt_release 130' INT
trap 'interrupt_release 143' TERM
trap 'interrupt_release 129' HUP

[[ $# == 1 && "$1" == v* ]] || die "usage: $0 v<version>"
TAG="$1"
REPO="conrader/swarmhub"
TAP_REPO="conrader/homebrew-swarmhub"
# Installed apps and servers read their update files from the fixed `updates` release (docs/updates.md).
FEED="https://github.com/$REPO/releases/download/updates"
UPDATES_TITLE="Update files"
UPDATES_NOTES="Files the SwarmHub app and servers download to update themselves. To install SwarmHub, use the newest release."
# Apps and servers from before the switch read the same files from the newest release instead. Up to and including
# this version, each release still carries appcast.xml and the workspace manifest (+ .sig) itself, so those installs
# find an update to a version that reads `updates`; the files may point into `updates` (old apps and servers accept
# any address under releases/download/). Once a release after LEGACY_FEED_LAST is the newest, installs that never
# updated past the switch see no update file and stay where they are until reinstalled from the DMG. To retire the
# transition, delete LEGACY_FEED_LAST and the lines marked LEGACY below (keep LEGACY_FEED until no release reads it
# as a fallback, then delete it too).
LEGACY_FEED="https://github.com/$REPO/releases/latest/download"
LEGACY_FEED_LAST="0.8.199"
PLIST="$ROOT_DIR/Resources/Info.plist"
VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$PLIST")"
BUILD="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$PLIST")"
PUBLIC_KEY="$(/usr/libexec/PlistBuddy -c 'Print :SUPublicEDKey' "$PLIST")"
NOTES="$ROOT_DIR/docs/releases/$TAG.md"
SIGNATURE_TOOL=(/usr/bin/xcrun swift "$ROOT_DIR/scripts/release-signature.swift")

# 1. Nothing is built until the release can be finished.
[[ "$TAG" == "v$VERSION" ]] || die "the tag is $TAG but Resources/Info.plist says version $VERSION."
[[ -s "$NOTES" ]] || die "write the release notes first: $NOTES (plain words; they show in the update window)."
python3 "$ROOT_DIR/scripts/release_sync.py" readme --check || die "README.md does not show this version."
[[ "${SWARMHUB_SIGN_IDENTITY:-}" == "Developer ID Application: "* ]] || die "set SWARMHUB_SIGN_IDENTITY to your Developer ID Application certificate's name (security find-identity -v -p codesigning)."
[[ -n "${SWARMHUB_NOTARY_PROFILE:-}" || ( -s "${SWARMHUB_NOTARY_KEY:-}" && -n "${SWARMHUB_NOTARY_KEY_ID:-}" && -n "${SWARMHUB_NOTARY_ISSUER:-}" ) ]] \
  || die "set SWARMHUB_NOTARY_PROFILE to the Keychain profile made with xcrun notarytool store-credentials, or SWARMHUB_NOTARY_KEY, SWARMHUB_NOTARY_KEY_ID and SWARMHUB_NOTARY_ISSUER to an App Store Connect API key file, its id and its issuer."
/usr/bin/security show-keychain-info "${SWARMHUB_SIGN_KEYCHAIN:-$HOME/Library/Keychains/login.keychain-db}" >/dev/null 2>&1 || die "the signing Keychain is inaccessible. Unlock the selected Keychain and rerun."
if [[ -n "$(git status --porcelain --untracked-files=normal)" && "${SWARMHUB_ALLOW_DIRTY:-}" != 1 ]]; then
  die "the working tree has uncommitted changes; a release is built from a commit."
fi
source "$ROOT_DIR/scripts/sparkle-tools.sh"
ensure_sparkle
if [[ -n "${SWARMHUB_UPDATE_KEY_FILE:-}" ]]; then
  KEY_ARGS=(--ed-key-file "$SWARMHUB_UPDATE_KEY_FILE")
  SIGNING_PUBLIC_KEY="$("${SIGNATURE_TOOL[@]}" public "$SWARMHUB_UPDATE_KEY_FILE")"
else
  KEY_ARGS=(--account "$SPARKLE_KEY_ACCOUNT")
  SIGNING_PUBLIC_KEY="$("$SPARKLE_DIR/bin/generate_keys" --account "$SPARKLE_KEY_ACCOUNT" -p)"
fi
[[ "$SIGNING_PUBLIC_KEY" == "$PUBLIC_KEY" ]] || die "the selected release key differs from the one trusted by installed apps."
# Sparkle offers an update only when its build number is higher than the installed one.
LEGACY="$(python3 "$ROOT_DIR/scripts/release_feed.py" legacy-feed "$VERSION" "$LEGACY_FEED_LAST")"
PUBLISHED="$(python3 "$ROOT_DIR/scripts/release_feed.py" previous-build "$FEED" "$LEGACY_FEED")"
if [[ -z "$PUBLISHED" ]]; then
  echo "No previous appcast (HTTP 404)."
elif [[ "$PUBLISHED" == "$BUILD" || "$(printf '%s\n%s\n' "$PUBLISHED" "$BUILD" | sort -V | tail -1)" != "$BUILD" ]]; then
  die "CFBundleVersion is $BUILD, and build $PUBLISHED is already published. Raise CFBundleVersion."
fi

CHECKS_SECONDS=$SECONDS
mkdir -p "$ROOT_DIR/.build"
RELEASE_WORK="$(mktemp -d "$ROOT_DIR/.build/release.XXXXXX")"
# A new workspace release can build its two macOS programs while Swift builds the app.
# The Cargo targets share one cache and run serially inside package-workspace.sh.
if [[ "${SWARMHUB_RELEASE_BUILD_WORKSPACE:-}" == 1 ]]; then
  (
    started=$SECONDS
    ./scripts/package-workspace.sh
    printf '%s\n' "$((SECONDS - started))" > "$RELEASE_WORK/workspace.seconds"
  ) &
  WORKSPACE_PID=$!
fi

# 2. Build the universal app, then sign, notarize and staple it before consuming its archive.
started=$SECONDS
ZIP="$(./scripts/package-release.sh | tee /dev/stderr | tail -1)"
APP_TEAM="$(/usr/bin/unzip -p "$ZIP" 'SwarmHub.app/Contents/Resources/SOURCE.txt' | sed -n 's/^signing_team=//p')"
[[ -n "$APP_TEAM" && "$APP_TEAM" != adhoc && "$APP_TEAM" != "not set" ]] || die "The packaged app has no Developer ID team."
APP_SECONDS=$((SECONDS - started))
DMG="${ZIP%.zip}.dmg"
# DMG packaging and notarization use their own staging and can overlap update verification.
(
  started=$SECONDS
  /usr/bin/ditto -x -k "$ZIP" "$RELEASE_WORK"
  "$ROOT_DIR/scripts/package-dmg.sh" "$RELEASE_WORK/SwarmHub.app" "$DMG"
  printf '%s\n' "$((SECONDS - started))" > "$RELEASE_WORK/dmg.seconds"
) &
DMG_PID=$!

# 3. The appcast: the archive's EdDSA signature and the release notes.
started=$SECONDS
./scripts/generate-appcast.sh "$TAG" "$ZIP"
APPCAST_SECONDS=$((SECONDS - started))

if [[ -n "$WORKSPACE_PID" ]]; then
  workspace_result=0
  join_release_job workspace "$WORKSPACE_PID" || workspace_result=$?
  WORKSPACE_PID=""
  (( workspace_result == 0 )) || exit "$workspace_result"
fi
started=$SECONDS
# 4. The workspace server: this release's programs, or the published manifest carried over unchanged.
MANIFEST="$ROOT_DIR/dist/workspace-manifest.json"
: > "$MANIFEST"; : > "$MANIFEST.sig"
FRAGMENTS=("$ROOT_DIR"/dist/workspace/*.asset.json(N))
PROGRAMS=()
LINUX_PROGRAM=""
if [[ ${#FRAGMENTS[@]} -gt 0 ]]; then
  WORKSPACE_NOTES="${SWARMHUB_WORKSPACE_NOTES:-}"
  [[ -n "$WORKSPACE_NOTES" ]] || die "set SWARMHUB_WORKSPACE_NOTES to one or two plain sentences on what the new workspace server changes; the app shows them beside Update."
  python3 "$ROOT_DIR/scripts/workspace-manifest.py" manifest --tag "$TAG" --notes "$WORKSPACE_NOTES" --released "$(date +%Y-%m-%d)" --out "$MANIFEST" "${FRAGMENTS[@]}"
  for FRAGMENT in "${FRAGMENTS[@]}"; do
    PROGRAM="${FRAGMENT%.asset.json}"
    [[ -s "$PROGRAM" ]] || die "$PROGRAM is missing beside its fragment."
    [[ "$(shasum -a 256 "$PROGRAM" | awk '{print $1}')" == "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["asset"]["sha256"])' "$FRAGMENT")" ]] || die "$PROGRAM is not the file its fragment describes. A program signed again after its fragment was written is another file: run scripts/package-workspace.sh again."
    TARGET="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["asset"]["target"])' "$FRAGMENT")"
    if [[ "$TARGET" == *-macos ]]; then
      # A macOS program is published as the app is: signed by the same Developer ID, with the hardened runtime.
      # An ad-hoc signature (a rehearsal, or a build without SWARMHUB_SIGN_IDENTITY) is never published; this
      # script has no rehearsal of its own, it starts only with a Developer ID.
      AGAIN="Build and sign it on this Mac: SWARMHUB_SIGN_IDENTITY='$SWARMHUB_SIGN_IDENTITY' ./scripts/package-workspace.sh"
      [[ "$(/usr/bin/lipo -archs "$PROGRAM" 2>/dev/null)" == "${${TARGET%-macos}/aarch64/arm64}" ]] || die "$PROGRAM is not a program for $TARGET alone."
      /usr/bin/codesign --verify --strict "$PROGRAM" 2>/dev/null || die "$PROGRAM has no valid code signature. $AGAIN"
      SIGNED="$(/usr/bin/codesign -dvv "$PROGRAM" 2>&1)"
      PROGRAM_TEAM="$(awk -F= '/^TeamIdentifier=/ {print $2}' <<< "$SIGNED")"
      [[ "$SIGNED" != *$'\nSignature=adhoc'* && -n "$PROGRAM_TEAM" && "$PROGRAM_TEAM" != "not set" ]] || die "$PROGRAM is only ad-hoc signed. $AGAIN"
      [[ "$SIGNED" == *$'\nAuthority=Developer ID Application: '* ]] || die "$PROGRAM is not signed with a Developer ID Application certificate. $AGAIN"
      [[ "$PROGRAM_TEAM" == "$APP_TEAM" ]] || die "$PROGRAM is signed by team $PROGRAM_TEAM and the app by team $APP_TEAM. $AGAIN"
      [[ "$SIGNED" =~ 'flags=0x[0-9a-f]+\([a-z,-]*runtime' ]] || die "$PROGRAM is signed without the hardened runtime. $AGAIN"
    fi
    [[ "$TARGET" != x86_64-linux ]] || LINUX_PROGRAM="$PROGRAM"
    PROGRAMS+=("$PROGRAM")
  done
  "$SPARKLE_DIR/bin/sign_update" "${KEY_ARGS[@]}" -p "$MANIFEST" > "$MANIFEST.sig"
else
  # From `updates`, or for the first release after the switch, from the newest release.
  python3 "$ROOT_DIR/scripts/release_feed.py" carry-workspace "$MANIFEST" "$FEED" "$LEGACY_FEED"
fi
# Which kinds of machine the manifest serves, new or carried over. A missing kind does not stop the release.
CARRIED=()
MISSING=()
if [[ -s "$MANIFEST" ]]; then
  "${SIGNATURE_TOOL[@]}" verify "$MANIFEST" "$(cat "$MANIFEST.sig")" "$PUBLIC_KEY"
  CARRIED=($(python3 -c 'import json,sys; print(" ".join(asset["target"] for asset in json.load(open(sys.argv[1]))["assets"]))' "$MANIFEST")) \
    || die "$MANIFEST does not list its programs."
  for WANTED in x86_64-linux aarch64-macos x86_64-macos; do
    (( ${CARRIED[(Ie)$WANTED]} )) || MISSING+=("$WANTED")
  done
fi

MANIFEST_SECONDS=$((SECONDS - started))
dmg_result=0
join_release_job dmg "$DMG_PID" || dmg_result=$?
DMG_PID=""
(( dmg_result == 0 )) || exit "$dmg_result"

# 5. What to upload. The update files go to `updates`, under version-named files (the zip and the programs), so
# --clobber replaces only appcast.xml and the manifest; older files stay for clients mid-download (docs/updates.md has
# the manual tidy-up). One `gh release upload` sends its files in parallel and deletes each old file just before its
# replacement, so the order is kept by separate commands: the files that are named (zip, programs) first, then the
# manifest and its signature, then the appcast that offers the zip. The manifest goes up carried over too: it is how
# the first release after the switch puts it into `updates`.
NAMED=("$ZIP")
[[ ! -s "$MANIFEST" ]] || NAMED+=("${PROGRAMS[@]}")
# The versioned release holds only what people download: the DMG, and the Linux server program when there is a new one.
ASSETS=("$DMG")
[[ -z "$LINUX_PROGRAM" ]] || ASSETS+=("$LINUX_PROGRAM")
echo
echo "Ready: $VERSION (build $BUILD), signed by team $APP_TEAM, notarized, appcast and signatures checked."
if [[ -s "$MANIFEST" ]]; then
  echo "The workspace manifest carries a program for: ${(j:, :)CARRIED:-no kind of machine}."
  for WANTED in "${MISSING[@]}"; do
    case "$WANTED" in
      x86_64-linux) echo "WARNING: it has no program for 64-bit Intel and AMD Linux ($WANTED). Servers of that kind will not be offered this update." ;;
      aarch64-macos) echo "WARNING: it has no program for Macs with Apple silicon ($WANTED). Servers of that kind will not be offered this update, and This Mac cannot be set up on that kind of Mac." ;;
      x86_64-macos) echo "WARNING: it has no program for Intel Macs ($WANTED). Servers of that kind will not be offered this update, and This Mac cannot be set up on that kind of Mac." ;;
    esac
  done
fi
upload() {  # the printed command that uploads files to one release
  local release="$1"; shift
  printf '  gh release upload %s --repo %s --clobber' "$release" "$REPO"
  printf ' \\\n    %q' "$@"
  echo
}
echo "Nothing was uploaded. To publish, push the commit and its tag, then run these commands one after another:"
echo
echo "  # 1. The fixed release for update files, if it does not exist yet (never the latest one)."
printf '  gh release view updates --repo %s >/dev/null 2>&1 || gh release create updates --repo %s --prerelease --latest=false --title %q --notes %q\n' "$REPO" "$REPO" "$UPDATES_TITLE" "$UPDATES_NOTES"
echo "  # 2. The update files: what the manifest and the appcast name, then the manifest, then the appcast."
upload updates "${NAMED[@]}"
[[ ! -s "$MANIFEST" ]] || upload updates "$MANIFEST" "$MANIFEST.sig"
upload updates "$ROOT_DIR/dist/appcast.xml"
echo "  # 3. The release people download from."
if [[ "$LEGACY" == yes ]]; then
  # LEGACY: installs from before the switch read appcast.xml and the manifest from the newest release (see
  # LEGACY_FEED_LAST). The release becomes the newest only once it has them, so those installs never find it without.
  printf '  gh release create %s --repo %s --latest=false --title %q --notes-file %q' "$TAG" "$REPO" "SwarmHub $VERSION" "$NOTES"
  printf ' \\\n    %q' "${ASSETS[@]}"
  echo
  [[ ! -s "$MANIFEST" ]] || upload "$TAG" "$MANIFEST" "$MANIFEST.sig"
  upload "$TAG" "$ROOT_DIR/dist/appcast.xml"
  printf '  gh release edit %s --repo %s --latest\n' "$TAG" "$REPO"
else
  printf '  gh release create %s --repo %s --latest --title %q --notes-file %q' "$TAG" "$REPO" "SwarmHub $VERSION" "$NOTES"
  printf ' \\\n    %q' "${ASSETS[@]}"
  echo
fi
echo "  # 4. Homebrew, once the release above is public: brew installs the version its cask names."
printf '  TAP="$(mktemp -d)" && gh repo clone %q "$TAP" && python3 scripts/release_sync.py cask %q --cask "$TAP/Casks/swarmhub.rb" && git -C "$TAP" commit -am %q && git -C "$TAP" push\n' \
  "$TAP_REPO" "$DMG" "swarmhub $VERSION"
if [[ -s "$MANIFEST" ]]; then
  echo "After publishing, verify both updates from the release checkout:"
  echo "  python3 scripts/verify-published-update.py /Applications/SwarmHub.app/Contents/Info.plist --workspace-manifest dist/workspace-manifest.json"
fi
