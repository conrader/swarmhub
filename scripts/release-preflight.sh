#!/bin/bash
# Would a release still build from this commit? Runs every check scripts/release.sh and
# scripts/package-workspace.sh (and the release's privacy gate) stop on, without signing, notarizing or uploading.
# Run it on a pull request's branch before merging into main:
#
#   ./scripts/release-preflight.sh
#
# Prints one line per check (ok, SKIP or FAIL) and exits 1 when any check failed. Each failure is one plain line.
# It builds `cargo build --release --locked` for the workspace server, and on a Mac `swift build` for the app
# (SWARMHUB_PREFLIGHT_SWIFT=release builds the app's release configuration instead; slower).
#
#   SWARMHUB_PREFLIGHT_SKIP      checks to leave out, comma-separated: version, scripts, resources, privacy, image,
#                                cargo, swift, ios, tree (e.g. "cargo,swift,ios" for the quick checks only)
#   SWARMHUB_PREFLIGHT_BASE      what the privacy check compares with (default: the newest v* tag, the last release)
#   SWARMHUB_PRIVATE_TERMS       a file of private words (host names, people, places), one per line, that must not
#                                be published; default ~/.config/swarmhub/private-terms. The list stays out of the
#                                repository: it is itself private.
#   SWARMHUB_PRIVATE_TERMS_LIST  the same words inline, separated by newlines or commas (for CI secrets)
#   SWARMHUB_PREFLIGHT_OFFLINE=1 skip the registry check
#   SWARMHUB_PREFLIGHT_SWIFT_FLAGS more flags for swift build (e.g. "--scratch-path /tmp/build"); CARGO_TARGET_DIR and
#                                SWARMHUB_CARGO_FLAGS work for cargo as they do in package-workspace.sh
#   SWARMHUB_ALLOW_DIRTY=1       check a working tree with uncommitted changes
set -u
SECONDS=0
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR" || exit 2
SKIP=",${SWARMHUB_PREFLIGHT_SKIP:-},"
FAILED=0
LOGS="$(mktemp -d "${TMPDIR:-/tmp}/release-preflight.XXXXXX")" || exit 2
CARGO_PID=""
SWIFT_PID=""
stop_background_builds() {
  local pid
  for pid in "$CARGO_PID" "$SWIFT_PID"; do
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      pkill -P "$pid" 2>/dev/null || true
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  CARGO_PID=""
  SWIFT_PID=""
}
cleanup() {
  stop_background_builds
  rm -rf "$LOGS"
}
interrupt_preflight() {
  local sig="$1" code=130
  case "$sig" in
    HUP) code=129 ;;
    INT) code=130 ;;
    TERM) code=143 ;;
  esac
  stop_background_builds
  exit "$code"
}
trap cleanup EXIT
trap 'interrupt_preflight INT' INT
trap 'interrupt_preflight TERM' TERM
trap 'interrupt_preflight HUP' HUP

ok() { printf 'ok    %s\n' "$*"; }
skip() { printf 'SKIP  %s\n' "$*"; }
fail() { printf 'FAIL  %s\n' "$*"; FAILED=$((FAILED + 1)); }
wanted() { [[ "$SKIP" != *",$1,"* ]] || { skip "$1: left out by SWARMHUB_PREFLIGHT_SKIP"; return 1; }; }
# The first line of a build log that says what went wrong, for a one-line failure.
first_error() {
  local line
  line="$(grep -m1 -E 'error(\[E[0-9]+\])?:|^ERROR|^fatal|panicked at|Expectation failed:|✘' "$1")" || line="$(tail -n 1 "$1")"
  printf '%s' "${line:0:300}"
}
plist() { python3 -c 'import plistlib,sys; print(plistlib.load(open(sys.argv[1],"rb")).get(sys.argv[2],""))' "$@"; }

