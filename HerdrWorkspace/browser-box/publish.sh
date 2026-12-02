#!/bin/bash
# Builds the browser box image for amd64 and arm64, pushes it to GitHub's registry
# and writes the pinned reference into browser-box/IMAGE.
# NOTE: this PUSHES. Run it only with Konrad's go-ahead.
set -euo pipefail
cd "$(dirname "$0")"
sha="$(git rev-parse --short=12 HEAD)"
repo="ghcr.io/conrader/swarmhub-browser"
docker buildx build --platform linux/amd64,linux/arm64 -t "$repo:$sha" --push \
  --metadata-file /tmp/swarmhub-browser-metadata.json .
digest="$(sed -n 's/.*"containerimage.digest": *"\(sha256:[0-9a-f]*\)".*/\1/p' /tmp/swarmhub-browser-metadata.json | head -1)"
[ -n "$digest" ] || { echo "no digest found" >&2; exit 1; }
printf '%s@%s\n' "$repo" "$digest" > IMAGE
echo "IMAGE = $(cat IMAGE)"
