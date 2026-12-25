#!/bin/bash
# Starts the private desktop of one browser box: TigerVNC Xvnc (display :1 + control :5901),
# X0tigervnc (view-only :5900), Chrome, and the tool port :5902 (Playwright MCP over stdio).
set -u

# Konrad's own Chrome (`SWARMHUB_MODE=remote-chrome`, one `run -i` container per tool session): no desktop
# and no Chrome here. socat forwards 127.0.0.1:9222 to the bridge's cdp.sock, mounted read-only at
# /run/swarmhub, and Playwright MCP speaks stdio with the relay; stdin's EOF ends it.
if [ "${SWARMHUB_MODE:-}" = remote-chrome ]; then
  # The relay writes the session's secret as the first stdin line; the MCP traffic follows. It never goes
  # in argv or in docker's -e (host `ps` and `docker inspect` would show it to every bot), so Playwright MCP
  # gets it in its own environment, which only this uid and root can read.
  secret=""
  IFS= read -r secret || true
  if ! [[ "$secret" =~ ^[0-9a-f]{64}$ ]]; then
    echo "box-init: the first line on stdin is not a session secret" >&2
    exit 2
  fi
  socat TCP-LISTEN:9222,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/run/swarmhub/cdp.sock &
  # playwright-core appends /json/version/ to this path (`chrome/endpoint.rs`).
  export PLAYWRIGHT_MCP_CDP_ENDPOINT="http://127.0.0.1:9222/s/$secret"
  unset secret
  # The proxy starts Playwright MCP and keeps password, code and card-code values out of its answers.
  exec node --no-warnings "${MCP_PROXY:-/opt/swarmhub/mcp-proxy.mjs}"
fi

# `--tmpfs /home/browser` may be mounted root-owned; fall back to a writable /tmp home.
export HOME="${HOME:-/home/browser}"
[ -w "$HOME" ] || export HOME=/tmp/home
export DISPLAY=:1
export XAUTHORITY="$HOME/.Xauthority"
# Zone and languages come from the bridge (`runtime::Locale`): the server's, so pages see a browser that
# matches the address its traffic leaves from. Chrome reads TZ itself; on Linux its language is LANGUAGE's.
export TZ="${TZ:-UTC}"
SWARMHUB_LANG="${SWARMHUB_LANG:-en-US}"
SWARMHUB_ACCEPT_LANGUAGES="${SWARMHUB_ACCEPT_LANGUAGES:-en-US,en}"
export LANGUAGE="${SWARMHUB_ACCEPT_LANGUAGES//-/_}"
LANGUAGE="${LANGUAGE//,/:}"
export LANG="${SWARMHUB_LANG//-/_}.UTF-8"

mkdir -p /tmp/.X11-unix "$HOME" 2>/dev/null || true
if [ -d /files ]; then
  ln -sfn /files "$HOME/Downloads" 2>/dev/null || true
fi
cookie="$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
rm -f "$XAUTHORITY"
xauth -f "$XAUTHORITY" add :1 . "$cookie"

pids=()
cleanup() { kill "${pids[@]}" 2>/dev/null; wait 2>/dev/null; exit 0; }
trap cleanup TERM INT

# Listen only on the box's address on the internal network, never on loopback, so
# nothing running in Chrome can connect to the VNC and tool ports directly.
BOX_IP="$(hostname -i | tr ' ' '\n' | grep -E '^[0-9]+\.' | head -1)"
[ -n "$BOX_IP" ] || { echo "box-init: no IPv4 address" >&2; exit 1; }

