#!/usr/bin/env python3
from __future__ import annotations

import contextlib
import http.server
import importlib.util
import io
import json
from pathlib import Path
import threading
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/live-consistency-check.py"
spec = importlib.util.spec_from_file_location("live_consistency_check", SCRIPT)
consistency = importlib.util.module_from_spec(spec)
spec.loader.exec_module(consistency)

TEST_TOKEN = "test-workspace-token"


class _MockWorkspaceServer:
    def __init__(self, responses: dict[str, tuple[int, dict]]):
        self.responses = responses
        self.requests: list[tuple[str, str | None]] = []

        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                auth = self.headers.get("Authorization")
                outer.requests.append((self.path, auth))
                if auth != f"Bearer {TEST_TOKEN}":
                    self._send_json(401, {"error": "unauthorized"})
                    return
                status, body = outer.responses.get(self.path, (404, {"error": "not found"}))
                self._send_json(status, body)

            def _send_json(self, status: int, body: dict) -> None:
                raw = json.dumps(body).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                pass

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        host, port = self._httpd.server_address
        return f"http://{host}:{port}"

    def __enter__(self) -> "_MockWorkspaceServer":
        self._thread.start()
        return self

    def __exit__(self, *args) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


def _healthy_anomalies(**overrides) -> dict:
    payload = {
        "last_sweep_ms": 1_700_000_000_000,
        "sweep_duration_ms": 3,
        "active": [],
        "recent": [],
        "counts": {
            "active": 0,
            "active_warn": 0,
            "active_critical": 0,
            "recent": 0,
            "total_detected": 0,
            "by_kind": {},
        },
    }
    payload.update(overrides)
    return payload


