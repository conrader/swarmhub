#!/bin/bash
# Build, sign, notarize, and verify macOS 14+ Browser Box runtime artifacts:
#   - colima-Darwin-arm64
#   - colima-Darwin-x86_64
#   - lima-2.3.2-Darwin-arm64.tar.gz
#   - lima-2.3.2-Darwin-x86_64.tar.gz
#
# Reuses the same signing and notarization environment variables as
# scripts/package-release.sh and scripts/package-workspace.sh:
#   SWARMHUB_SIGN_IDENTITY   Developer ID Application identity (or "-" for ad-hoc rehearsal)
#   SWARMHUB_SIGN_KEYCHAIN   Optional Keychain path (e.g. $HOME/Library/Keychains/signing.keychain-db)
#   SWARMHUB_NOTARY_PROFILE  Keychain profile for xcrun notarytool, OR:
#   SWARMHUB_NOTARY_KEY      Path to App Store Connect API .p8 key
#   SWARMHUB_NOTARY_KEY_ID   App Store Connect API Key ID
#   SWARMHUB_NOTARY_ISSUER   App Store Connect API Issuer UUID
#
# Optional overrides:
#   --output-dir <dir>       Destination directory for the 4 artifacts (default: ./dist/browser-box-runtime)
#   --work-dir <dir>         Temporary build directory (default: mktemp -d /tmp/swarmhub-browser-box-runtime.XXXXXX)
#   --keep-work-dir          Do not delete the work directory on exit (for debugging)
#   --skip-notarize          Explicitly skip Apple notarization (rehearsal/dev builds only)
#   SWARMHUB_GO_BIN          Path to a preinstalled Go >= 1.26.8 binary (otherwise downloads pinned go1.26.12)
set -euo pipefail

COLIMA_REPO="https://github.com/abiosoft/colima.git"
COLIMA_TAG="v0.10.3"
COLIMA_COMMIT="00f6c297e92a82c04a4ab507db0a61435650d7e8"

LIMA_REPO="https://github.com/lima-vm/lima.git"
LIMA_TAG="v2.3.2"
LIMA_VERSION="2.3.2"
LIMA_COMMIT="a094b82c023736d0a1f19016c8c0220e8f0e2843"

PINNED_GO_VERSION="go1.26.12"
PINNED_GO_SHA256_ARM64="8b4ad658d0e26c675a8ea1577dd19720e0abaa71d1b74745fb780e271889674d"
PINNED_GO_SHA256_AMD64="2fe7122cfcb50fd1e41e804402900c9ff142bd00aa9e4ffaa0de4f0340b0b5e6"

TARGET_MACOS="14.0"
TARGET_MACOS_MAJOR=14
SIGN_ID_PREFIX="com.konrad.agentapp.browser-box"

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${SWARMHUB_RUNTIME_OUT_DIR:-$ROOT_DIR/dist/browser-box-runtime}"
WORK_DIR="${SWARMHUB_RUNTIME_WORK_DIR:-}"
KEEP_WORK_DIR=0
SKIP_NOTARIZE=0
CREATED_WORK_DIR=0

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

log() {
  printf '==> %s\n' "$*"
}

usage() {
  cat <<EOF
Usage: $0 [--output-dir <dir>] [--work-dir <dir>] [--keep-work-dir] [--skip-notarize]

Builds macOS ${TARGET_MACOS}+ Colima (${COLIMA_TAG}) and Lima (${LIMA_TAG})
Browser Box runtime artifacts for Darwin arm64 and x86_64, signs all Mach-O
binaries with hardened runtime + timestamp, notarizes them with Apple, and
verifies LC_BUILD_VERSION minos, codesign, entitlements, and tarball layout.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --output-dir)
      [[ $# -ge 2 ]] || die "--output-dir requires an argument"
      OUT_DIR="$2"
      shift 2
      ;;
    --work-dir)
      [[ $# -ge 2 ]] || die "--work-dir requires an argument"
      WORK_DIR="$2"
      shift 2
      ;;
    --keep-work-dir)
      KEEP_WORK_DIR=1
      shift
      ;;
    --skip-notarize)
      SKIP_NOTARIZE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1"
      ;;
  esac
done

[[ "$(uname -s)" == "Darwin" ]] || die "this script must run on macOS."

HOST_ARCH="$(uname -m)"
case "$HOST_ARCH" in
  arm64|x86_64) ;;
  *) die "unsupported macOS architecture: $HOST_ARCH" ;;