# TigerVNC Xvnc is both the isolated X11 server (:1) and the interactive control VNC server (:5901).
# Native RFB ContinuousUpdates + Fence streaming avoids x11vnc's 1-frame-per-RTT lock-step cap and
# LR_DIALUP throttling over high-latency WAN links, while eliminating Xvfb framebuffer scraping.
# Leave encoder and compositor headroom during sustained motion.
Xvnc :1 -geometry 1280x800 -depth 24 -nolisten tcp -auth "$XAUTHORITY" \
  -rfbport 5901 -interface "$BOX_IP" -UseIPv6=0 \
  -SecurityTypes None -AlwaysShared=1 \
  -AcceptCutText=1 -SendCutText=1 -SetPrimary=0 -SendPrimary=0 \
  -FrameRate=30 -CompareFB=2 &
pids+=($!)
for _ in $(seq 1 1200); do
  [ -S /tmp/.X11-unix/X1 ] && break
  sleep 0.05
done
[ -S /tmp/.X11-unix/X1 ] || { echo "box-init: Xvnc did not open its display within 60 s" >&2; kill "${pids[@]}" 2>/dev/null; exit 1; }

# Start a minimal EWMH window manager (Openbox) before Chrome so Chrome's native UI bubbles
# ("Save password?", "Update password", permission prompts, translate, autofill) and OAuth popups
# stay raised above the maximized browser window, inside 1280x800, and accept clicks/Escape cleanly.
# Openbox is started again whenever it exits so a transient WM crash does not kill the box via `wait -n`.
run_openbox() {
  local quick=0 started child=""
  trap '[ -n "$child" ] && kill "$child" 2>/dev/null; wait 2>/dev/null; exit 0' TERM INT
  while :; do
    started=$SECONDS
    openbox --config-file /opt/swarmhub/openbox-rc.xml &
    child=$!
    wait "$child"
    echo "box-init: Openbox exited ($?), starting it again" >&2
    if (( SECONDS - started < 10 )); then quick=$((quick + 1)); else quick=0; fi
    if (( quick >= 5 )); then
      echo "box-init: Openbox keeps exiting at start" >&2
      exit 1
    fi
    sleep 0.5
  done
}
run_openbox &
pids+=($!)
for _ in $(seq 1 100); do
  xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q 'window id #' && break
  sleep 0.05
done

CHROME_FLAGS=(
  --user-data-dir=/profile
  --password-store=basic
  --remote-debugging-address=127.0.0.1
  --remote-debugging-port=9222
  --no-first-run
  --no-default-browser-check
  --hide-crash-restore-bubble
  --disable-session-crashed-bubble
  --proxy-server=http://door:3128
  # Chrome skips the proxy for loopback by default; a page could then reach the
  # tool/VNC/DevTools ports. Send loopback through the door too (it answers 403).
  --proxy-bypass-list='<-loopback>'
  --window-size=1280,800
  --start-maximized
  # Chrome's own sandbox needs user namespaces, which `--cap-drop ALL` and the
  # default seccomp profile refuse (checked: "Failed to move to new namespace").
  # The container itself is the isolation boundary.
  --no-sandbox
  # Hides the "unsupported command-line flag: --no-sandbox" bar, which only alarms the person
  # watching: the sandbox above is replaced by the container, not missing.
  --test-type
  # A wheel scroll is one jump, not a dozen animation frames each sent over VNC to the screen.
  --disable-smooth-scrolling
  # The box has no GPU, and Chrome no longer falls back to SwiftShader for WebGL on its own: without
  # these a page has no WebGL at all, which a captcha (Cloudflare Turnstile) takes for a bot.
  --use-angle=swiftshader
  --enable-unsafe-swiftshader
  # WebGL stays, but ordinary pages are put together by the plain software compositor: drawing every frame
  # of an animated page through SwiftShader took more than one processor.
  --disable-gpu-compositing
  # `rest_drawing` stops the drawing process for a while; its own watchdog must not take that for a hang.
  --disable-gpu-watchdog
  # Load the internal WebAuthn proxy MV3 extension (detached by default so virtual CTAP2
  # passkeys stay untouched; only attached during explicit iPhone passkey ceremonies).
  --enable-unsafe-extension-debugging
  --load-extension=/opt/swarmhub/webauthn-proxy-ext
  --lang="$SWARMHUB_LANG"
  --accept-lang="$SWARMHUB_ACCEPT_LANGUAGES"
)
# Chrome is started again whenever it exits, so a crash costs the agent one call, not the box:
# Xvnc, VNC and the tool port stay up and Playwright reconnects to the new Chrome. (Chrome 158
# crashes, for one, on a policy-blocked chrome:// page opened while an error page is still
# committing.) Five exits in a row, each within 10 s of its start, end the box instead.
run_chrome() {
  local quick=0 started child=""
  trap '[ -n "$child" ] && kill "$child" 2>/dev/null; wait 2>/dev/null; exit 0' TERM INT
  while :; do
    # A restarted box has a new hostname; Chrome would treat the old profile lock as foreign.
    rm -f /profile/SingletonLock /profile/SingletonCookie /profile/SingletonSocket
    # Clear the last session's crash state and refresh locale and file paths before each launch.
    node /opt/swarmhub/chrome-preferences.mjs /profile /files "$SWARMHUB_ACCEPT_LANGUAGES" \
      || echo "box-init: could not set the profile's preferences" >&2
    started=$SECONDS
    google-chrome-stable "${CHROME_FLAGS[@]}" about:blank &
    child=$!
    wait "$child"
    echo "box-init: Chrome exited ($?), starting it again" >&2
    if (( SECONDS - started < 10 )); then quick=$((quick + 1)); else quick=0; fi
    if (( quick >= 5 )); then
      echo "box-init: Chrome keeps exiting at start" >&2
      exit 1
    fi
    sleep 0.5
  done
}
run_chrome &
pids+=($!)

