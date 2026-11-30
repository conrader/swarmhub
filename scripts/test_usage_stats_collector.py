import http.client
import importlib.util
import json
import os
from concurrent.futures import Future
from contextlib import closing, redirect_stderr
from datetime import datetime, timedelta, timezone
from io import StringIO
from pathlib import Path
import sqlite3
import tempfile
from threading import Thread
import unittest
from unittest.mock import Mock, patch


SCRIPT = Path(__file__).with_name("usage-stats-collector.py")
API = "/v1/public-stats"
NOW = datetime(2026, 1, 10, 2, 30, tzinfo=timezone.utc)


def day(offset=0):
    return (NOW.date() + timedelta(days=offset)).isoformat()


def ping(**changes):
    return dict({
        "schema": 1, "day": day(), "app_version": "2", "macos": "15",
        "arch": "arm64", "bot_count": 2, "has_remote_server": True,
        "uses_goals": False, "providers": ["codex", "codex", "other"],
    }, **changes)


class PublicStatsTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.db_path = str(Path(directory.name) / "stats #1.sqlite3")
        spec = importlib.util.spec_from_file_location("collector", SCRIPT)
        self.collector = importlib.util.module_from_spec(spec)
        with patch.dict(os.environ, SWARMHUB_STATS_DB=self.db_path):
            spec.loader.exec_module(self.collector)
        self.collector.datetime = Mock(wraps=datetime)
        self.collector.datetime.now.return_value = NOW
        ready = Future()

        def serve():
            try:
                with self.collector.StatsServer(("127.0.0.1", 0), self.collector.DB_PATH) as server:
                    ready.set_result(server)
                    server.serve_forever(poll_interval=0.01)
            except Exception as exc:
                if ready.done():
                    raise
                ready.set_exception(exc)

        thread = Thread(target=serve, daemon=True)
        thread.start()
        self.server = ready.result(timeout=5)
        self.addCleanup(thread.join, 5)
        self.addCleanup(self.server.shutdown)

    def request(self, method, path, payload=None, headers=None):
        with closing(http.client.HTTPConnection(*self.server.server_address, timeout=5)) as client:
            client.request(method, path, None if payload is None else json.dumps(payload), headers or {})
            response = client.getresponse()
            return response.status, response.headers, response.read()

    def post(self, path, payload):
        status, headers, body = self.request("POST", path, payload)
        self.assertEqual((status, body), (204, b""))
        self.assertEqual(headers["Access-Control-Allow-Origin"], "https://swarmhub.org")

    def stats(self):
        status, headers, body = self.request("GET", API)
        self.assertEqual(status, 200)
        self.assertEqual(headers["Content-Type"], "application/json; charset=utf-8")
        self.assertEqual(headers["Access-Control-Allow-Origin"], "*")
        self.assertEqual(headers["Access-Control-Allow-Methods"], "GET, HEAD, OPTIONS")
        self.assertEqual(headers["Cache-Control"], "public, max-age=60")
        self.assertEqual(headers["X-Content-Type-Options"], "nosniff")
        self.assertNotIn("Set-Cookie", headers)
        return json.loads(body)

    def test_ingestion_and_complete_snapshot(self):
        for path, event, version in [("/", "pageview", ""), ("/", "pageview", ""),
                                     ("/docs", "download", "2"), ("/docs", "download", "2")]:
            self.post("/v1/web-events", dict(path=path, event=event, version=version))
        for data in [ping(), ping(), ping(app_version="1", arch="x86_64", bot_count=8,
                                         uses_goals=True, has_remote_server=False, providers=[]),
                     ping(day=day(-89), providers=["claude"]), ping(day=day(-90))]:
            self.post("/v1/usage-statistics", data)

        with closing(sqlite3.connect(self.db_path)) as db, db:
            db.executemany("INSERT INTO daily_web_events VALUES (?, ?, ?, ?, ?)", [
                (day(-90), "/old", "pageview", "", 100),
                (day(-89), "/docs", "pageview", "", 1),
                (day(-89), "/", "download", "1", 1),
            ])
        self.assertEqual(self.stats(), {
            "generated_at": NOW.isoformat(), "window_days": 90,
            "totals": dict(pageviews=103, downloads=3, app_pings=5, remote_servers=4, goal_users=1),
            "daily_web": [dict(day=day(-89), pageviews=1, downloads=1),
                          dict(day=day(), pageviews=2, downloads=2)],
            "top_pages": [dict(path="/", pageviews=2, downloads=1),
                          dict(path="/docs", pageviews=1, downloads=2)],
            "download_versions": [dict(version="2", downloads=2), dict(version="1", downloads=1)],
            "daily_app": [dict(day=day(-89), pings=1, remote_servers=1, goal_users=0, avg_bots=2.0),
                          dict(day=day(), pings=3, remote_servers=2, goal_users=1, avg_bots=4.0)],
            "app_versions": [dict(app_version="2", pings=3), dict(app_version="1", pings=1)],
            "app_arch": [dict(arch="arm64", pings=3), dict(arch="x86_64", pings=1)],
            "providers": [dict(provider="codex", pings=2), dict(provider="other", pings=2),
                          dict(provider="claude", pings=1)],
        })

    def test_empty_and_missing_database(self):
        data = self.stats()
        self.assertEqual(data["totals"], dict(pageviews=0, downloads=0, app_pings=0,
                                              remote_servers=0, goal_users=0))
        for key in ("daily_web", "top_pages", "download_versions", "daily_app",
                    "app_versions", "app_arch", "providers"):
            self.assertEqual(data[key], [])
        missing = self.db_path + ".missing"
        with self.assertRaises(sqlite3.OperationalError):
            self.collector.public_stats(missing)
        self.assertFalse(Path(missing).exists())

    def test_top_twenty_and_future_day(self):
        with closing(sqlite3.connect(self.db_path)) as db, db:
            for i in range(21):
                version = f"v{i:02d}"
                for event in ("pageview", "download"):
                    db.execute("INSERT INTO daily_web_events VALUES (?, ?, ?, ?, ?)",
                               (day(), "/" + version, event, version, i + 1))
                db.execute("INSERT INTO daily_app_pings VALUES (?, ?, '15', 'arm64', ?, 0, 0, 0)",
                           (day(), version, i + 1))
        self.post("/v1/usage-statistics", ping(day=day(1)))
        data = self.stats()
        versions = [f"v{i:02d}" for i in range(20, 0, -1)]
        self.assertEqual([r["path"] for r in data["top_pages"]], ["/" + v for v in versions])
        self.assertEqual([r["version"] for r in data["download_versions"]], versions)
        self.assertEqual([r["app_version"] for r in data["app_versions"]], versions)
        self.assertEqual([r["day"] for r in data["daily_app"]], [day()])
        self.assertEqual(data["providers"], [])

    def test_cache_ttl(self):
        with patch.object(self.collector, "time") as clock, patch.object(
            self.collector, "public_stats", wraps=self.collector.public_stats
        ) as query:
            clock.monotonic.return_value = 100
            original = self.request("GET", API)[2]
            self.assertEqual(json.loads(original)["totals"]["pageviews"], 0)
            self.post("/v1/web-events", dict(event="pageview", path="/"))
            clock.monotonic.return_value = 129.99
            self.assertEqual(self.request("HEAD", API)[0], 200)
            self.assertEqual(self.request("GET", API)[2], original)
            self.assertEqual(query.call_count, 1)
            clock.monotonic.return_value = 130
            self.assertEqual(self.stats()["totals"]["pageviews"], 1)
            self.assertEqual(query.call_count, 2)

    def test_page_and_head(self):
        for path in ("/", API):
            status, headers, body = self.request("GET", path)
            self.assertEqual(status, 200)
            head_status, head_headers, head_body = self.request("HEAD", path)
            self.assertEqual((head_status, head_body), (200, b""))
            self.assertEqual(int(head_headers["Content-Length"]), len(body))
            for key in ("Content-Type", "Cache-Control", "X-Content-Type-Options",
                        "Content-Security-Policy", "Access-Control-Allow-Origin"):
                self.assertEqual(head_headers.get(key), headers.get(key))
            if path == "/":
                self.assertIn(b"<title>SwarmHub Public Stats</title>", body)
                self.assertEqual(headers["Content-Type"], "text/html; charset=utf-8")
                self.assertEqual(headers["Cache-Control"], "public, max-age=60")
                self.assertEqual(headers["X-Content-Type-Options"], "nosniff")
                self.assertIn("connect-src 'self' https://api.github.com", headers["Content-Security-Policy"])
                self.assertIn("frame-ancestors 'none'", headers["Content-Security-Policy"])
                self.assertNotIn(b"innerHTML", body)

    def test_routing_and_preflight(self):
        self.assertEqual(self.request("GET", "/v1/health")[2].strip(), b'{"ok":true}')
        for method in ("GET", "HEAD", "POST"):
            self.assertEqual(self.request(method, "/unknown")[0], 404)
        for path in ("/", API):
            self.assertIn(self.request("POST", path)[0], (404, 405))
        for path, origin, methods in [
            ("/v1/usage-statistics", "https://swarmhub.org", "POST, OPTIONS"),
            ("/v1/web-events", "https://swarmhub.org", "POST, OPTIONS"),
            (API, "*", "GET, HEAD, OPTIONS"),
        ]:
            status, headers, body = self.request("OPTIONS", path)
            self.assertEqual((status, body), (204, b""))
            self.assertEqual(headers["Access-Control-Allow-Origin"], origin)
            self.assertEqual(headers["Access-Control-Allow-Methods"], methods)

    def test_request_metadata_stays_private(self):
        marker = "private-header-marker"
        with redirect_stderr(StringIO()) as log:
            status, _, _ = self.request("POST", "/v1/web-events", {"event": "pageview"}, {
                "User-Agent": marker, "Cookie": marker, "X-Forwarded-For": marker,
            })
            self.assertEqual(status, 204)
            self.assertNotIn(marker, json.dumps(self.stats()))
            self.assertEqual(self.request("GET", "/" + marker)[0], 404)
        self.assertEqual(log.getvalue(), "")
        with closing(sqlite3.connect(self.db_path)) as db:
            self.assertNotIn(marker, "\n".join(db.iterdump()))


if __name__ == "__main__":
    unittest.main()
