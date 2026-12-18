#!/usr/bin/env python3
"""Reproducible end-to-end latency benchmark for SwarmHub / HerdrWorkspace.

Measures wall-clock milliseconds from POST /api/bots/{bot}/messages to:
  1. HTTP 202 Accepted (t_post_ack_ms)
  2. Queue-to-dispatch (queue_to_dispatch_ms from server)
  3. First live SSE draft / draft_append event (t_first_draft_ms)
  4. First committed journal reply (t_first_reply_ms)

Supports BOTH:
  - idle: sends one prompt to an idle bot and measures full pipeline latency.
  - mid-turn: sends a work prompt (e.g. a 10s tool command) and 1.0s later sends
    a second human question while the bot is busy, measuring mid-turn latency.

Safety:
  - Requires explicit --bot <id> and --url <url> (plus --token or SWARMHUB_TOKEN).
  - Use a scratch/test bot; pass --dry-run to print planned requests without sending.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid


def http_json(url: str, token: str | None, method: str = "GET", body: dict | None = None, timeout: float = 15.0) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {exc.code} for {method} {url}: {raw[:400]}") from exc


def find_live_agent(base_url: str, token: str | None, bot_id: str) -> dict | None:
    _, ws = http_json(f"{base_url}/api/workspace", token)
    bot_lower = bot_id.lower()
    for agent in ws.get("agents", []):
        if agent.get("state") == "live" and str(agent.get("bot", "")).lower() == bot_lower:
            return agent
    return None


def watch_sse_for_draft(
    base_url: str,
    token: str | None,
    address: str,
    created_ms: int,
    t0: float,
    stop_event: threading.Event,
    result: dict,
) -> None:
    url = f"{base_url}/api/agents/{address}/{created_ms}/events"
    headers = {"Accept": "text/event-stream"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            event_name = None
            for raw_line in resp:
                if stop_event.is_set():
                    break
                line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                if line.startswith("event:"):
                    event_name = line.split(":", 1)[1].strip()
                elif line.startswith("data:"):
                    payload_str = line.split(":", 1)[1].strip()
                    if event_name in ("draft", "draft_append", "draft_delta") and result.get("first_draft_ms") is None:
                        try:
                            payload = json.loads(payload_str)
                        except Exception:
                            payload = None
                        text = payload.get("text") if isinstance(payload, dict) else None
                        if text and text.strip():
                            result["first_draft_ms"] = round((time.monotonic() - t0) * 1000.0, 1)
                            result["first_draft_preview"] = text.strip()[:120]
    except Exception as exc:
        result.setdefault("sse_error", str(exc))


def measure_message(
    base_url: str,
    token: str | None,
    bot_id: str,
    text: str,
    timeout_s: float,
    queue_only: bool = False,
) -> dict:
    client_id = str(uuid.uuid4())
    agent = find_live_agent(base_url, token, bot_id)
    sse_result: dict = {}
    stop_sse = threading.Event()
    t0 = time.monotonic()

    sse_thread = None
    if agent:
        sse_thread = threading.Thread(
            target=watch_sse_for_draft,
            args=(base_url, token, agent["address"], int(agent["created_ms"]), t0, stop_sse, sse_result),
            daemon=True,
        )
        sse_thread.start()

    payload = {"text": text, "client_message_id": client_id}
    if queue_only:
        payload["queue_only"] = True
    status_code, ack = http_json(f"{base_url}/api/bots/{bot_id}/messages", token, method="POST", body=payload)
    t_post_ack_ms = round((time.monotonic() - t0) * 1000.0, 1)
    task_id = ack["task_id"]

    deadline = t0 + timeout_s
    first_reply_ms = None
    queue_to_dispatch_ms = None
    server_first_reply_ms = None
    last_state = None
    last_detail = None

    while time.monotonic() < deadline:
        _, st = http_json(f"{base_url}/api/bots/{bot_id}/messages/{task_id}", token)
        last_state = st.get("state")
        last_detail = st.get("detail")
        if queue_to_dispatch_ms is None and st.get("queue_to_dispatch_ms") is not None:
            queue_to_dispatch_ms = st["queue_to_dispatch_ms"]
        if st.get("first_reply_ms") is not None:
            server_first_reply_ms = st["first_reply_ms"]
            first_reply_ms = round((time.monotonic() - t0) * 1000.0, 1)
            break
        if last_state == "not_sent":
            break
        time.sleep(0.2)

    stop_sse.set()
    if sse_thread:
        sse_thread.join(timeout=1.0)

    return {
        "task_id": task_id,
        "http_status": status_code,
        "state": last_state,
        "detail": last_detail,
        "t_post_ack_ms": t_post_ack_ms,
        "queue_to_dispatch_ms": queue_to_dispatch_ms,
        "t_first_draft_ms": sse_result.get("first_draft_ms"),
        "first_draft_preview": sse_result.get("first_draft_preview"),
        "t_first_reply_ms": first_reply_ms,
        "server_first_reply_ms": server_first_reply_ms,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Measure SwarmHub end-to-end answer latency (idle & mid-turn).")
    parser.add_argument("--url", required=True, help="HerdrWorkspace base URL, e.g. http://127.0.0.1:7777")
    parser.add_argument("--bot", required=True, help="Target scratch/test bot UUID")
    parser.add_argument("--token", default=os.environ.get("SWARMHUB_TOKEN"), help="Bearer token (or SWARMHUB_TOKEN env)")
    parser.add_argument("--mode", choices=["idle", "mid-turn", "both"], default="both")
    parser.add_argument("--timeout", type=float, default=90.0, help="Per-message timeout in seconds")
    parser.add_argument("--mid-turn-delay", type=float, default=1.0, help="Seconds after busy prompt before sending human follow-up")
    parser.add_argument("--dry-run", action="store_true", help="Print planned benchmark steps without sending")
    args = parser.parse_args()

    base_url = args.url.rstrip("/")
    if args.dry_run:
        print(json.dumps({
            "dry_run": True,
            "url": base_url,
            "bot": args.bot,
            "mode": args.mode,
            "timeout_s": args.timeout,
            "mid_turn_delay_s": args.mid_turn_delay,
        }, indent=2))
        return 0

    report: dict = {"url": base_url, "bot": args.bot, "results": {}}

    if args.mode in ("idle", "both"):
        report["results"]["idle"] = measure_message(
            base_url,
            args.token,
            args.bot,
            "Latency check (idle): reply with just 'ok-idle'.",
            args.timeout,
        )

    if args.mode in ("mid-turn", "both"):
        busy_client = str(uuid.uuid4())
        _, busy_ack = http_json(
            f"{base_url}/api/bots/{args.bot}/messages",
            args.token,
            method="POST",
            body={
                "text": "Run `sleep 12 && echo done` via shell and report when done.",
                "client_message_id": busy_client,
            },
        )
        time.sleep(args.mid_turn_delay)
        followup = measure_message(
            base_url,
            args.token,
            args.bot,
            "Latency check (mid-turn): quick status — reply with just 'ok-midturn'.",
            args.timeout,
        )
        report["results"]["mid_turn"] = {
            "busy_task_id": busy_ack["task_id"],
            "followup": followup,
        }

    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