# Nobody sees a page while no screen is connected and no bot has called a tool for a while, but an animated
# one would still be drawn all the time. Only Chrome's drawing process is stopped then, and it goes on within
# a quarter of a second: scripts, timers, connections and `visibilityState` of the pages stay as they are, so
# a page that waits for the person is not frozen, reloaded or told anything.
export SWARMHUB_USE_FILE="$HOME/.browser-use"
: > "$SWARMHUB_USE_FILE"
watched() { # An open connection from outside to a screen port: 5900, 5901, 5903 or 5904.
  local at from state rest
  while read -r _ at from state rest; do
    # The stream bridge keeps a connection of its own from the box's address to 5901.
    [[ "$state" == 01 && "${at%:*}" != "${from%:*}" && "$at" =~ :(170C|170D|170F|1710)$ ]] && return 0
  done < /proc/net/tcp
  return 1
}
drawing_process() {
  local dir args
  for dir in /proc/[0-9]*; do
    args="$(tr '\0' ' ' < "$dir/cmdline" 2>/dev/null)" || continue
    [[ "$args" == *" --type=gpu-process "* ]] && { echo "${dir#/proc/}"; return 0; }
  done
  return 1
}
rest_drawing() {
  local quiet=${SWARMHUB_REST_AFTER:-20} last=$SECONDS stopped="" used="" now
  trap '[ -n "$stopped" ] && kill -CONT "$stopped" 2>/dev/null; exit 0' TERM INT
  while :; do
    now="$(stat -c %Y.%s "$SWARMHUB_USE_FILE" 2>/dev/null)"
    if [ "$now" != "$used" ] || watched; then
      used="$now"
      last=$SECONDS
      [ -n "$stopped" ] && { kill -CONT "$stopped" 2>/dev/null; stopped=""; }
    elif [ -z "$stopped" ] && (( SECONDS - last >= quiet )); then
      stopped="$(drawing_process)" && kill -STOP "$stopped" 2>/dev/null || stopped=""
    elif [ -n "$stopped" ] && ! [ -d "/proc/$stopped" ]; then
      stopped="" # Chrome started again: its new drawing process rests after the same wait.
      last=$SECONDS
    fi
    sleep 0.25
  done
}
rest_drawing &
pids+=($!)

