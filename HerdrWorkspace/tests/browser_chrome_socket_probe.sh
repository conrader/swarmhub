#!/bin/bash
# Checks that a Chrome-mode tool container can reach the bridge's cdp.sock through its read-only mount:
# a unix socket in a 0711 folder (socket 0666), as `chrome::endpoint::listen` makes it, and a container from
# the box image with the tool's flags (no network, uid 10001, read-only, no capabilities) whose socat sends a
# line through it and gets it back. Docker Desktop's file sharing, for one, does not pass sockets.
#
# Usage: browser_chrome_socket_probe.sh <image>   (needs docker and socat or python3 on the host)
# Creates one throwaway container (`--rm`) and a temp folder, both gone when it ends.
set -euo pipefail
image="${1:?usage: $0 <image>}"
dir="$(mktemp -d)"
server=""
cleanup() {
  [ -n "$server" ] && kill "$server" 2>/dev/null
  wait 2>/dev/null || true
  rm -rf "$dir"
}
trap cleanup EXIT
chmod 0711 "$dir"
sock="$dir/cdp.sock"

# An echo server on the socket.
if command -v socat >/dev/null; then
  socat "UNIX-LISTEN:$sock,mode=0666,fork" EXEC:cat &
else
  python3 -I - "$sock" <<'EOF' &
import os, socket, sys, threading
path = sys.argv[1]
s = socket.socket(socket.AF_UNIX)
s.bind(path)
os.chmod(path, 0o666)
s.listen()
def echo(c):
    while data := c.recv(65536):
        c.sendall(data)
    c.close()
while True:
    threading.Thread(target=echo, args=(s.accept()[0],), daemon=True).start()
EOF
fi
server=$!
for _ in $(seq 1 50); do [ -S "$sock" ] && break; sleep 0.1; done
[ -S "$sock" ] || { echo "probe: the socket did not open" >&2; exit 1; }

line="swarmhub-probe-$RANDOM$RANDOM"
got="$(printf '%s\n' "$line" | docker run -i --rm --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --user 10001:10001 -v "$dir:/run/swarmhub:ro" \
  "$image" socat -t 2 - UNIX-CONNECT:/run/swarmhub/cdp.sock)" || true
if [ "$got" = "$line" ]; then
  echo "probe: OK, a line round-tripped through the mounted socket"
else
  echo "probe: FAILED, sent '$line', got '$got'" >&2
  exit 1
fi
