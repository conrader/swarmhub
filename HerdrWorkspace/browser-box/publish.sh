#!/bin/bash
# Publish the committed browser box source and pin the registry's multi-platform index.
# This pushes to GHCR. Run it only with the package owner's approval.
set -euo pipefail
cd "$(dirname "$0")"
commit="$(git rev-parse HEAD)"
sha="${commit:0:12}"
root="$(git rev-parse --show-toplevel)"
repo="ghcr.io/conrader/swarmhub-browser"
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT

# A source-SHA tag must identify exactly the files used for the build. A
# private build context also keeps the working tree and temporary files out.
mkdir "$scratch/context"
git -C "$root" archive --format=tar "$commit:HerdrWorkspace/browser-box" | tar -xf - -C "$scratch/context"
docker buildx build --builder "${BUILDX_BUILDER:-swarmhub-multiarch}" \
  --platform linux/amd64,linux/arm64 --tag "$repo:$sha" --push \
  --metadata-file "$scratch/metadata.json" "$scratch/context"
digest="$(node - "$scratch/metadata.json" <<'JS'
const fs = require("node:fs");
const digest = JSON.parse(fs.readFileSync(process.argv[2]))["containerimage.digest"];
if (typeof digest !== "string" || digest.length !== 71 || !/^sha256:[0-9a-f]{64}$/.test(digest))
  throw new Error("Buildx metadata has no valid SHA-256 image digest");
process.stdout.write(digest);
JS
)"
# Inspect with a fresh client configuration to verify anonymous access to the exact pin.
mkdir "$scratch/client"
docker --config "$scratch/client" buildx imagetools inspect --builder default --raw "$repo@$digest" > "$scratch/index.json"
node - "$scratch/index.json" <<'JS'
const fs = require("node:fs");
const index = JSON.parse(fs.readFileSync(process.argv[2]));
const indexes = ["application/vnd.oci.image.index.v1+json", "application/vnd.docker.distribution.manifest.list.v2+json"];
const images = ["application/vnd.oci.image.manifest.v1+json", "application/vnd.docker.distribution.manifest.v2+json"];
if (index.schemaVersion !== 2 || !indexes.includes(index.mediaType) || !Array.isArray(index.manifests))
  throw new Error("Published digest is not a multi-platform image index");
for (const arch of ["amd64", "arm64"]) {
  const match = index.manifests.some(m => images.includes(m.mediaType) && m.platform?.os === "linux" &&
    m.platform.architecture === arch && typeof m.digest === "string" && m.digest.length === 71 && /^sha256:[0-9a-f]{64}$/.test(m.digest));
  if (!match) throw new Error(`Missing runnable linux/${arch} manifest`);
}
JS
# The size of each layer, so that SwarmHub can show how much of the image is still to download.
printf '%s@%s\n' "$repo" "$digest" > "$scratch/layers"
for arch in amd64 arm64; do
  manifest="$(node -p 'JSON.parse(fs.readFileSync(process.argv[1])).manifests.find(m => m.platform?.os === "linux" && m.platform.architecture === process.argv[2]).digest' "$scratch/index.json" "$arch")"
  docker --config "$scratch/client" buildx imagetools inspect --builder default --raw "$repo@$manifest" > "$scratch/$arch.json"
  node -p 'JSON.parse(fs.readFileSync(process.argv[1])).layers.map(l => `${process.argv[2]} ${l.digest} ${l.size}`).join("\n")' "$scratch/$arch.json" "$arch" >> "$scratch/layers"
done
# Rename within IMAGE's filesystem so a failed run leaves the previous pin intact.
next="$(mktemp .IMAGE.XXXXXXXX)"
next_layers="$(mktemp .IMAGE.XXXXXXXX)"
trap 'rm -rf -- "$scratch"; rm -f -- "$next" "$next_layers"' EXIT
printf '%s@%s\n' "$repo" "$digest" > "$next"
cat "$scratch/layers" > "$next_layers"
chmod 0644 "$next" "$next_layers"
mv -f -- "$next_layers" IMAGE.layers
mv -f -- "$next" IMAGE
printf 'Verified %s@%s (linux/amd64, linux/arm64)\n' "$repo" "$digest"
