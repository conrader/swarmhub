#!/usr/bin/env python3
"""Read-only E2E smoke check against a running SwarmHub workspace.

Checks:
  1. GET /api/update returns HTTP 200 within the latency budget (<500ms default).
  2. GET /api/metrics/live-anomalies returns HTTP 200 with a completed sweep
     (last_sweep_ms != null) and zero active critical anomalies.
  3. GET /api/integrations/github/accounts returns HTTP 200.

Exits 0 if all checks pass, 1 if any check fails or any critical anomaly is active,
and 2 on usage/configuration errors.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request
from typing import Any


def build_opener() -> urllib.request.OpenerDirector:
    # Bypass ambient HTTP_PROXY/HTTPS_PROXY for direct loopback/LAN workspace checks.
    return urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http_get_json(
    opener: urllib.request.OpenerDirector,
    url: str,
    token: str,
    timeout: float,
) -> tuple[int | None, float, Any, str | None]:
    req = urllib.request.Request(
        url,
        method="GET",
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/json",
        },
    )
    started = time.monotonic()
    try:
        with opener.open(req, timeout=timeout) as resp:
            raw = resp.read()
            elapsed_ms = (time.monotonic() - started) * 1000.0
            status = resp.status
    except urllib.error.HTTPError as err:
        elapsed_ms = (time.monotonic() - started) * 1000.0
        try:
            snippet = err.read(512).decode("utf-8", errors="replace").strip()
        finally:
            err.close()
        return err.code, elapsed_ms, None, f"HTTP {err.code}: {snippet or err.reason}"
    except Exception as err:  # noqa: BLE001
        elapsed_ms = (time.monotonic() - started) * 1000.0
        return None, elapsed_ms, None, str(err)

    try:
        payload = json.loads(raw.decode("utf-8"))
    except Exception as err:  # noqa: BLE001
        return status, elapsed_ms, None, f"invalid JSON: {err}"

    return status, elapsed_ms, payload, None


def run_checks(
    base_url: str,
    token: str,
    update_max_ms: float,
    timeout: float,
    refresh_anomalies: bool,
) -> dict[str, Any]:
    opener = build_opener()
    base = base_url.rstrip("/")
    checks: list[dict[str, Any]] = []

    # 1. GET /api/update (<500ms budget)
    update_url = f"{base}/api/update"
    status, elapsed_ms, _, error = http_get_json(opener, update_url, token, timeout)
    update_ok = error is None and status == 200 and elapsed_ms < update_max_ms
    if error is None and status == 200 and elapsed_ms >= update_max_ms:
        detail = f"slow response: {elapsed_ms:.1f}ms >= {update_max_ms:.0f}ms"
    elif error is not None:
        detail = error
    else:
        detail = f"HTTP {status} in {elapsed_ms:.1f}ms (<{update_max_ms:.0f}ms)"
    checks.append(
        {
            "name": "update",
            "endpoint": "/api/update",
            "passed": update_ok,
            "status": status,
            "latency_ms": round(elapsed_ms, 2),
            "detail": detail,
        }
    )

    # 2. GET /api/metrics/live-anomalies (200 + completed sweep + zero active critical anomalies)
    anomalies_path = "/api/metrics/live-anomalies" + ("?refresh=1" if refresh_anomalies else "")
    status, elapsed_ms, payload, error = http_get_json(
        opener, f"{base}{anomalies_path}", token, timeout
    )
    active_critical = 0
    active_warn = 0
    last_sweep_ms: int | None = None
    active_items: list[dict[str, Any]] = []
    by_kind: dict[str, int] = {}
    if error is None and status == 200 and isinstance(payload, dict):
        active_raw = payload.get("active")
        counts = payload.get("counts")
        raw_last_sweep_ms = payload.get("last_sweep_ms")
        if not isinstance(active_raw, list) or not isinstance(counts, dict):
            anomalies_ok = False
            detail = "unexpected live-anomalies payload shape"
        elif raw_last_sweep_ms is None:
            anomalies_ok = False
            detail = "watchdog has not completed a sweep (last_sweep_ms is null)"
        elif isinstance(raw_last_sweep_ms, bool) or not isinstance(raw_last_sweep_ms, int):
            anomalies_ok = False
            detail = "unexpected last_sweep_ms value in live-anomalies payload"
        else:
            last_sweep_ms = raw_last_sweep_ms
            active_items = [item for item in active_raw if isinstance(item, dict)]
            critical_items = [
                item for item in active_items if item.get("severity") == "critical"
            ]
            warn_items = [
                item for item in active_items if item.get("severity") == "warn"
            ]
            reported_critical = counts.get("active_critical", len(critical_items))
            reported_warn = counts.get("active_warn", len(warn_items))
            raw_by_kind = counts.get("by_kind")
            if isinstance(raw_by_kind, dict):
                by_kind = {
                    str(k): v
                    for k, v in raw_by_kind.items()
                    if isinstance(v, int) and not isinstance(v, bool)
                }
            active_critical = max(
                len(critical_items),
                reported_critical if isinstance(reported_critical, int) else 0,
            )
            active_warn = max(
                len(warn_items),
                reported_warn if isinstance(reported_warn, int) else 0,
            )
            anomalies_ok = active_critical == 0
            if anomalies_ok:
                warn_kinds = ", ".join(
                    sorted({str(item.get("kind", "unknown")) for item in warn_items})
                )
                warn_suffix = f": {warn_kinds}" if warn_kinds else ""
                detail = (
                    f"HTTP 200 in {elapsed_ms:.1f}ms "
                    f"(active_critical=0, active_warn={active_warn}{warn_suffix})"
                )
            else:
                kinds = ", ".join(
                    sorted({str(item.get("kind", "unknown")) for item in critical_items})
                )
                detail = (
                    f"{active_critical} active critical anomaly(ies)"
                    + (f": {kinds}" if kinds else "")
                )
    else:
        anomalies_ok = False
        detail = error or f"HTTP {status}"
    checks.append(
        {
            "name": "live_anomalies",
            "endpoint": anomalies_path,
            "passed": anomalies_ok,
            "status": status,
            "latency_ms": round(elapsed_ms, 2),
            "last_sweep_ms": last_sweep_ms,
            "active_critical": active_critical,
            "active_warn": active_warn,
            "by_kind": by_kind,
            "active": active_items,
            "detail": detail,
        }
    )

    # 3. GET /api/integrations/github/accounts (HTTP 200)
    gh_path = "/api/integrations/github/accounts"
    status, elapsed_ms, _, error = http_get_json(opener, f"{base}{gh_path}", token, timeout)
    gh_ok = error is None and status == 200
    checks.append(
        {
            "name": "github_accounts",
            "endpoint": gh_path,
            "passed": gh_ok,
            "status": status,
            "latency_ms": round(elapsed_ms, 2),
            "detail": error if error is not None else f"HTTP {status} in {elapsed_ms:.1f}ms",
        }
    )

    overall_ok = all(check["passed"] for check in checks)
    return {
        "ok": overall_ok,
        "base_url": base,
        "checks": checks,
    }


def render_table(summary: dict[str, Any]) -> str:
    lines = [
        f"Live consistency check: {'PASS' if summary['ok'] else 'FAIL'} ({summary['base_url']})",
        f"{'CHECK':<18} {'RESULT':<6} {'HTTP':<5} {'LATENCY':>9}  DETAIL",
        "-" * 78,
    ]
    for check in summary["checks"]:
        result = "PASS" if check["passed"] else "FAIL"
        code = str(check["status"]) if check["status"] is not None else "-"
        latency = f"{check['latency_ms']:.1f}ms"
        lines.append(
            f"{check['name']:<18} {result:<6} {code:<5} {latency:>9}  {check['detail']}"
        )
    return "\n".join(lines)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Read-only live consistency smoke check against a SwarmHub workspace."
    )
    parser.add_argument(
        "--url",
        default=os.environ.get("SWARMHUB_URL", "http://127.0.0.1:8787"),
        help="Workspace base URL (default: $SWARMHUB_URL or http://127.0.0.1:8787)",
    )
    parser.add_argument(
        "--token",
        default=(
            os.environ.get("SWARMHUB_ACCESS_TOKEN")
            or os.environ.get("SWARMHUB_TOKEN")
            or ""
        ),
        help="Workspace bearer token (default: $SWARMHUB_ACCESS_TOKEN or $SWARMHUB_TOKEN)",
    )
    parser.add_argument(
        "--update-max-ms",
        type=float,
        default=500.0,
        help="Maximum allowed latency in ms for GET /api/update (default: 500)",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=10.0,
        help="Per-request HTTP timeout in seconds (default: 10)",
    )
    parser.add_argument(
        "--refresh",
        action="store_true",
        help="Pass ?refresh=1 to /api/metrics/live-anomalies",
    )
    parser.add_argument(
        "--format",
        choices=("table", "json"),
        default="table",
        help="Output format (default: table)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Shorthand for --format json",
    )
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    if not args.token:
        print(
            "Error: set SWARMHUB_ACCESS_TOKEN (or pass --token) to authenticate.",
            file=sys.stderr,
        )
        return 2

    summary = run_checks(
        base_url=args.url,
        token=args.token,
        update_max_ms=args.update_max_ms,
        timeout=args.timeout,
        refresh_anomalies=args.refresh,
    )
    output_format = "json" if args.json else args.format
    if output_format == "json":
        print(json.dumps(summary, indent=2))
    else:
        print(render_table(summary))
    return 0 if summary["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
