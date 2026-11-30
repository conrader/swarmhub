#!/usr/bin/env python3
"""Zero-code baseline download report for SwarmHub GitHub Releases.

Usage:
  python3 scripts/release-stats.py              # human-readable table (last 15 releases)
  python3 scripts/release-stats.py --all        # all published releases
  python3 scripts/release-stats.py --json       # machine-readable JSON summary
"""

import argparse
import json
import os
import sys
import urllib.request

REPO = os.environ.get("SWARMHUB_REPO", "conrader/swarmhub")
API = f"https://api.github.com/repos/{REPO}/releases"


def fetch_releases(limit):
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "swarmhub-release-stats/1.0",
    }
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"

    out = []
    page = 1
    while True:
        per_page = 100 if limit is None else min(100, limit - len(out))
        if per_page <= 0:
            break
        req = urllib.request.Request(f"{API}?per_page={per_page}&page={page}", headers=headers)
        with urllib.request.urlopen(req, timeout=20) as resp:
            batch = json.loads(resp.read().decode("utf-8"))
        if not batch:
            break
        for rel in batch:
            if rel.get("draft"):
                continue
            out.append(rel)
            if limit is not None and len(out) >= limit:
                return out
        if len(batch) < per_page:
            break
        page += 1
    return out


def summarize(releases):
    rows = []
    totals = {"mac_app": 0, "workspace_linux": 0, "workspace_macos": 0, "other": 0}
    for rel in releases:
        mac_app = 0
        ws_linux = 0
        ws_macos = 0
        other = 0
        for asset in rel.get("assets", []):
            name = asset.get("name", "")
            cnt = int(asset.get("download_count", 0))
            if name.startswith("SwarmHub-") and name.endswith((".zip", ".dmg")):
                mac_app += cnt
            elif name.startswith("swarmhub-herdr-") and "linux" in name:
                ws_linux += cnt
            elif name.startswith("swarmhub-herdr-") and "macos" in name:
                ws_macos += cnt
            elif not name.endswith((".xml", ".json", ".sig")):
                other += cnt
        totals["mac_app"] += mac_app
        totals["workspace_linux"] += ws_linux
        totals["workspace_macos"] += ws_macos
        totals["other"] += other
        rows.append({
            "tag": rel.get("tag_name", ""),
            "published_at": (rel.get("published_at") or "")[:10],
            "mac_app": mac_app,
            "workspace_macos": ws_macos,
            "workspace_linux": ws_linux,
            "other": other,
        })
    return {"repo": REPO, "release_count": len(rows), "totals": totals, "releases": rows}


def main():
    parser = argparse.ArgumentParser(description="Report SwarmHub GitHub Release download counts.")
    parser.add_argument("--limit", type=int, default=15, help="Number of releases to fetch (default: 15).")
    parser.add_argument("--all", action="store_true", help="Fetch all published releases.")
    parser.add_argument("--json", action="store_true", help="Output JSON.")
    args = parser.parse_args()

    summary = summarize(fetch_releases(None if args.all else args.limit))
    if args.json:
        print(json.dumps(summary, indent=2))
        return

    print(f"SwarmHub Release Downloads ({summary['repo']} — {summary['release_count']} releases)")
    print(f"{'Tag':12s} {'Date':10s} {'Mac App':>9s} {'WS macOS':>10s} {'WS Linux':>10s}")
    print("-" * 56)
    for row in summary["releases"]:
        print(f"{row['tag']:12s} {row['published_at']:10s} {row['mac_app']:9d} {row['workspace_macos']:10d} {row['workspace_linux']:10d}")
    print("-" * 56)
    t = summary["totals"]
    print(f"{'TOTAL':12s} {'':10s} {t['mac_app']:9d} {t['workspace_macos']:10d} {t['workspace_linux']:10d}")


if __name__ == "__main__":
    main()
