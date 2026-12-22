#!/bin/zsh
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
XCODE_DIR="${DEVELOPER_DIR:-$(/usr/bin/xcode-select -p 2>/dev/null || true)}"
if [[ ! -x "$XCODE_DIR/Toolchains/XcodeDefault.xctoolchain/usr/bin/swiftc" ]]; then
  XCODE_DIR="/Applications/Xcode-16.2.0.app/Contents/Developer"
  [[ -d "$XCODE_DIR" ]] || XCODE_DIR="/Applications/Xcode.app/Contents/Developer"
fi
TOOLCHAIN="$XCODE_DIR/Toolchains/XcodeDefault.xctoolchain"
SDK="$XCODE_DIR/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"
cd "$ROOT_DIR"
source "$ROOT_DIR/scripts/build-cache.sh"
init_build_cache
report_build_cache
source "$ROOT_DIR/scripts/sparkle-tools.sh"
SCRATCH_FLAGS=()
[[ -z "$SWARMHUB_SWIFT_SCRATCH" ]] || SCRATCH_FLAGS=(--scratch-path "$SWARMHUB_SWIFT_SCRATCH")
BUILD_CONFIGURATION="${SWARMHUB_BUILD_CONFIGURATION:-debug}"
if [[ "$BUILD_CONFIGURATION" != debug && "$BUILD_CONFIGURATION" != release ]]; then
  echo "ERROR: SWARMHUB_BUILD_CONFIGURATION must be debug or release." >&2
  exit 1
fi

TARGETS=("$(uname -m)")
ARCH_FLAGS=()
if [[ "${SWARMHUB_BUILD_UNIVERSAL:-}" == 1 ]]; then
  TARGETS=(arm64 x86_64)
  ARCH_FLAGS=(--arch arm64 --arch x86_64)
fi

# SWARMHUB_FORCE_SWIFTC=1 (or the older TORVLI_FORCE_SWIFTC=1) takes the swiftc fallback even when xcrun works, so both paths can be checked.
if [[ "${SWARMHUB_FORCE_SWIFTC:-${TORVLI_FORCE_SWIFTC:-}}" != "1" ]] && /usr/bin/xcrun --sdk macosx --show-sdk-path >/dev/null 2>&1; then
  swift build "${SCRATCH_FLAGS[@]}" "${ARCH_FLAGS[@]}" --configuration "$BUILD_CONFIGURATION"
  BUILD_DIR="$(swift build "${SCRATCH_FLAGS[@]}" "${ARCH_FLAGS[@]}" --configuration "$BUILD_CONFIGURATION" --show-bin-path)"
  ensure_sparkle