# A release is built from a commit (release.sh and package-workspace.sh both refuse a dirty tree).
if wanted tree; then
  if [[ -n "$(git status --porcelain --untracked-files=normal)" && "${SWARMHUB_ALLOW_DIRTY:-}" != 1 ]]; then
    fail "tree: the working tree has uncommitted changes; commit them (a release is built from a commit), or set SWARMHUB_ALLOW_DIRTY=1."
  else
    ok "tree"
  fi
fi

# Version and release notes, as release.sh and configure-updates.py read them.
if wanted version; then
  PLIST="$ROOT_DIR/Resources/Info.plist"
  VERSION="$(plist "$PLIST" CFBundleShortVersionString 2>/dev/null)"
  BUILD="$(plist "$PLIST" CFBundleVersion 2>/dev/null)"
  before=$FAILED
  if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    fail "version: Resources/Info.plist CFBundleShortVersionString is '$VERSION', not a version like 1.2.3."
  elif [[ ! -s "docs/releases/v$VERSION.md" ]]; then
    fail "version: docs/releases/v$VERSION.md is missing or empty; release.sh needs the release notes for v$VERSION."
  elif ! python3 scripts/release_sync.py readme --check > "$LOGS/readme.log" 2>&1; then
    fail "version: $(tail -n 1 "$LOGS/readme.log")"
  fi
  [[ "$BUILD" =~ ^[0-9]+$ ]] || fail "version: Resources/Info.plist CFBundleVersion is '$BUILD', not a whole number."
  CONFIGURED="$LOGS/Info.plist"
  cp "$PLIST" "$CONFIGURED"
  if ! env -u SWARMHUB_UPDATE_PUBLIC_KEY -u SWARMHUB_UPDATE_FEED_URL python3 scripts/configure-updates.py "$CONFIGURED" > "$LOGS/configure.log" 2>&1; then
    fail "version: scripts/configure-updates.py refuses Resources/Info.plist: $(tail -n 1 "$LOGS/configure.log")"
  fi
  # A raised version needs a raised build number: Sparkle offers an update only for a higher one.
  LAST_TAG="$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || true)"
  if [[ -n "$LAST_TAG" && "$VERSION" != "${LAST_TAG#v}" && "$BUILD" =~ ^[0-9]+$ ]]; then
    TAG_BUILD="$(git show "$LAST_TAG:Resources/Info.plist" 2>/dev/null | python3 -c 'import plistlib,sys; print(plistlib.loads(sys.stdin.buffer.read()).get("CFBundleVersion",""))' 2>/dev/null)"
    if [[ "$TAG_BUILD" =~ ^[0-9]+$ ]] && (( BUILD <= TAG_BUILD )); then
      fail "version: the version is raised to $VERSION but CFBundleVersion $BUILD is not above $TAG_BUILD of $LAST_TAG; raise CFBundleVersion."
    fi
  fi
  # Variables that make a check build: package-workspace.sh refuses to build a release with them.
  for check_only in SWARMHUB_BRIDGE_VERSION SWARMHUB_UPDATE_PUBLIC_KEY SWARMHUB_BRIDGE_TEST_FAULT; do
    [[ -z "${!check_only:-}" ]] || fail "version: $check_only is set; package-workspace.sh refuses to build a release with it. Unset it."
  done
  (( FAILED > before )) || ok "version: $VERSION (build $BUILD), notes docs/releases/v$VERSION.md, README.md"
fi