DOOR_IP=""
for _ in $(seq 1 240); do
  DOOR_IP="$(getent ahostsv4 door | awk 'NR==1{print $1}')"
  [ -n "$DOOR_IP" ] && break
  sleep 0.5
done
[ -n "$DOOR_IP" ] || { echo "box-init: cannot resolve door" >&2; kill "${pids[@]}" 2>/dev/null; exit 1; }

# View-only VNC server (:5900) enforces input rejection inside the box and stays idle when unwatched.
X0tigervnc -display :1 -rfbport 5900 -interface "$BOX_IP" -UseIPv6=0 \
  -SecurityTypes None -AlwaysShared=1 \
  -AcceptKeyEvents=0 -AcceptPointerEvents=0 \
  -FrameRate=30 &
pids+=($!)

# H.264 stream bridge (:5903 view-only, :5904 control) runs in a supervised loop that never exits on
# failure, so any stream-bridge/ffmpeg error leaves Xvnc and the VNC fallback untouched.
export SWARMHUB_BOX_IP="$BOX_IP"
export SWARMHUB_DOOR_IP="$DOOR_IP"
run_stream_bridge() {
  local started child="" backoff=1 rc=0
  trap '[ -n "$child" ] && kill "$child" 2>/dev/null; wait 2>/dev/null; exit 0' TERM INT
  while :; do
    started=$SECONDS
    node --no-warnings /opt/swarmhub/stream-bridge.mjs &
    child=$!
    rc=0
    wait "$child" || rc=$?
    child=""
    echo "box-init: stream-bridge exited ($rc), restarting in ${backoff}s" >&2
    if (( SECONDS - started < 10 )); then
      backoff=$(( backoff < 30 ? backoff * 2 : 30 ))
    else
      backoff=1
    fi
    sleep "$backoff" &
    child=$!
    wait "$child" || true
    child=""
  done
}
run_stream_bridge &
pids+=($!)

# The tool port opens only once Chrome answers on its DevTools port: the bridge counts the box as
# started when the tool port answers, and a first call before Chrome listens would fail.
chrome_up=""
for _ in $(seq 1 1200); do
  (exec 3<>/dev/tcp/127.0.0.1/9222) 2>/dev/null && { chrome_up=1; break; }
  sleep 0.1
done
[ -n "$chrome_up" ] || { echo "box-init: Chrome did not open its DevTools port within 120 s" >&2; kill "${pids[@]}" 2>/dev/null; exit 1; }

# Start the local CDP visual overlay & blind saved-login proxy (127.0.0.1:9223 -> 9222, control :9224).
node --no-warnings /opt/swarmhub/cdp-visual.mjs &
pids+=($!)
visual_up=""
for _ in $(seq 1 100); do
  (exec 3<>/dev/tcp/127.0.0.1/9223) 2>/dev/null && (exec 3<>/dev/tcp/127.0.0.1/9224) 2>/dev/null && { visual_up=1; break; }
  sleep 0.1
done
[ -n "$visual_up" ] || { echo "box-init: cdp-visual did not open its ports within 10 s" >&2; kill "${pids[@]}" 2>/dev/null; exit 1; }

socat TCP-LISTEN:5902,bind="$BOX_IP",range="$DOOR_IP"/32,fork,reuseaddr \
  EXEC:"node --no-warnings /opt/swarmhub/mcp-proxy.mjs" &
# mcp-proxy wraps `playwright-mcp --caps vision --cdp-endpoint http://127.0.0.1:9223` and adds
# `browser_fill_saved_login`, `browser_narrate`, `browser_list_files`, `browser_screen_snapshot`,
# and `browser_chrome_ui_action`. `--caps vision` adds the mouse tools, browser_mouse_wheel among them.
pids+=($!)

wait -n
cleanup
