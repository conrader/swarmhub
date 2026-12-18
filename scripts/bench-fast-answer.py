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
import socket
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid


def http_json(url: str, token: str | None, method: str = "GET", body: dict | None = None, timeout: float = 15.0) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if method.upper() != "GET":
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme and parsed.netloc:
            headers["Origin"] = f"{parsed.scheme}://{parsed.netloc}"
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=max(1.0, float(timeout))) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {exc.code} for {method} {url}: {raw[:400]}") from exc


def find_live_agent(base_url: str, token: str | None, bot_id: str, timeout: float = 15.0) -> dict | None:
    _, ws = http_json(f"{base_url}/api/workspace", token, timeout=timeout)
    bot_lower = bot_id.lower()
    for agent in ws.get("agents", []):
        if agent.get("state") == "live" and str(agent.get("bot", "")).lower() == bot_lower:
            return agent
    return None


def _close_response(resp) -> None:
    if resp is None:
        return
    try:
        raw = getattr(resp, "fp", None)
        raw_io = getattr(raw, "raw", None)
        sock = getattr(raw_io, "_sock", None)
        if sock is not None:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
    except Exception:
        pass
    try:
        resp.close()
    except Exception:
        pass


def watch_sse_for_draft(
    base_url: str,
    token: str | None,
    address: str,
    created_ms: int,
    timeout_s: float,
    after_busy_task_id: int | None,
    connected: threading.Event,
    stop_event: threading.Event,
    state_lock: threading.Lock,
    state: dict,
    result: dict,
) -> None:
    url = f"{base_url}/api/agents/{address}/{created_ms}/events"
    headers = {"Accept": "text/event-stream"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers)
    ignored_draft_ids: set[str] = set()
    dispatched_task_ids: set[int] = set()
    followup_ready = after_busy_task_id is None

    def handle_event(event_name: str | None, payload_str: str) -> None:
        nonlocal followup_ready
        try:
            payload = json.loads(payload_str)
        except Exception:
            payload = None

        if event_name == "snapshot":
            if isinstance(payload, dict):
                snap_draft = payload.get("draft")
                if isinstance(snap_draft, dict) and isinstance(snap_draft.get("id"), str):
                    ignored_draft_ids.add(snap_draft["id"])
                if after_busy_task_id is not None:
                    history = payload.get("history")
                    items = history.get("items") if isinstance(history, dict) else None
                    if isinstance(items, list):
                        for item in items:
                            if (
                                isinstance(item, dict)
                                and item.get("kind") == "reply"
                                and isinstance(item.get("id"), int)
                                and item["id"] > after_busy_task_id
                                and item.get("detail") != "fast_desk"
                            ):
                                followup_ready = True
                                break
            connected.set()
            return

        if not connected.is_set():
            connected.set()

        if event_name == "history":
            if isinstance(payload, dict) and after_busy_task_id is not None:
                kind = payload.get("kind")
                item_id = payload.get("id")
                if (
                    kind == "reply"
                    and isinstance(item_id, int)
                    and item_id > after_busy_task_id
                    and payload.get("detail") != "fast_desk"
                ):
                    followup_ready = True
                elif (
                    kind == "task"
                    and isinstance(item_id, int)
                    and payload.get("state") in ("sent", "delivered")
                ):
                    dispatched_task_ids.add(item_id)
            return

        if event_name not in ("draft", "draft_append", "draft_delta"):
            return
        if not isinstance(payload, dict):
            return

        draft_id = payload.get("id") if isinstance(payload.get("id"), str) else None
        with state_lock:
            if result.get("first_draft_ms") is not None:
                return
            t0 = state.get("t0")
            task_id = state.get("task_id")
            followup_dispatched = bool(state.get("followup_dispatched"))

        if t0 is None:
            if draft_id is not None:
                ignored_draft_ids.add(draft_id)
            return

        if after_busy_task_id is not None:
            ready = (
                followup_ready
                or followup_dispatched
                or (isinstance(task_id, int) and task_id in dispatched_task_ids)
            )
            is_fast_desk_draft = draft_id is not None and (
                draft_id.startswith("fast-desk") or draft_id.startswith("fast_desk")
            )
            if not ready and not is_fast_desk_draft:
                if draft_id is not None:
                    ignored_draft_ids.add(draft_id)
                return

        if draft_id is not None and draft_id in ignored_draft_ids:
            return

        text = payload.get("text")
        if isinstance(text, str) and text.strip():
            with state_lock:
                if result.get("first_draft_ms") is None:
                    result["first_draft_ms"] = round((time.monotonic() - t0) * 1000.0, 1)
                    if draft_id is not None:
                        result["first_draft_id"] = draft_id
                    result["first_draft_preview"] = text.strip()[:120]

    resp = None
    try:
        resp = urllib.request.urlopen(req, timeout=max(1.0, float(timeout_s)))
        with state_lock:
            if stop_event.is_set():
                close_now = True
            else:
                state["resp"] = resp
                close_now = False
        if close_now:
            _close_response(resp)
            resp = None
            return

        event_name = None
        data_lines: list[str] = []
        for raw_line in resp:
            if stop_event.is_set():
                break
            line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
            if line == "":
                if data_lines:
                    handle_event(event_name, "\n".join(data_lines))
                    data_lines.clear()
                event_name = None
                continue
            if line.startswith(":"):
                continue
            if line.startswith("event:"):
                event_name = line.split(":", 1)[1].strip()
            elif line.startswith("data:"):
                data_lines.append(line.split(":", 1)[1].lstrip(" "))
    except Exception as exc:
        if not stop_event.is_set():
            with state_lock:
                result.setdefault("sse_error", str(exc))
    finally:
        connected.set()
        with state_lock:
            resp_to_close = state.pop("resp", None) or resp
        _close_response(resp_to_close)


