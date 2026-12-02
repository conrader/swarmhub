#!/bin/bash
# Starts the private desktop of one browser box: Xvfb, Chrome, two x11vnc
# (view-only :5900, control :5901) and the tool port :5902 (Playwright MCP over stdio).
set -u
# `--tmpfs /home/browser` may be mounted root-owned; fall back to a writable /tmp home.
export HOME="${HOME:-/home/browser}"
[ -w "$HOME" ] || export HOME=/tmp/home
export DISPLAY=:1
export XAUTHORITY="$HOME/.Xauthority"

mkdir -p /tmp/.X11-unix "$HOME" 2>/dev/null || true
cookie="$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
rm -f "$XAUTHORITY"
xauth -f "$XAUTHORITY" add :1 . "$cookie"

pids=()
cleanup() { kill "${pids[@]}" 2>/dev/null; wait 2>/dev/null; exit 0; }
trap cleanup TERM INT

Xvfb :1 -nolisten tcp -screen 0 1280x800x24 -auth "$XAUTHORITY" &
pids+=($!)
for _ in $(seq 1 100); do
  [ -S /tmp/.X11-unix/X1 ] && break
  sleep 0.1
done

# A restarted box has a new hostname; Chrome would treat the old profile lock as foreign.
rm -f /profile/SingletonLock /profile/SingletonCookie /profile/SingletonSocket

CHROME_FLAGS=(
  --user-data-dir=/profile
  --password-store=basic
  --remote-debugging-address=127.0.0.1
  --remote-debugging-port=9222
  --no-first-run
  --no-default-browser-check
  --proxy-server=http://door:3128
  --window-size=1280,800
  --start-maximized
  --disable-dev-shm-usage
  # Chrome's own sandbox needs user namespaces, which `--cap-drop ALL` and the
  # default seccomp profile refuse (checked: "Failed to move to new namespace").
  # The container itself is the isolation boundary.
  --no-sandbox
)
google-chrome-stable "${CHROME_FLAGS[@]}" about:blank &
pids+=($!)

vnc() { # port, extra flags...
  local port="$1"; shift
  x11vnc -display :1 -auth "$XAUTHORITY" -rfbport "$port" -noipv6 -forever -shared \
    -nopw -novncconnect -noremote -nocmds -nolookup -nosel "$@" &
  pids+=($!)
}
vnc 5900 -input "" -viewonly
vnc 5901 -input KMB

socat TCP-LISTEN:5902,fork,reuseaddr \
  EXEC:"/usr/local/bin/playwright-mcp --cdp-endpoint http\://127.0.0.1\:9222" &  # socat needs ':' escaped
pids+=($!)

wait -n
cleanup