# The release scripts themselves parse.
if wanted scripts; then
  before=$FAILED
  for script in scripts/release.sh scripts/package-release.sh scripts/build.sh scripts/package-dmg.sh scripts/generate-appcast.sh; do
    if command -v zsh >/dev/null 2>&1; then
      zsh -n "$script" 2> "$LOGS/syntax.log" || fail "scripts: $script does not parse: $(head -n 1 "$LOGS/syntax.log")"
    fi
  done
  for script in scripts/package-workspace.sh scripts/build-cache.sh; do
    sh -n "$script" 2> "$LOGS/syntax.log" || fail "scripts: $script does not parse: $(head -n 1 "$LOGS/syntax.log")"
  done
  for script in scripts/release-preflight.sh scripts/fast-release-m4.sh; do
    bash -n "$script" 2> "$LOGS/syntax.log" || fail "scripts: $script does not parse: $(head -n 1 "$LOGS/syntax.log")"
  done
  for script in scripts/release_feed.py scripts/release_sync.py scripts/workspace-manifest.py scripts/configure-updates.py scripts/verify-published-update.py scripts/live-consistency-check.py; do
    python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read(), sys.argv[1])' "$script" 2> "$LOGS/syntax.log" \
      || fail "scripts: $script does not parse: $(tail -n 1 "$LOGS/syntax.log")"
  done
  if ! python3 -m unittest scripts/test_live_consistency_check.py > "$LOGS/live-consistency-tests.log" 2>&1; then
    fail "scripts: scripts/test_live_consistency_check.py failed: $(first_error "$LOGS/live-consistency-tests.log")"
  fi
  (( FAILED > before )) || ok "scripts"
fi

# What package-release.sh copies into the app: a missing one stops the release after the build.
if wanted resources; then
  before=$FAILED
  for needed in docs/releases Resources/Avatars Resources/OperationalApprovals.txt Resources/Samples Resources/BrowserBox Resources/ChromeExtension \
      Resources/AppIcon/AppIcon.icon Resources/AppIcon/AppIcon.iconset Resources/AppIcon/AppIcon-dark.iconset \
      Resources/AppIcon/ThemeIcons THIRD-PARTY-NOTICES.md Resources/SwarmHub.entitlements; do
    [[ -e "$needed" ]] || fail "resources: $needed is missing; scripts/package-release.sh copies it into the app."
  done
  (( FAILED > before )) || ok "resources"
fi

# The privacy gate: no secret and no private word in what the release adds since the last one. Only added lines
# are read, so a word that was public before is not news.
if wanted privacy; then
  BASE="${SWARMHUB_PREFLIGHT_BASE:-$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || true)}"
  if [[ -z "$BASE" ]]; then
    skip "privacy: no release tag to compare with; set SWARMHUB_PREFLIGHT_BASE."
  else
    TERMS="$LOGS/terms"
    : > "$TERMS"
    TERMS_FILE="${SWARMHUB_PRIVATE_TERMS:-$HOME/.config/swarmhub/private-terms}"
    [[ ! -s "$TERMS_FILE" ]] || grep -v '^[[:space:]]*\(#\|$\)' "$TERMS_FILE" >> "$TERMS"
    [[ -z "${SWARMHUB_PRIVATE_TERMS_LIST:-}" ]] || printf '%s\n' "$SWARMHUB_PRIVATE_TERMS_LIST" | tr ',' '\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//' | grep -v '^$' >> "$TERMS"
    # Committed and uncommitted changes alike: what a commit of this tree would publish. A base git cannot read
    # (a mistyped SWARMHUB_PREFLIGHT_BASE, a shallow clone without tags) is a failure, never a pass.
    if ! git diff -U0 --no-color --no-ext-diff "$BASE" -- . ':(exclude)*.lock' ':(exclude)HerdrWorkspace/web/vendor' \
        > "$LOGS/added.diff" 2> "$LOGS/diff.err"; then
      fail "privacy: git could not compare with $BASE: $(head -n 1 "$LOGS/diff.err" | cut -c1-200)"
      BASE=""
    fi
  fi
  if [[ -n "$BASE" ]]; then
    python3 - "$LOGS/added.diff" "$TERMS" > "$LOGS/privacy.log" 2> "$LOGS/privacy.err" <<'PY'
