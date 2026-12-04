#!/usr/bin/env bash
# Messages per delivery, from SwarmHub's quick-ack log lines:
#   burst rows=<n> outcome=<started|steered|queued|folded|refused> ack=<forwarded|late|none|skipped|failed> ack_ms=<int>
# Usage: scripts/quick-ack-savings.sh [--last 7d] [--from-file FILE]
#   --from-file reads those lines from FILE (or - for stdin) instead of the unified log, for testing.
# Note: sends that skip the hold (reply-to, goals, groups...) are not logged, so rows per delivery slightly overstates the saving.
set -euo pipefail

last=7d
file=
while [ $# -gt 0 ]; do
  case "$1" in
    --last) last="${2:?--last needs a value}"; shift 2 ;;
    --from-file) file="${2:?--from-file needs a path}"; shift 2 ;;
    7d|[0-9]*[smhd]) last="$1"; shift ;;
    *) echo "usage: $0 [--last 7d] [--from-file FILE]" >&2; exit 2 ;;
  esac
done

read_lines() {
  if [ -n "$file" ]; then
    if [ "$file" = - ]; then cat; else cat "$file"; fi
  else
    log show --style compact --predicate 'subsystem == "SwarmHub" AND category == "quick-ack"' --last "$last"
  fi
}

read_lines | { grep -E 'burst rows=[0-9]+ outcome=' || true; } | awk '
{
  rows = 0; outcome = ""; ack = ""; ms = -1
  for (i = 1; i <= NF; i++) {
    if ($i ~ /^rows=/)    { rows = substr($i, 6) + 0 }
    if ($i ~ /^outcome=/) { outcome = substr($i, 9) }
    if ($i ~ /^ack=/)     { ack = substr($i, 5) }
    if ($i ~ /^ack_ms=/)  { ms = substr($i, 8) + 0 }
  }
  bursts++; total += rows; out[outcome]++
  ackn[ack]++
  if (ack == "forwarded" && ms >= 0) vals[++n] = ms
}
function median(a, n,   i, j, t) {
  for (i = 2; i <= n; i++) { t = a[i]; for (j = i - 1; j >= 1 && a[j] > t; j--) a[j+1] = a[j]; a[j+1] = t }
  return n % 2 ? a[(n+1)/2] : (a[n/2] + a[n/2+1]) / 2
}
END {
  if (!bursts) { print "no quick-ack log lines found"; exit 0 }
  deliveries = bursts - out["folded"] - out["refused"]
  printf "bursts: %d\nrows: %d\ndeliveries: %d\n", bursts, total, deliveries
  if (deliveries > 0) printf "rows per delivery: %.2f\n", total / deliveries
  printf "outcomes: started=%d steered=%d queued=%d folded=%d refused=%d\n", out["started"], out["steered"], out["queued"], out["folded"], out["refused"]
  printf "ack: forwarded=%d late=%d failed=%d none=%d skipped=%d\n", ackn["forwarded"], ackn["late"], ackn["failed"], ackn["none"], ackn["skipped"]
  if (n) printf "median ack_ms (forwarded): %.1f\n", median(vals, n); else print "median ack_ms (forwarded): n/a"
}'