class LiveConsistencyCheckTests(unittest.TestCase):
    def _run_cli(self, url: str, extra_args: list[str] | None = None) -> tuple[int, dict]:
        buf = io.StringIO()
        argv = ["--url", url, "--token", TEST_TOKEN, "--json"] + (extra_args or [])
        with contextlib.redirect_stdout(buf):
            code = consistency.main(argv)
        return code, json.loads(buf.getvalue())

    def test_healthy_workspace_passes(self) -> None:
        responses = {
            "/api/update": (200, {"ok": True}),
            "/api/metrics/live-anomalies": (200, _healthy_anomalies()),
            "/api/integrations/github/accounts": (200, {"accounts": []}),
        }
        with _MockWorkspaceServer(responses) as srv:
            code, summary = self._run_cli(srv.url)
        self.assertEqual(code, 0)
        self.assertTrue(summary["ok"])
        anomalies = next(c for c in summary["checks"] if c["name"] == "live_anomalies")
        self.assertTrue(anomalies["passed"])
        self.assertEqual(anomalies["last_sweep_ms"], 1_700_000_000_000)

    def test_null_last_sweep_ms_fails_without_false_all_clear(self) -> None:
        responses = {
            "/api/update": (200, {"ok": True}),
            "/api/metrics/live-anomalies": (200, _healthy_anomalies(last_sweep_ms=None)),
            "/api/integrations/github/accounts": (200, {"accounts": []}),
        }
        with _MockWorkspaceServer(responses) as srv:
            code, summary = self._run_cli(srv.url)
        self.assertEqual(code, 1)
        self.assertFalse(summary["ok"])
        anomalies = next(c for c in summary["checks"] if c["name"] == "live_anomalies")
        self.assertFalse(anomalies["passed"])
        self.assertIsNone(anomalies["last_sweep_ms"])
        self.assertIn("last_sweep_ms is null", anomalies["detail"])

    def test_http_503_from_live_anomalies_fails(self) -> None:
        responses = {
            "/api/update": (200, {"ok": True}),
            "/api/metrics/live-anomalies?refresh=1": (
                503,
                {"kind": "watchdog_sweep_failed", "error": "database is locked"},
            ),
            "/api/integrations/github/accounts": (200, {"accounts": []}),
        }
        with _MockWorkspaceServer(responses) as srv:
            code, summary = self._run_cli(srv.url, ["--refresh"])
        self.assertEqual(code, 1)
        self.assertFalse(summary["ok"])
        anomalies = next(c for c in summary["checks"] if c["name"] == "live_anomalies")
        self.assertFalse(anomalies["passed"])
        self.assertEqual(anomalies["status"], 503)

    def test_active_critical_anomaly_fails_while_warn_only_passes(self) -> None:
        warn_payload = _healthy_anomalies(
            active=[{"kind": "long_person_wait", "severity": "warn"}],
            counts={"active": 1, "active_warn": 1, "active_critical": 0},
        )
        crit_payload = _healthy_anomalies(
            active=[{"kind": "stuck_user_turn", "severity": "critical"}],
            counts={"active": 1, "active_warn": 0, "active_critical": 1},
        )
        with _MockWorkspaceServer(
            {
                "/api/update": (200, {"ok": True}),
                "/api/metrics/live-anomalies": (200, warn_payload),
                "/api/integrations/github/accounts": (200, {"accounts": []}),
            }
        ) as srv:
            code, summary = self._run_cli(srv.url)
        self.assertEqual(code, 0)
        self.assertTrue(summary["ok"])

        with _MockWorkspaceServer(
            {
                "/api/update": (200, {"ok": True}),
                "/api/metrics/live-anomalies": (200, crit_payload),
                "/api/integrations/github/accounts": (200, {"accounts": []}),
            }
        ) as srv:
            code, summary = self._run_cli(srv.url)
        self.assertEqual(code, 1)
        self.assertFalse(summary["ok"])

    def test_reports_server_stall_delivery_delay_and_browser_box_hang(self) -> None:
        warn_payload = _healthy_anomalies(
            active=[
                {
                    "kind": "server_stall",
                    "key": "api:GET /api/bots",
                    "severity": "warn",
                    "subject": "GET /api/bots",
                    "detail": "API request GET /api/bots took 750ms",
                },
                {
                    "kind": "delivery_delay",
                    "key": "outbox:42",
                    "severity": "warn",
                    "subject": "bot:alpha outbox:42",
                    "detail": "Unblocked bot_outbox #42 waited 25s",
                },
                {
                    "kind": "browser_box_hang",
                    "key": "browser_box:alpha:browser_snapshot",
                    "severity": "warn",
                    "subject": "bot:alpha browser_snapshot",
                    "detail": "Browser Box operation took 6500ms",
                },
            ],
            counts={
                "active": 3,
                "active_warn": 3,
                "active_critical": 0,
                "recent": 3,
                "total_detected": 3,
                "by_kind": {
                    "server_stall": 1,
                    "delivery_delay": 1,
                    "browser_box_hang": 1,
                },
            },
        )
        with _MockWorkspaceServer(
            {
                "/api/update": (200, {"ok": True}),
                "/api/metrics/live-anomalies": (200, warn_payload),
                "/api/integrations/github/accounts": (200, {"accounts": []}),
            }
        ) as srv:
            code, summary = self._run_cli(srv.url)
        self.assertEqual(code, 0)
        self.assertTrue(summary["ok"])
        anomalies = next(c for c in summary["checks"] if c["name"] == "live_anomalies")
        self.assertEqual(anomalies["active_warn"], 3)
        self.assertEqual(anomalies["active_critical"], 0)
        self.assertEqual(anomalies["by_kind"]["server_stall"], 1)
        self.assertEqual(anomalies["by_kind"]["delivery_delay"], 1)
        self.assertEqual(anomalies["by_kind"]["browser_box_hang"], 1)
        self.assertIn("browser_box_hang", anomalies["detail"])
        self.assertIn("delivery_delay", anomalies["detail"])
        self.assertIn("server_stall", anomalies["detail"])

        crit_payload = _healthy_anomalies(
            active=[
                {
                    "kind": "server_stall",
                    "key": "sqlite:bots_write_hold",
                    "severity": "critical",
                    "subject": "sqlite:bots_write_hold",
                    "detail": "SQLite writer bots_write_hold stalled 2500ms",
                },
                {
                    "kind": "delivery_delay",
                    "key": "person_pending:7",
                    "severity": "critical",
                    "subject": "bot:alpha task:99",
                    "detail": "Unblocked person_pending #7 waited 120s",
                },
                {
                    "kind": "browser_box_hang",
                    "key": "browser_box:alpha:ticket",
                    "severity": "critical",
                    "subject": "bot:alpha ticket",
                    "detail": "Browser Box operation took 16000ms",
                },
            ],
            counts={
                "active": 3,
                "active_warn": 0,
                "active_critical": 3,
                "recent": 3,
                "total_detected": 3,
                "by_kind": {
                    "server_stall": 1,
                    "delivery_delay": 1,
                    "browser_box_hang": 1,
                },
            },
        )
        with _MockWorkspaceServer(
            {
                "/api/update": (200, {"ok": True}),
                "/api/metrics/live-anomalies": (200, crit_payload),
                "/api/integrations/github/accounts": (200, {"accounts": []}),
            }
        ) as srv:
            code, summary = self._run_cli(srv.url)
        self.assertEqual(code, 1)
        self.assertFalse(summary["ok"])
        anomalies = next(c for c in summary["checks"] if c["name"] == "live_anomalies")
        self.assertFalse(anomalies["passed"])
        self.assertEqual(anomalies["active_critical"], 3)
        self.assertIn("browser_box_hang", anomalies["detail"])
        self.assertIn("delivery_delay", anomalies["detail"])
        self.assertIn("server_stall", anomalies["detail"])


if __name__ == "__main__":
    unittest.main()