def measure_message(
    base_url: str,
    token: str | None,
    bot_id: str,
    text: str,
    timeout_s: float,
    queue_only: bool = False,
    after_busy_task_id: int | None = None,
) -> dict:
    client_id = str(uuid.uuid4())
    req_timeout = min(15.0, max(1.0, float(timeout_s)))
    agent = find_live_agent(base_url, token, bot_id, timeout=req_timeout)
    sse_result: dict = {}
    sse_state: dict = {}
    state_lock = threading.Lock()
    connected = threading.Event()
    stop_sse = threading.Event()

    sse_thread = None
    if agent:
        sse_thread = threading.Thread(
            target=watch_sse_for_draft,
            args=(
                base_url,
                token,
                agent["address"],
                int(agent["created_ms"]),
                timeout_s,
                after_busy_task_id,
                connected,
                stop_sse,
                state_lock,
                sse_state,
                sse_result,
            ),
            daemon=True,
        )
        sse_thread.start()
        connected.wait(timeout=min(5.0, max(1.0, float(timeout_s))))

    t0 = time.monotonic()
    with state_lock:
        sse_state["t0"] = t0

    try:
        payload: dict = {"text": text, "client_message_id": client_id}
        if queue_only:
            payload["queue_only"] = True
        status_code, ack = http_json(
            f"{base_url}/api/bots/{bot_id}/messages",
            token,
            method="POST",
            body=payload,
            timeout=req_timeout,
        )
        t_post_ack_ms = round((time.monotonic() - t0) * 1000.0, 1)
        task_id = ack["task_id"]
        with state_lock:
            sse_state["task_id"] = task_id

        deadline = t0 + timeout_s
        first_reply_ms = None
        queue_to_dispatch_ms = None
        server_first_reply_ms = None
        last_state = None
        last_detail = None

        while time.monotonic() < deadline:
            remaining = max(1.0, min(req_timeout, deadline - time.monotonic()))
            _, st = http_json(f"{base_url}/api/bots/{bot_id}/messages/{task_id}", token, timeout=remaining)
            last_state = st.get("state")
            last_detail = st.get("detail")
            if queue_to_dispatch_ms is None and st.get("queue_to_dispatch_ms") is not None:
                queue_to_dispatch_ms = st["queue_to_dispatch_ms"]
            if queue_to_dispatch_ms is not None or last_state in ("sent", "delivered"):
                with state_lock:
                    sse_state["followup_dispatched"] = True
            if st.get("first_reply_ms") is not None:
                server_first_reply_ms = st["first_reply_ms"]
                first_reply_ms = round((time.monotonic() - t0) * 1000.0, 1)
                break
            if last_state == "not_sent":
                break
            time.sleep(0.2)
    finally:
        stop_sse.set()
        with state_lock:
            resp_to_close = sse_state.get("resp")
        _close_response(resp_to_close)
        if sse_thread:
            sse_thread.join(timeout=2.0)

    with state_lock:
        first_draft_ms = sse_result.get("first_draft_ms")
        first_draft_preview = sse_result.get("first_draft_preview")
        first_draft_id = sse_result.get("first_draft_id")

    out = {
        "task_id": task_id,
        "http_status": status_code,
        "state": last_state,
        "detail": last_detail,
        "t_post_ack_ms": t_post_ack_ms,
        "queue_to_dispatch_ms": queue_to_dispatch_ms,
        "t_first_draft_ms": first_draft_ms,
        "first_draft_preview": first_draft_preview,
        "t_first_reply_ms": first_reply_ms,
        "server_first_reply_ms": server_first_reply_ms,
    }
    if first_draft_id is not None:
        out["first_draft_id"] = first_draft_id
    return out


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
    req_timeout = min(15.0, max(1.0, float(args.timeout)))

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
            timeout=req_timeout,
        )
        time.sleep(args.mid_turn_delay)
        followup = measure_message(
            base_url,
            args.token,
            args.bot,
            "Latency check (mid-turn): quick status — reply with just 'ok-midturn'.",
            args.timeout,
            after_busy_task_id=busy_ack["task_id"],
        )
        report["results"]["mid_turn"] = {
            "busy_task_id": busy_ack["task_id"],
            "followup": followup,
        }

    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
