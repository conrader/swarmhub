#!/bin/bash
# Build a commit available from origin in a persistent checkout on the release Mac.
set -euo pipefail

die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }
[[ $# == 1 || $# == 2 ]] || die "usage: $0 --preflight-only|--release [commit]"
case "$1" in
  --preflight-only) ;;
  --release)
    [[ -t 0 ]] || die "--release needs a terminal to confirm publication before checking the live feed."
    ;;
  *) die "usage: $0 --preflight-only|--release [commit]" ;;
esac
mode="$1"
cd "$(dirname "$0")/.."
dirty="$(git status --porcelain --untracked-files=normal)"
[[ -z "$dirty" || "${SWARMHUB_ALLOW_DIRTY:-}" == 1 ]] ||
  die "the local tree is dirty. Commit changes or set SWARMHUB_ALLOW_DIRTY=1 to build only the selected commit."
commit="$(git rev-parse --verify --end-of-options "${2:-HEAD}^{commit}")"
origin="$(git remote get-url origin)"
# The public upstream can be fetched on the build Mac without GitHub SSH credentials.
case "$origin" in
  git@github.com:conrader/swarmhub.git|ssh://git@github.com/conrader/swarmhub.git)
    origin=https://github.com/conrader/swarmhub.git
    ;;
esac

run_remote_build() {
  set -euo pipefail
  local mode="$1" commit="$2" origin="$3"
  local work="$HOME/work/Swarmhub"
  local runner="$work/release-runner"
  local lock="$work/release-runner.lock"
  mkdir -p "$work"
  if ! mkdir "$lock" 2>/dev/null; then
    local pid_files=("$lock"/pid.*)
    local owner="${pid_files[0]##*.}"
    if [[ ${#pid_files[@]} == 1 && "$owner" =~ ^[1-9][0-9]*$ ]] && ! kill -0 "$owner" 2>/dev/null &&
        ! ps -p "$owner" -o pid= >/dev/null 2>&1 &&
        rm "$lock/pid.$owner" 2>/dev/null && rmdir "$lock" 2>/dev/null &&
        mkdir "$lock" 2>/dev/null; then
      printf 'Recovered stale release lock from PID %s.\n' "$owner" >&2
    else
      die "another fast release runner owns $lock."
    fi
  fi
  # EXIT handles both normal completion and the explicit exits from signal traps.
  trap "rm -f $(printf '%q' "$lock/pid.$$"); rmdir $(printf '%q' "$lock")" EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'exit 129' HUP
  : > "$lock/pid.$$"
  local active
  active="$(pgrep -fl '[r]elease\.sh|[x]codebuild|[p]ackage-release' |
    awk -v self="$$" -v parent="$PPID" '$1 != self && $1 != parent' || true)"
  if [[ -n "$active" ]]; then
    printf '%s\n' "$active" >&2
    die "a release build is active on the Mac."
  fi
  if [[ ! -e "$runner" ]]; then
    git clone -- "$origin" "$runner"
  fi
  cd "$runner"
  [[ -e .git ]] || die "$runner is not a Git checkout."
  local dirty
  dirty="$(git status --porcelain --untracked-files=normal)"
  [[ -z "$dirty" ]] || die "the remote checkout is dirty. Restore it to a clean checkout before retrying."
  git fetch --tags origin
  if ! git cat-file -e "$commit^{commit}" 2>/dev/null; then
    git fetch origin "$commit"
  fi
  git checkout --detach "$commit"
  # Noninteractive SSH shells may not source the Rust toolchain's login setup.
  [[ ! -d "$HOME/.cargo/bin" ]] || export PATH="$HOME/.cargo/bin:$PATH"

  if [[ "$mode" == --release && -f "$HOME/.config/swarmhub/release-runner.env" ]]; then
    source "$HOME/.config/swarmhub/release-runner.env"
  fi
  export SWARMHUB_BUILD_CACHE_DIR="${SWARMHUB_BUILD_CACHE_DIR:-$work/build-cache}"
  unset SWARMHUB_PREFLIGHT_SKIP SWARMHUB_PREFLIGHT_OFFLINE SWARMHUB_ALLOW_DIRTY
  ./scripts/release-preflight.sh

  if [[ "$mode" == --release ]]; then
    local tag
    tag="v$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' Resources/Info.plist)"
    ./scripts/release.sh "$tag"
  fi
}

run_remote_verify() {
  set -euo pipefail
  local runner="$HOME/work/Swarmhub/release-runner"
  cd "$runner"
  if [[ -f "$HOME/.config/swarmhub/release-runner.env" ]]; then
    source "$HOME/.config/swarmhub/release-runner.env"
  fi
  local trusted_plist="${SWARMHUB_INSTALLED_PLIST:-/Applications/SwarmHub.app/Contents/Info.plist}"
  local manifest_args=()
  if [[ -s dist/workspace-manifest.json ]]; then
    manifest_args=(--workspace-manifest dist/workspace-manifest.json)
  fi
  # Guard the empty array for Bash 3.2 with nounset.
  python3 scripts/verify-published-update.py "$trusted_plist" ${manifest_args[@]+"${manifest_args[@]}"}
}

emit_build_script() {
  printf '%s\n' "$(declare -f die)" "$(declare -f run_remote_build)" 'run_remote_build "$@"'
}

emit_verify_script() {
  printf '%s\n' "$(declare -f run_remote_verify)" 'run_remote_verify'
}

printf -v remote_command 'exec /bin/bash -s -- %q %q %q' "$mode" "$commit" "$origin"
ssh -T mini-m4 "$remote_command" < <(emit_build_script)

if [[ "$mode" == --release ]]; then
  printf 'Publish using the commands above, then press Enter to verify the public release.\n'
  IFS= read -r
  ssh -T mini-m4 'exec /bin/bash -s' < <(emit_verify_script)
fi