esac

for cmd in git make clang xcrun otool lipo codesign file tar gzip gunzip shasum python3 curl zip; do
  command -v "$cmd" >/dev/null 2>&1 || die "required tool not found in PATH: $cmd"
done

if [[ -z "$WORK_DIR" ]]; then
  WORK_DIR="$(mktemp -d /tmp/swarmhub-browser-box-runtime.XXXXXX)"
  CREATED_WORK_DIR=1
else
  mkdir -p "$WORK_DIR"
fi

cleanup() {
  if [[ "$KEEP_WORK_DIR" == 0 && "$CREATED_WORK_DIR" == 1 && -n "$WORK_DIR" && -d "$WORK_DIR" ]]; then
    chmod -R u+w "$WORK_DIR/gomodcache" 2>/dev/null || true
    rm -rf "$WORK_DIR"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$OUT_DIR" "$WORK_DIR/src" "$WORK_DIR/stage" "$WORK_DIR/verify" \
  "$WORK_DIR/gopath" "$WORK_DIR/gomodcache" "$WORK_DIR/gocache" "$WORK_DIR/gotmp" "$WORK_DIR/notary"

# Resolve signing identity & keychain.
SIGN_ID="${SWARMHUB_SIGN_IDENTITY:-}"
if [[ -z "$SIGN_ID" ]]; then
  if [[ -n "${SWARMHUB_SIGN_KEYCHAIN:-}" ]]; then
    SIGN_ID="$(/usr/bin/security find-identity -v -p codesigning "$SWARMHUB_SIGN_KEYCHAIN" | awk -F'"' '/"Developer ID Application: / {print $2; exit}')"
  else
    SIGN_ID="$(/usr/bin/security find-identity -v -p codesigning | awk -F'"' '/"Developer ID Application: / {print $2; exit}')"
  fi
fi
[[ -n "$SIGN_ID" ]] || die "no signing identity found. Set SWARMHUB_SIGN_IDENTITY (or '-' for ad-hoc rehearsal)."

SIGN_KEYCHAIN="${SWARMHUB_SIGN_KEYCHAIN:-}"
if [[ "$SIGN_ID" != "-" ]]; then
  KEYCHAIN_TO_CHECK="${SIGN_KEYCHAIN:-$HOME/Library/Keychains/login.keychain-db}"
  /usr/bin/security show-keychain-info "$KEYCHAIN_TO_CHECK" >/dev/null 2>&1 || \
    die "signing Keychain $KEYCHAIN_TO_CHECK is inaccessible or locked. Unlock it first."
fi

NOTARY_ARGS=()
if [[ -n "${SWARMHUB_NOTARY_PROFILE:-}" ]]; then
  NOTARY_ARGS=(--keychain-profile "$SWARMHUB_NOTARY_PROFILE")
  [[ -z "$SIGN_KEYCHAIN" ]] || NOTARY_ARGS+=(--keychain "$SIGN_KEYCHAIN")
elif [[ -n "${SWARMHUB_NOTARY_KEY:-}" ]]; then
  [[ -s "$SWARMHUB_NOTARY_KEY" ]] || die "SWARMHUB_NOTARY_KEY does not exist or is empty: $SWARMHUB_NOTARY_KEY"
  NOTARY_ARGS=(
    --key "$SWARMHUB_NOTARY_KEY"
    --key-id "${SWARMHUB_NOTARY_KEY_ID:?set SWARMHUB_NOTARY_KEY_ID}"
    --issuer "${SWARMHUB_NOTARY_ISSUER:?set SWARMHUB_NOTARY_ISSUER}"
  )
fi

if [[ "$SIGN_ID" == "-" && ${#NOTARY_ARGS[@]} -gt 0 ]]; then
  die "cannot notarize ad-hoc signed binaries (SWARMHUB_SIGN_IDENTITY='-')."
fi

if [[ "$SKIP_NOTARIZE" == 0 && ${#NOTARY_ARGS[@]} -eq 0 ]]; then
  die "notarization credentials are required (set SWARMHUB_NOTARY_PROFILE or SWARMHUB_NOTARY_KEY/KEY_ID/ISSUER, or pass --skip-notarize for a local rehearsal)."
fi

# Ensure pinned/compatible Go toolchain.
ensure_go() {
  local candidate="${SWARMHUB_GO_BIN:-}"
  if [[ -n "$candidate" ]]; then
    [[ -x "$candidate" ]] || die "SWARMHUB_GO_BIN is not executable: $candidate"
    GO_BIN="$candidate"
  else
    local go_arch go_sha go_tgz go_dir
    case "$HOST_ARCH" in
      arm64)
        go_arch="arm64"
        go_sha="$PINNED_GO_SHA256_ARM64"
        ;;
      x86_64)
        go_arch="amd64"
        go_sha="$PINNED_GO_SHA256_AMD64"
        ;;
    esac
    go_dir="$WORK_DIR/toolchain/$PINNED_GO_VERSION"
    GO_BIN="$go_dir/go/bin/go"
    if [[ ! -x "$GO_BIN" ]]; then
      go_tgz="$WORK_DIR/toolchain/${PINNED_GO_VERSION}.darwin-${go_arch}.tar.gz"
      mkdir -p "$go_dir"
      log "Downloading pinned Go toolchain ${PINNED_GO_VERSION} (darwin-${go_arch})"
      curl -fsSL -o "$go_tgz" "https://go.dev/dl/${PINNED_GO_VERSION}.darwin-${go_arch}.tar.gz"
      local actual_sha
      actual_sha="$(shasum -a 256 "$go_tgz" | awk '{print $1}')"
      [[ "$actual_sha" == "$go_sha" ]] || die "Go toolchain SHA-256 mismatch: expected $go_sha, got $actual_sha"
      tar -xzf "$go_tgz" -C "$go_dir"
      rm -f "$go_tgz"
    fi
  fi

  local ver_str
  ver_str="$("$GO_BIN" version)"
  log "Using Go toolchain: $ver_str ($GO_BIN)"
  python3 - "$ver_str" <<'PY'
import re, sys
m = re.search(r"go(\d+)\.(\d+)(?:\.(\d+))?", sys.argv[1])
if not m:
    sys.exit(f"ERROR: could not parse Go version from: {sys.argv[1]}")
ver = (int(m.group(1)), int(m.group(2)), int(m.group(3) or 0))
if ver < (1, 26, 8):
    sys.exit(f"ERROR: Lima v2.3.2 requires Go >= 1.26.8, found {ver}")
PY
}

ensure_go
export PATH="$(dirname "$GO_BIN"):$PATH"
export GOTOOLCHAIN=local
export GOPATH="$WORK_DIR/gopath"
export GOMODCACHE="$WORK_DIR/gomodcache"
export GOCACHE="$WORK_DIR/gocache"
export GOTMPDIR="$WORK_DIR/gotmp"
export MACOSX_DEPLOYMENT_TARGET="$TARGET_MACOS"
export CGO_CFLAGS="-mmacosx-version-min=${TARGET_MACOS}"
export CGO_CXXFLAGS="-mmacosx-version-min=${TARGET_MACOS}"
export CGO_LDFLAGS="-mmacosx-version-min=${TARGET_MACOS}"
export COPYFILE_DISABLE=1

log "macOS host: $(sw_vers -productVersion) ($(sw_vers -buildVersion)) $HOST_ARCH"
log "macOS SDK: $(xcrun --show-sdk-version) ($(xcrun --show-sdk-path))"
log "Signing identity: $SIGN_ID"

clone_pinned() {
  local name="$1" repo="$2" tag="$3" expected_commit="$4" dest="$5"
  if [[ ! -d "$dest/.git" ]]; then
    log "Cloning $name $tag"
    git clone --depth 1 --branch "$tag" "$repo" "$dest"
  fi
  local actual_commit
  actual_commit="$(git -C "$dest" rev-parse HEAD)"
  [[ "$actual_commit" == "$expected_commit" ]] || \
    die "$name $tag commit mismatch: expected $expected_commit, got $actual_commit"
  log "Verified $name $tag at $actual_commit"
}

clone_pinned "colima" "$COLIMA_REPO" "$COLIMA_TAG" "$COLIMA_COMMIT" "$WORK_DIR/src/colima"
clone_pinned "lima" "$LIMA_REPO" "$LIMA_TAG" "$LIMA_COMMIT" "$WORK_DIR/src/lima"

sign_macho() {
  local bin="$1" identifier="$2" entitlements="${3:-}"
  local args=(--force --identifier "$identifier" --sign "$SIGN_ID")
  if [[ "$SIGN_ID" != "-" ]]; then
    args+=(--options runtime --timestamp)
    [[ -z "$SIGN_KEYCHAIN" ]] || args+=(--keychain "$SIGN_KEYCHAIN")
  fi
  if [[ -n "$entitlements" ]]; then
    args+=(--entitlements "$entitlements")
  fi
  /usr/bin/codesign "${args[@]}" "$bin"
  /usr/bin/codesign --verify --deep --strict "$bin"
}

verify_macho() {
  local bin="$1" expected_arch="$2" expect_vz_entitlements="${3:-0}" label="${4:-$1}"
  local actual_arch
  actual_arch="$(/usr/bin/lipo -archs "$bin")"
  [[ "$actual_arch" == "$expected_arch" ]] || \
    die "$label: expected arch '$expected_arch', got '$actual_arch'"

  local otool_out
  otool_out="$(/usr/bin/otool -l "$bin")"
  python3 - "$label" "$expected_arch" "$TARGET_MACOS_MAJOR" "$otool_out" <<'PY'
import re, sys
label, arch, max_major, text = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
# Extract LC_BUILD_VERSION minos/sdk (and legacy LC_VERSION_MIN_MACOSX if present).
entries = []
lines = text.splitlines()
for i, line in enumerate(lines):
    if "cmd LC_BUILD_VERSION" in line:
        block = "\n".join(lines[i:i+8])
        m = re.search(r"\bminos\s+(\d+)\.(\d+)(?:\.(\d+))?", block)
        if not m:
            sys.exit(f"ERROR: {label}: LC_BUILD_VERSION found without minos")
        s = re.search(r"\bsdk\s+(\d+\.\d+(?:\.\d+)?)", block)
        sdk = s.group(1) if s else "unknown"
        entries.append((int(m.group(1)), int(m.group(2)), m.group(0).split()[1], sdk))
    elif "cmd LC_VERSION_MIN_MACOSX" in line:
        block = "\n".join(lines[i:i+6])
        m = re.search(r"\bversion\s+(\d+)\.(\d+)(?:\.(\d+))?", block)
        if m:
            s = re.search(r"\bsdk\s+(\d+\.\d+(?:\.\d+)?)", block)
            sdk = s.group(1) if s else "unknown"
            entries.append((int(m.group(1)), int(m.group(2)), m.group(0).split()[1], sdk))
if not entries:
    sys.exit(f"ERROR: {label}: no LC_BUILD_VERSION/LC_VERSION_MIN_MACOSX found")
for major, minor, raw, _sdk in entries:
    if (major, minor) > (max_major, 0):
        sys.exit(f"ERROR: {label}: minos {raw} exceeds target {max_major}.0")
summary = ", ".join(f"minos={e[2]} sdk={e[3]}" for e in entries)
print(f"  [ok] {label}: arch={arch} {summary}")
PY

  /usr/bin/codesign --verify --deep --strict "$bin"
  if [[ "$SIGN_ID" != "-" ]]; then
    local cs_info
    cs_info="$(/usr/bin/codesign -dv --verbose=2 "$bin" 2>&1)"
    printf '%s\n' "$cs_info" | grep -Eq '^CodeDirectory .*flags=0x[0-9a-f]+\([a-z,-]*runtime' || \
      die "$label: missing hardened runtime flag"
    printf '%s\n' "$cs_info" | grep -Eq '^Timestamp=' || \
      die "$label: missing secure timestamp"
    printf '%s\n' "$cs_info" | grep -Eq '^TeamIdentifier=[A-Z0-9]{10}$' || \
      die "$label: missing TeamIdentifier"
  fi

  if [[ "$expect_vz_entitlements" == 1 ]]; then
    local ent_xml
    ent_xml="$(/usr/bin/codesign -d --entitlements - --xml "$bin" 2>&1)"
    for key in \
      com.apple.security.virtualization \
      com.apple.security.network.client \
      com.apple.security.network.server; do
      printf '%s\n' "$ent_xml" | grep -q "<key>${key}</key>" || \
        die "$label: missing required entitlement ${key}"
    done
    printf '  [ok] %s: entitlements verified (virtualization, network.client, network.server)\n' "$label"
  fi
}

notarize_files() {
  local label="$1"
  shift
  if [[ "$SKIP_NOTARIZE" == 1 ]]; then
    log "Skipping notarization for $label (--skip-notarize)"
    return 0
  fi

  local zip_path="$WORK_DIR/notary/${label}.zip"
  local answer_path="$WORK_DIR/notary/${label}.notary.json"
  rm -f "$zip_path" "$answer_path"
  /usr/bin/zip -q -j "$zip_path" "$@"
  log "Submitting $label to Apple notary service..."
  /usr/bin/xcrun notarytool submit "$zip_path" "${NOTARY_ARGS[@]}" --wait --output-format json > "$answer_path" || {
    cat "$answer_path" >&2
    die "notarytool failed for $label"
  }
  local sub_id
  sub_id="$(python3 - "$label" "$answer_path" <<'PY'
import json, sys
label, path = sys.argv[1], sys.argv[2]
data = json.load(open(path))
status = data.get("status")
sub_id = data.get("id", "<unknown>")
if status != "Accepted":
    sys.exit(f"ERROR: Apple notarization for {label} returned status={status!r} (id={sub_id}). Inspect with: xcrun notarytool log {sub_id} ...")
print(sub_id)
PY
)"
  log "Notarized $label: Accepted (Submission ID: $sub_id)"
  NOTARY_RESULTS+=("${label}|${sub_id}|Accepted")
  rm -f "$zip_path"
}

NOTARY_RESULTS=()

# -----------------------------------------------------------------------------
# 1. Build, sign, verify, and notarize Colima v0.10.3 (arm64 + x86_64)
# -----------------------------------------------------------------------------
build_colima() {
  local arch="$1" goarch="$2"
  local out_bin="$OUT_DIR/colima-Darwin-${arch}"
  local tmp_bin="$WORK_DIR/stage/colima-Darwin-${arch}"
  rm -f "$tmp_bin" "$out_bin"

  log "Building colima ${COLIMA_TAG} for Darwin-${arch} (GOARCH=${goarch}, minos ${TARGET_MACOS})"
  (
    cd "$WORK_DIR/src/colima"
    CGO_ENABLED=1 \
    GOOS=darwin \
    GOARCH="$goarch" \
    CC=clang \
    MACOSX_DEPLOYMENT_TARGET="$TARGET_MACOS" \
    CGO_CFLAGS="-mmacosx-version-min=${TARGET_MACOS}" \
    CGO_CXXFLAGS="-mmacosx-version-min=${TARGET_MACOS}" \
    CGO_LDFLAGS="-mmacosx-version-min=${TARGET_MACOS}" \
    "$GO_BIN" build -trimpath \
      -ldflags="-s -w -X github.com/abiosoft/colima/config.appVersion=${COLIMA_TAG} -X github.com/abiosoft/colima/config.revision=${COLIMA_COMMIT}" \
      -o "$tmp_bin" ./cmd/colima
  )
  chmod 755 "$tmp_bin"
  sign_macho "$tmp_bin" "${SIGN_ID_PREFIX}.colima"
  verify_macho "$tmp_bin" "$arch" 0 "colima-Darwin-${arch}"
  notarize_files "colima-Darwin-${arch}" "$tmp_bin"
  # Copy into a fresh file in OUT_DIR so macOS code-signing cache sees a clean inode.
  cp "$tmp_bin" "$out_bin"
  chmod 755 "$out_bin"
}

build_colima arm64 arm64
build_colima x86_64 amd64

# -----------------------------------------------------------------------------
# 2. Build, sign, verify, notarize, and package Lima v2.3.2 (arm64 + x86_64)
# -----------------------------------------------------------------------------
build_lima() {
  local arch="$1" goarch="$2"
  local artifact_name="lima-${LIMA_VERSION}-Darwin-${arch}.tar.gz"
  local out_tar="$OUT_DIR/${artifact_name}"
  local lima_src="$WORK_DIR/src/lima"
  local ent_plist="$lima_src/vz.entitlements"
  [[ -s "$ent_plist" ]] || die "missing $ent_plist"

  log "Building lima ${LIMA_TAG} for Darwin-${arch} (GOARCH=${goarch}, minos ${TARGET_MACOS})"
  (
    cd "$lima_src"
    rm -rf _output _artifacts
    CGO_ENABLED=1 \
    GOOS=darwin \
    GOARCH="$goarch" \
    CC=clang \
    GO="$GO_BIN" \
    MACOSX_DEPLOYMENT_TARGET="$TARGET_MACOS" \
    CGO_CFLAGS="-mmacosx-version-min=${TARGET_MACOS}" \
    CGO_CXXFLAGS="-mmacosx-version-min=${TARGET_MACOS}" \
    CGO_LDFLAGS="-mmacosx-version-min=${TARGET_MACOS}" \
    make VERSION="$LIMA_TAG" GOOS=darwin GOARCH="$goarch" CC=clang GO="$GO_BIN" \
      "_artifacts/${artifact_name}"
  )

  # Collect every Mach-O binary in _output/ (including gzipped Darwin guestagent),
  # sign each with hardened runtime + timestamp (and vz.entitlements on bin/limactl),
  # verify LC_BUILD_VERSION minos <= 14.0 and codesign, then submit all of them
  # for notarization before creating the final tarball.
  local notary_stage="$WORK_DIR/stage/lima-${arch}-notary"
  rm -rf "$notary_stage"
  mkdir -p "$notary_stage"
  local macho_to_notarize=()

  while IFS= read -r -d '' f; do
    local rel="${f#"$lima_src/_output/"}"
    if [[ "$rel" == share/lima/lima-guestagent.Darwin-*.gz ]]; then
      local uncompressed="${f%.gz}"
      gunzip -f "$f"
      chmod 755 "$uncompressed"
      local base="$(basename "$uncompressed")"
      sign_macho "$uncompressed" "${SIGN_ID_PREFIX}.${base}"
      verify_macho "$uncompressed" "$arch" 0 "${artifact_name}:${rel%.gz}"
      cp "$uncompressed" "$notary_stage/$base"
      macho_to_notarize+=("$notary_stage/$base")
      chmod 644 "$uncompressed"
      gzip -n "$uncompressed"
    elif file -b "$f" | grep -q "Mach-O"; then
      local base="$(basename "$f")"
      if [[ "$rel" == "bin/limactl" ]]; then
        sign_macho "$f" "${SIGN_ID_PREFIX}.limactl" "$ent_plist"
        verify_macho "$f" "$arch" 1 "${artifact_name}:${rel}"
      else
        sign_macho "$f" "${SIGN_ID_PREFIX}.${base}"
        verify_macho "$f" "$arch" 0 "${artifact_name}:${rel}"
      fi
      cp "$f" "$notary_stage/$base"
      macho_to_notarize+=("$notary_stage/$base")
    fi
  done < <(find "$lima_src/_output" -type f -print0 | sort -z)

  [[ ${#macho_to_notarize[@]} -gt 0 ]] || die "no Mach-O binaries found in lima _output for $arch"
  notarize_files "lima-${LIMA_VERSION}-Darwin-${arch}" "${macho_to_notarize[@]}"

  rm -f "$out_tar"
  # Match upstream ./ layout and suppress macOS xattrs / AppleDouble files.
  COPYFILE_DISABLE=1 /usr/bin/tar -C "$lima_src/_output" --no-xattrs -czf "$out_tar" ./
  log "Packaged $out_tar"
}

build_lima arm64 arm64
build_lima x86_64 amd64

# -----------------------------------------------------------------------------
# 3. End-to-end verification of the 4 final artifacts in OUT_DIR
# -----------------------------------------------------------------------------
log "Running final verification on all 4 artifacts in $OUT_DIR"

verify_macho "$OUT_DIR/colima-Darwin-arm64" arm64 0 "FINAL colima-Darwin-arm64"
verify_macho "$OUT_DIR/colima-Darwin-x86_64" x86_64 0 "FINAL colima-Darwin-x86_64"

verify_lima_tarball() {
  local arch="$1"
  local linux_arch="$2"
  local tar_path="$OUT_DIR/lima-${LIMA_VERSION}-Darwin-${arch}.tar.gz"
  local vdir="$WORK_DIR/verify/lima-${arch}"
  rm -rf "$vdir"
  mkdir -p "$vdir"

  # Reject AppleDouble metadata files.
  if tar -tzf "$tar_path" | grep -E '(^|/)\._'; then
    die "$tar_path contains AppleDouble (._*) entries"
  fi

  tar -xzf "$tar_path" -C "$vdir"

  # Check required files expected by HerdrWorkspace/src/browser_box/own_docker.rs.
  for req in \
    "bin/limactl" \
    "bin/lima" \
    "share/lima/lima-guestagent.Linux-${linux_arch}.gz" \
    "share/lima/templates/default.yaml" \
    "share/doc/lima/LICENSE"; do
    [[ -f "$vdir/$req" && ! -L "$vdir/$req" ]] || \
      die "$tar_path: required regular file missing or is symlink: $req"
  done

  # own_docker.rs rejects symlinks anywhere under share/lima.
  local share_symlinks
  share_symlinks="$(find "$vdir/share/lima" -type l)"
  if [[ -n "$share_symlinks" ]]; then
    die "$tar_path: share/lima contains symlinks (rejected by own_docker.rs): $share_symlinks"
  fi

  # Verify Linux guestagent is an ELF binary.
  local ga_tmp="$WORK_DIR/verify/ga-linux-${arch}"
  gunzip -c "$vdir/share/lima/lima-guestagent.Linux-${linux_arch}.gz" > "$ga_tmp"
  file -b "$ga_tmp" | grep -q "ELF 64-bit" || \
    die "$tar_path: lima-guestagent.Linux-${linux_arch}.gz is not a 64-bit ELF binary"
  rm -f "$ga_tmp"

  # Verify EVERY Mach-O binary in the tarball (including gzipped Darwin guestagent).
  while IFS= read -r -d '' f; do
    local rel="${f#"$vdir/"}"
    if [[ "$rel" == share/lima/lima-guestagent.Darwin-*.gz ]]; then
      local ga_darwin="$WORK_DIR/verify/ga-darwin-${arch}"
      gunzip -c "$f" > "$ga_darwin"
      verify_macho "$ga_darwin" "$arch" 0 "FINAL lima-${LIMA_VERSION}-Darwin-${arch}.tar.gz:${rel%.gz}"
      rm -f "$ga_darwin"
    elif file -b "$f" | grep -q "Mach-O"; then
      local need_vz=0
      [[ "$rel" != "bin/limactl" ]] || need_vz=1
      verify_macho "$f" "$arch" "$need_vz" "FINAL lima-${LIMA_VERSION}-Darwin-${arch}.tar.gz:${rel}"
    fi
  done < <(find "$vdir" -type f -print0 | sort -z)
}

verify_lima_tarball arm64 aarch64
verify_lima_tarball x86_64 x86_64

# Smoke-test native-architecture binaries on this Mac.
log "Smoke testing native (${HOST_ARCH}) binaries"
COLIMA_SMOKE="$("$OUT_DIR/colima-Darwin-${HOST_ARCH}" version)"
printf '%s\n' "$COLIMA_SMOKE"
printf '%s\n' "$COLIMA_SMOKE" | grep -q "colima version ${COLIMA_TAG}" || \
  die "unexpected colima version output: $COLIMA_SMOKE"

LIMACTL_SMOKE="$("$WORK_DIR/verify/lima-${HOST_ARCH}/bin/limactl" --version)"
printf '%s\n' "$LIMACTL_SMOKE"
printf '%s\n' "$LIMACTL_SMOKE" | grep -q "limactl version ${LIMA_VERSION}" || \
  die "unexpected limactl version output: $LIMACTL_SMOKE"

# Final report.
log "Artifacts summary (${OUT_DIR}):"
for f in \
  "$OUT_DIR/colima-Darwin-arm64" \
  "$OUT_DIR/colima-Darwin-x86_64" \
  "$OUT_DIR/lima-${LIMA_VERSION}-Darwin-arm64.tar.gz" \
  "$OUT_DIR/lima-${LIMA_VERSION}-Darwin-x86_64.tar.gz"; do
  size="$(stat -f '%z' "$f")"
  sha="$(shasum -a 256 "$f" | awk '{print $1}')"
  printf '  %s  bytes=%s  sha256=%s\n' "$(basename "$f")" "$size" "$sha"
done

if [[ ${#NOTARY_RESULTS[@]} -gt 0 ]]; then
  log "Apple Notarization Submissions:"
  for row in "${NOTARY_RESULTS[@]}"; do
    IFS='|' read -r label sub_id status <<< "$row"
    printf '  %s  id=%s  status=%s\n' "$label" "$sub_id" "$status"
  done
fi

log "Done."
