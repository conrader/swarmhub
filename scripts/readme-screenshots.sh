#!/bin/bash
# Renders the app screens in the README and the guide, dark and light, and copies them into docs/screenshots.
# Needs a built app; everything it draws is sample content (HeadlessPolishShots.readme, HeadlessHerdrShots).
#
#   swift build -c release --product AgentApp
#   scripts/readme-screenshots.sh .build/release/AgentApp
#
# With no argument it uses the installed app. Look at every picture before you commit it.
set -euo pipefail

app="${1:-/Applications/SwarmHub.app/Contents/MacOS/AgentApp}"
root="$(cd "$(dirname "$0")/.." && pwd)"
[ -x "$app" ] || { echo "No app at $app. Build it, or pass the path of AgentApp." >&2; exit 66; }

# The renderer refuses a folder inside the repository.
shots="$(mktemp -d "${TMPDIR:-/tmp}/swarmhub-readme.XXXXXX")"

# <rendered name> <name in docs/screenshots>
pairs="readme-workspace workspace
readme-chat-main-bot chat-main-bot
readme-chat-steps chat-steps
readme-chat-waking chat-waking
readme-helpers-sidebar helpers-sidebar
readme-helper-view helper-view
readme-approvals approvals
herdr-projects-settings projects
herdr-library-overview-needs-sync skills
herdr-library-list-all skills-library
herdr-w1-where setup-where
herdr-w3-main-bot setup-main-bot"

for look in dark light; do
  flag=""; [ "$look" = light ] && flag="--light"
  # shellcheck disable=SC2086
  "$app" --render-setup "$shots/$look" --only readme $flag
  # shellcheck disable=SC2086
  "$app" --render-setup "$shots/$look" --only herdr $flag
  while read -r from to; do
    [ -s "$shots/$look/$from.png" ] || { echo "Missing: $look/$from.png" >&2; exit 1; }
    cp "$shots/$look/$from.png" "$root/docs/screenshots/$look/$to.png"
  done <<< "$pairs"
done
echo "Updated docs/screenshots. Every rendered screen is in $shots."