else
  echo "Using the swiftc fallback ($XCODE_DIR)."
  ensure_sparkle
  BUILD_DIR="$ROOT_DIR/.build/$BUILD_CONFIGURATION"
  OPTIMIZATION=()
  APP_DEFINES=()
  [[ "$BUILD_CONFIGURATION" != debug ]] || APP_DEFINES=(-D DEBUG)
  [[ "$BUILD_CONFIGURATION" != release ]] || OPTIMIZATION=(-O)
  BINARIES=()
  for TARGET in "${TARGETS[@]}"; do
    KIT_DIR="$ROOT_DIR/.build/swiftc-kit/$TARGET/$BUILD_CONFIGURATION"
    mkdir -p "$BUILD_DIR" "$KIT_DIR" /tmp/agentapp-module-cache
    # The vendored BotAvatarsKit is its own Swift 5 module; the app stays Swift 6.
    "$TOOLCHAIN/usr/bin/swiftc" \
      -swift-version 5 -target "$TARGET-apple-macosx14.0" -sdk "$SDK" -parse-as-library "${OPTIMIZATION[@]}" \
      -module-cache-path /tmp/agentapp-module-cache -module-name BotAvatarsKit \
      -emit-module -emit-module-path "$KIT_DIR/BotAvatarsKit.swiftmodule" \
      -emit-library -static -o "$KIT_DIR/libBotAvatarsKit.a" \
      $(find Vendor/BotAvatarsKit/Sources/BotAvatarsKit -name '*.swift' -print)
    "$TOOLCHAIN/usr/bin/swiftc" \
      -swift-version 6 -target "$TARGET-apple-macosx14.0" -sdk "$SDK" "${OPTIMIZATION[@]}" "${APP_DEFINES[@]}" \
      -module-cache-path /tmp/agentapp-module-cache -module-name AgentApp \
      -I "$KIT_DIR" -L "$KIT_DIR" -lBotAvatarsKit \
      -lsqlite3 \
      -F "${SPARKLE_FRAMEWORK:h}" -framework Sparkle \
      -Xlinker -rpath -Xlinker '@executable_path/../Frameworks' \
      -Xlinker -rpath -Xlinker '@executable_path' \
      -o "$KIT_DIR/AgentApp" $(find Sources/AgentApp -name '*.swift' -print)
    BINARIES+=("$KIT_DIR/AgentApp")
  done
  if (( ${#BINARIES[@]} == 1 )); then
    cp "${BINARIES[1]}" "$BUILD_DIR/AgentApp"
  else
    /usr/bin/lipo -create "${BINARIES[@]}" -output "$BUILD_DIR/AgentApp"
  fi
  mkdir -p "$BUILD_DIR/AgentApp.resources"
  rm -rf "$BUILD_DIR/AgentApp.resources/Avatars"
  rm -rf "$BUILD_DIR/AgentApp.resources/releases"
  cp -R docs/releases "$BUILD_DIR/AgentApp.resources/releases"
  cp -R Resources/Avatars "$BUILD_DIR/AgentApp.resources/Avatars"
  rm -rf "$BUILD_DIR/AgentApp.resources/Samples"
  cp Resources/OperationalApprovals.txt "$BUILD_DIR/AgentApp.resources/"
  cp -R Resources/Samples "$BUILD_DIR/AgentApp.resources/Samples"
  rm -rf "$BUILD_DIR/AgentApp.resources/BrowserBox"
  cp -R Resources/BrowserBox "$BUILD_DIR/AgentApp.resources/BrowserBox"
  rm -rf "$BUILD_DIR/AgentApp.resources/ChromeExtension"
  cp -R Resources/ChromeExtension "$BUILD_DIR/AgentApp.resources/ChromeExtension"
  rm -rf "$BUILD_DIR/AgentApp.resources/ThemeIcons"
  cp -R Resources/AppIcon/ThemeIcons "$BUILD_DIR/AgentApp.resources/ThemeIcons"
  cp Resources/AppIcon/SwarmHub-dark.icns "$BUILD_DIR/AgentApp.resources/AppIcon-dark.icns"
  rm -rf "$BUILD_DIR/AgentApp.resources"/*.lproj "$BUILD_DIR/AgentApp.resources/SwarmHubCoreL10n"
  for LPROJ in Resources/Localization/*.lproj; do
    cp -R "$LPROJ" "$BUILD_DIR/AgentApp.resources/"
  done
  mkdir -p "$BUILD_DIR/AgentApp.resources/SwarmHubCoreL10n"
  for LPROJ in Packages/SwarmHubCore/Sources/SwarmHubCore/Resources/*.lproj; do
    cp -R "$LPROJ" "$BUILD_DIR/AgentApp.resources/SwarmHubCoreL10n/"
  done
fi
# Bare executable launches need the dynamic framework beside the binary too.
if [[ "$SPARKLE_FRAMEWORK" != "$BUILD_DIR/Sparkle.framework" ]]; then
  rm -rf "$BUILD_DIR/Sparkle.framework"
  /usr/bin/ditto "$SPARKLE_FRAMEWORK" "$BUILD_DIR/Sparkle.framework"
fi
mkdir -p "$ROOT_DIR/.build"
printf '%s\n' "$BUILD_DIR" > "$ROOT_DIR/.build/agentapp-bin-path"