import re, sys
diff, terms = sys.argv[1], sys.argv[2]
words = [line.strip() for line in open(terms, encoding="utf-8") if line.strip()]
# Secrets have a shape; private words do not, so they come from the list.
secrets = [
    ("a GitHub token", re.compile(r"\b(gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{40,})\b")),
    ("an Anthropic API key", re.compile(r"\bsk-ant-[A-Za-z0-9_-]{20,}")),
    ("an OpenAI API key", re.compile(r"\bsk-(proj-)?[A-Za-z0-9]{32,}\b")),
    ("an AWS access key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("a Slack token", re.compile(r"\bxox[abprs]-[A-Za-z0-9-]{10,}")),
    ("a private key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
]
patterns = [re.compile(re.escape(word), re.IGNORECASE) for word in words]
path, line_no, found = None, 0, 0
for raw in open(diff, encoding="utf-8", errors="replace"):
    if raw.startswith("+++ "):
        path = raw[6:].strip() if raw.startswith("+++ b/") else None
        continue
    if raw.startswith("@@"):
        match = re.search(r"\+(\d+)", raw)
        line_no = int(match.group(1)) if match else 0
        continue
    if raw.startswith("+") and path:
        text = raw[1:]
        hits = [name for name, secret in secrets if secret.search(text)]
        # Never the word itself: this output goes into logs and chats. Its line number in the list says which.
        hits += ["private word #%d of the list" % (index + 1) for index, word in enumerate(patterns) if word.search(text)]
        for hit in hits:
            found += 1
            print("%s:%d holds %s" % (path, line_no, hit))
        line_no += 1
# 3: something private was found. Any other failure (1 from an exception, 2 from usage) is the check failing.
sys.exit(3 if found else 0)
PY
    status=$?
    if (( status == 0 )); then
      if [[ -s "$TERMS" ]]; then ok "privacy: nothing private added since $BASE ($(wc -l < "$TERMS" | tr -d ' ') private words checked)"
      else ok "privacy: no secrets added since $BASE (no private word list: set SWARMHUB_PRIVATE_TERMS or create $TERMS_FILE to check names too)"; fi
    elif (( status == 3 )); then
      while IFS= read -r hit; do fail "privacy: $hit; remove it before the release (the release's privacy gate stops on it)."; done < "$LOGS/privacy.log"
    else
      fail "privacy: the check could not run (python3 exit $status): $(tail -n 1 "$LOGS/privacy.err" | cut -c1-200)"
    fi
  fi
fi

# The Browser Box image: build.rs refuses a release build unless browser-box/IMAGE pins
# ghcr.io/conrader/swarmhub-browser by digest, and installs pull that digest, so it must be on GHCR already
# (for linux/amd64 and linux/arm64, as browser-box/publish.sh publishes it). This is what held 0.8.150.
if wanted image; then
  IMAGE_FILE="HerdrWorkspace/browser-box/IMAGE"
  IMAGE="$(tr -d '[:space:]' < "$IMAGE_FILE" 2>/dev/null)"
  REPO_NAME="conrader/swarmhub-browser"
  if [[ ! "$IMAGE" =~ ^ghcr\.io/conrader/swarmhub-browser@sha256:[0-9a-f]{64}$ ]]; then
    fail "image: $IMAGE_FILE is '$IMAGE'; a release build needs ghcr.io/$REPO_NAME@sha256:<64 hex digits>. Publish it with HerdrWorkspace/browser-box/publish.sh, or leave the Browser Box change out of main."
  elif [[ "${SWARMHUB_PREFLIGHT_OFFLINE:-}" == 1 ]]; then
    skip "image: pinned ${IMAGE#*@}, not looked up on GHCR (SWARMHUB_PREFLIGHT_OFFLINE=1)."
  else
    DIGEST="${IMAGE#*@}"
    ACCEPT="application/vnd.oci.image.index.v1+json,application/vnd.docker.distribution.manifest.list.v2+json"
    # Only GHCR's own "no such image" (404) or a missing architecture fails; anything that keeps the question
    # open (no network, no token, a registry error) is a SKIP with what happened.
    TOKEN="$(curl -fsS --max-time 20 "https://ghcr.io/token?scope=repository:$REPO_NAME:pull" 2> "$LOGS/token.err" \
      | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' 2>/dev/null)"
    CODE=""
    if [[ -n "$TOKEN" ]]; then
      CODE="$(curl -sS --max-time 30 -o "$LOGS/index.json" -w '%{http_code}' -H "Authorization: Bearer $TOKEN" -H "Accept: $ACCEPT" \
        "https://ghcr.io/v2/$REPO_NAME/manifests/$DIGEST" 2> "$LOGS/index.err")"
    fi
    if [[ -z "$TOKEN" ]]; then
      skip "image: no GHCR pull token (offline, or GHCR refused: $(head -n 1 "$LOGS/token.err" | cut -c1-120)), so ${DIGEST:0:19}… was not looked up."
    elif [[ "$CODE" == 000 ]]; then
      skip "image: GHCR could not be reached, so ${DIGEST:0:19}… was not looked up: $(head -n 1 "$LOGS/index.err" | cut -c1-120)"
    elif [[ "$CODE" == 404 ]]; then
      fail "image: GHCR has no image $REPO_NAME@${DIGEST:0:19}… (HTTP 404); push it with HerdrWorkspace/browser-box/publish.sh before merging, or leave the Browser Box change out of main."
    elif [[ "$CODE" != 200 ]]; then
      skip "image: GHCR answered HTTP $CODE for $REPO_NAME@${DIGEST:0:19}…, so it was not confirmed; look again later."
    else
      MISSING="$(python3 - "$LOGS/index.json" <<'PY'
import json, sys
index = json.load(open(sys.argv[1]))
have = {(m.get("platform") or {}).get("architecture") for m in index.get("manifests", [])
        if (m.get("platform") or {}).get("os") == "linux"}
print(" ".join("linux/" + arch for arch in ("amd64", "arm64") if arch not in have))
PY
)"
      if [[ -n "$MISSING" ]]; then fail "image: $REPO_NAME@${DIGEST:0:19}… on GHCR has no image for $MISSING; publish it again with HerdrWorkspace/browser-box/publish.sh."
      else ok "image: $REPO_NAME@${DIGEST:0:19}… is on GHCR (linux/amd64, linux/arm64)"; fi
    fi
  fi
fi

# Cargo and SwiftPM have separate build directories. Join both before timing the UI.
source "$ROOT_DIR/scripts/build-cache.sh" || exit 2
init_build_cache || exit 2
report_build_cache
CHECKS_SECONDS=$SECONDS
timed_build() {
  local stage="$1" started=$SECONDS result=0
  shift
  "$@" > "$LOGS/$stage.log" 2>&1 || result=$?
  printf '%s\n' "$((SECONDS - started))" > "$LOGS/$stage.seconds"
  return "$result"
}
cargo_build() (
  cd HerdrWorkspace && cargo build --release --locked ${SWARMHUB_CARGO_FLAGS:-}
)
swift_command() {
  local action="$1"
  shift
  # The explicitly set flags, even an empty value, take precedence over the scratch path.
  if [[ ${SWARMHUB_PREFLIGHT_SWIFT_FLAGS+x} ]]; then
    swift "$action" $SWIFT_ARGS ${SWARMHUB_PREFLIGHT_SWIFT_FLAGS} "$@"
  elif [[ -n "$SWARMHUB_SWIFT_SCRATCH" ]]; then
    swift "$action" $SWIFT_ARGS --scratch-path "$SWARMHUB_SWIFT_SCRATCH" "$@"
  else
    swift "$action" $SWIFT_ARGS "$@"
  fi
}
if wanted cargo; then
  if command -v cargo >/dev/null 2>&1; then
    timed_build cargo cargo_build &
    CARGO_PID=$!
  else
    fail "cargo: cargo is not installed here; the workspace server's release build was not checked."
  fi
fi
if wanted swift; then
  if [[ "$(uname -s)" != Darwin ]]; then
    skip "swift: the app builds only on a Mac."
  elif ! command -v swift >/dev/null 2>&1; then
    fail "swift: swift is not installed here; the app's build was not checked."
  else
    SWIFT_ARGS=""
    [[ "${SWARMHUB_PREFLIGHT_SWIFT:-}" != release ]] || SWIFT_ARGS="-c release"
    timed_build swift swift_command build &
    SWIFT_PID=$!
  fi
fi
if [[ -n "$CARGO_PID" ]]; then
  if wait "$CARGO_PID"; then
    CARGO_PID=""
    ok "cargo: cargo build --release --locked"
  else
    CARGO_PID=""
    fail "cargo: cargo build --release --locked failed: $(first_error "$LOGS/cargo.log")"
  fi
fi
if [[ -n "$SWIFT_PID" ]]; then
  if wait "$SWIFT_PID"; then
    SWIFT_PID=""
    ok "swift: swift build${SWIFT_ARGS:+ $SWIFT_ARGS}"
    if timed_build bench swift_command test --no-parallel --filter BotSwitchBenchmarkTests; then
      ok "swift: BotSwitchBenchmarkTests"
    else
      fail "swift: BotSwitchBenchmarkTests failed: $(first_error "$LOGS/bench.log")"
    fi
  else
    SWIFT_PID=""
    fail "swift: swift build${SWIFT_ARGS:+ $SWIFT_ARGS} failed: $(first_error "$LOGS/swift.log")"
  fi
fi

# iOS simulator build guardrail: catches cross-platform breakage on macOS hosts with Xcode iOS SDK installed.
if wanted ios; then
  if [[ "$(uname -s)" != Darwin ]]; then
    skip "ios: the iOS app builds only on a Mac."
  elif [[ ! -d "$ROOT_DIR/Apps/iOS/SwarmHub.xcodeproj" ]]; then
    skip "ios: Apps/iOS/SwarmHub.xcodeproj not found."
  elif ! command -v xcodebuild >/dev/null 2>&1 || ! xcrun --sdk iphonesimulator --show-sdk-path >/dev/null 2>&1; then
    skip "ios: Xcode iOS Simulator SDK is not installed here."
  else
    IOS_DERIVED_DATA="${SWARMHUB_PREFLIGHT_IOS_DERIVED_DATA:-}"
    if [[ -z "$IOS_DERIVED_DATA" ]]; then
      if [[ -n "${SWARMHUB_BUILD_CACHE_DIR:-}" ]]; then
        IOS_DERIVED_DATA="$SWARMHUB_BUILD_CACHE_DIR/ios-derived-data"
      else
        IOS_DERIVED_DATA="$LOGS/ios-derived-data"
      fi
    fi
    ios_build() {
      xcodebuild -project "$ROOT_DIR/Apps/iOS/SwarmHub.xcodeproj" \
        -scheme SwarmHub \
        -destination 'generic/platform=iOS Simulator' \
        -derivedDataPath "$IOS_DERIVED_DATA" \
        CODE_SIGNING_ALLOWED=NO \
        build-for-testing
    }
    if timed_build ios ios_build; then
      ok "ios: xcodebuild build-for-testing (iOS Simulator)"
    else
      fail "ios: xcodebuild build-for-testing failed: $(first_error "$LOGS/ios.log")"
    fi
  fi
fi

printf 'timing: checks=%ss' "$CHECKS_SECONDS"
for stage in cargo swift bench ios; do
  if [[ -f "$LOGS/$stage.seconds" ]]; then
    printf ' %s=%ss' "$stage" "$(cat "$LOGS/$stage.seconds")"
  fi
done
printf ' total=%ss\n' "$SECONDS"

if (( FAILED > 0 )); then
  echo "release-preflight: $FAILED check(s) failed. Do not merge into main until they pass."
  exit 1
fi
echo "release-preflight: a release would build from this commit."
