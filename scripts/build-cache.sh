#!/bin/sh
# Sourced by the build entry points. Keep paths absolute across cd and child scripts.
init_build_cache() {
  SWARMHUB_SWIFT_SCRATCH=
  if [ -z "${SWARMHUB_BUILD_CACHE_DIR:-}" ] && [ "${SWARMHUB_NO_BUILD_CACHE:-}" != 1 ] &&
      [ -d "$HOME/work/Swarmhub/build-cache" ]; then
    SWARMHUB_BUILD_CACHE_DIR="$HOME/work/Swarmhub/build-cache"
  fi
  [ -n "${SWARMHUB_BUILD_CACHE_DIR:-}" ] || return 0
  mkdir -p -- "$SWARMHUB_BUILD_CACHE_DIR" || return 1
  SWARMHUB_BUILD_CACHE_DIR="$(cd -- "$SWARMHUB_BUILD_CACHE_DIR" && pwd -P)" || return 1
  SWARMHUB_SWIFT_SCRATCH="$SWARMHUB_BUILD_CACHE_DIR/swift-build"
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$SWARMHUB_BUILD_CACHE_DIR/cargo-target}"
  export SWARMHUB_BUILD_CACHE_DIR CARGO_TARGET_DIR
}

report_build_cache() (
  [ -n "${SWARMHUB_BUILD_CACHE_DIR:-}" ] || return 0
  if usage="$(LC_ALL=C df -Pk "$SWARMHUB_BUILD_CACHE_DIR" 2>/dev/null)"; then
    available="$(printf '%s\n' "$usage" | awk 'NR == 2 { print $4 }')"
  else
    available=
  fi
  case "$available" in
    ''|*[!0-9]*)
      printf 'WARNING: cannot determine free disk space for build cache %s\n' "$SWARMHUB_BUILD_CACHE_DIR" >&2
      ;;
    *)
      printf 'build cache: %s (%s KiB free)\n' "$SWARMHUB_BUILD_CACHE_DIR" "$available" >&2
      if [ "$available" -lt 8388608 ]; then
        printf 'WARNING: build cache filesystem has less than 8 GiB free.\n' >&2
      fi
      ;;
  esac
)
