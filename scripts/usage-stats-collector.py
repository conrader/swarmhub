#!/usr/bin/env python3
"""Minimal zero-IP, zero-cookie anonymous aggregate stats collector for SwarmHub.

Designed to sit behind nginx with `access_log off` and stripped client IP headers
(see docs/usage-stats-nginx.conf). Stores ONLY daily aggregate counters in SQLite;
never logs IP addresses, user agents, cookies, or raw request payloads.

Endpoints:
  POST /v1/usage-statistics   — Opt-in daily Mac app counts
  POST /v1/web-events         — Cookieless website pageview / download counts
  GET, HEAD /                 — Public statistics dashboard
  GET, HEAD /v1/public-stats  — Cached aggregate JSON
  GET  /v1/health             — Local health check
"""

from contextlib import closing
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import base64
import hashlib
import json
import os
import re
import sqlite3
import time

BIND = os.environ.get("SWARMHUB_STATS_BIND", "127.0.0.1")
PORT = int(os.environ.get("SWARMHUB_STATS_PORT", "8766"))
DB_PATH = os.environ.get("SWARMHUB_STATS_DB", "/var/lib/swarmhub-stats/stats.sqlite3")
WINDOW_DAYS = 90
CACHE_SECONDS = 30
DASHBOARD = Path(__file__).with_name("public-stats.html")
DASHBOARD_CSP = (
    "default-src 'none'; script-src 'sha256-{script_hash}'; style-src 'unsafe-inline'; "
    "connect-src 'self' https://api.github.com; base-uri 'none'; "
    "form-action 'none'; frame-ancestors 'none'"
)
MAX_BYTES = 16 * 1024
DAY_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
VER_RE = re.compile(r"^[0-9A-Za-z._-]{1,32}$")
PATH_RE = re.compile(r"^/[A-Za-z0-9/_-]{0,64}$")
ALLOWED_PROVIDERS = {"claude", "codex", "gemini", "opencode", "other"}
ALLOWED_ARCH = {"arm64", "x86_64", "other"}
ALLOWED_WEB_EVENTS = {"pageview", "download"}


def init_db(path):
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    conn = sqlite3.connect(path)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.executescript("""
        CREATE TABLE IF NOT EXISTS daily_app_pings (
            day TEXT NOT NULL,
            app_version TEXT NOT NULL,
            macos TEXT NOT NULL,
            arch TEXT NOT NULL,
            pings INTEGER NOT NULL DEFAULT 0,
            remote_servers INTEGER NOT NULL DEFAULT 0,
            goal_users INTEGER NOT NULL DEFAULT 0,
            total_bots INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day, app_version, macos, arch)
        );
        CREATE TABLE IF NOT EXISTS daily_providers (
            day TEXT NOT NULL,
            provider TEXT NOT NULL,
            pings INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day, provider)
        );
        CREATE TABLE IF NOT EXISTS daily_web_events (
            day TEXT NOT NULL,
            path TEXT NOT NULL,
            event TEXT NOT NULL,
            version TEXT NOT NULL,
            count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day, path, event, version)
        );
    """)
    conn.commit()
    return conn


def record_app_ping(conn, data):
    if data.get("schema") != 1:
        raise ValueError("unsupported schema")
    day = str(data.get("day", ""))
    app_version = str(data.get("app_version", ""))
    macos = str(data.get("macos", ""))
    arch = str(data.get("arch", "other"))
    if not DAY_RE.match(day) or not VER_RE.match(app_version) or not VER_RE.match(macos):
        raise ValueError("invalid version/day")
    if arch not in ALLOWED_ARCH:
        arch = "other"
    bot_count = max(0, min(int(data.get("bot_count", 0)), 500))
    has_remote = 1 if data.get("has_remote_server") is True else 0
    uses_goals = 1 if data.get("uses_goals") is True else 0
    providers = [p for p in data.get("providers", []) if isinstance(p, str) and p in ALLOWED_PROVIDERS][:8]

    with conn:
        conn.execute("""
            INSERT INTO daily_app_pings (day, app_version, macos, arch, pings, remote_servers, goal_users, total_bots)
            VALUES (?, ?, ?, ?, 1, ?, ?, ?)
            ON CONFLICT(day, app_version, macos, arch) DO UPDATE SET
                pings = pings + 1,
                remote_servers = remote_servers + excluded.remote_servers,
                goal_users = goal_users + excluded.goal_users,
                total_bots = total_bots + excluded.total_bots
        """, (day, app_version, macos, arch, has_remote, uses_goals, bot_count))
        for p in set(providers):
            conn.execute("""
                INSERT INTO daily_providers (day, provider, pings) VALUES (?, ?, 1)
                ON CONFLICT(day, provider) DO UPDATE SET pings = pings + 1
            """, (day, p))


def record_web_event(conn, data):
    day = datetime.now(timezone.utc).strftime("%Y-%m-%d")
    path = str(data.get("path", "/"))
    event = str(data.get("event", ""))
    version = str(data.get("version", ""))[:32]
    if not PATH_RE.match(path) or event not in ALLOWED_WEB_EVENTS:
        raise ValueError("invalid web event")
    if version and not VER_RE.match(version):
        version = ""
    with conn:
        conn.execute("""
            INSERT INTO daily_web_events (day, path, event, version, count) VALUES (?, ?, ?, ?, 1)
            ON CONFLICT(day, path, event, version) DO UPDATE SET count = count + 1
        """, (day, path, event, version))


def public_stats(db_path):
    now = datetime.now(timezone.utc)
    days = ((now.date() - timedelta(days=WINDOW_DAYS - 1)).isoformat(), now.date().isoformat())
    web_counts = """
        COALESCE(SUM(CASE WHEN event = 'pageview' THEN count ELSE 0 END), 0) AS pageviews,
        COALESCE(SUM(CASE WHEN event = 'download' THEN count ELSE 0 END), 0) AS downloads
    """
    day_range = "WHERE day BETWEEN ? AND ?"
    uri = Path(db_path).resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.row_factory = sqlite3.Row
        db.execute("BEGIN")  # All queries see the same committed counters.

        def rows(sql):
            return [dict(row) for row in db.execute(sql, days)]

        totals = dict(db.execute(f"SELECT {web_counts} FROM daily_web_events").fetchone())
        totals.update(db.execute("""
            SELECT COALESCE(SUM(pings), 0) AS app_pings,
                   COALESCE(SUM(remote_servers), 0) AS remote_servers,
                   COALESCE(SUM(goal_users), 0) AS goal_users FROM daily_app_pings
        """).fetchone())
        return {
            "generated_at": now.isoformat(),
            "window_days": WINDOW_DAYS,
            "totals": totals,
            "daily_web": rows(f"""
                SELECT day, {web_counts} FROM daily_web_events {day_range}
                GROUP BY day ORDER BY day
            """),
            "top_pages": rows(f"""
                SELECT path, {web_counts} FROM daily_web_events {day_range}
                GROUP BY path ORDER BY pageviews DESC, path LIMIT 20
            """),
            "download_versions": rows(f"""
                SELECT version, SUM(count) AS downloads FROM daily_web_events
                {day_range} AND event = 'download'
                GROUP BY version ORDER BY downloads DESC, version LIMIT 20
            """),
            "daily_app": rows(f"""
                SELECT day, SUM(pings) AS pings, SUM(remote_servers) AS remote_servers,
                       SUM(goal_users) AS goal_users,
                       COALESCE(1.0 * SUM(total_bots) / NULLIF(SUM(pings), 0), 0.0) AS avg_bots
                FROM daily_app_pings {day_range} GROUP BY day ORDER BY day
            """),
            "app_versions": rows(f"""
                SELECT app_version, SUM(pings) AS pings FROM daily_app_pings {day_range}
                GROUP BY app_version ORDER BY pings DESC, app_version LIMIT 20
            """),
            "app_arch": rows(f"""
                SELECT arch, SUM(pings) AS pings FROM daily_app_pings {day_range}
                GROUP BY arch ORDER BY pings DESC, arch
            """),
            "providers": rows(f"""
                SELECT provider, SUM(pings) AS pings FROM daily_providers {day_range}
                GROUP BY provider ORDER BY pings DESC, provider
            """),
        }


class StatsServer(HTTPServer):
    def __init__(self, address, db_path):
        self.db_path = db_path
        self.dashboard = DASHBOARD.read_text(encoding="utf-8").encode("utf-8")
        # Permit exactly the dashboard's inline script, including its whitespace.
        script = self.dashboard.split(b"<script>", 1)[1].split(b"</script>", 1)[0]
        digest = base64.b64encode(hashlib.sha256(script).digest()).decode("ascii")
        self.dashboard_csp = DASHBOARD_CSP.format(script_hash=digest)
        self.stats_expires_at = 0
        self.stats_body = None
        self.writer = None
        super().__init__(address, Handler)
        try:
            self.writer = init_db(db_path)
        except Exception:
            super().server_close()
            raise

    def server_close(self):
        if self.writer is not None:
            self.writer.close()
        super().server_close()

    def cached_stats(self):
        # HTTPServer handles one request at a time, including refreshes.
        if self.stats_body is None or time.monotonic() >= self.stats_expires_at:
            self.stats_body = json.dumps(public_stats(self.db_path), separators=(",", ":")).encode()
            self.stats_expires_at = time.monotonic() + CACHE_SECONDS
        return self.stats_body

    def handle_error(self, request, client_address):
        # socketserver's default exception report includes the peer address.
        pass


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        return  # Never log client IPs or request metadata.

    def _cors_headers(self):
        if self.path == "/v1/public-stats":
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
            return
        self.send_header("Access-Control-Allow-Origin", "https://swarmhub.org")
        self.send_header("Access-Control-Allow-Methods", "POST, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "Content-Type")

    def do_OPTIONS(self):
        self.send_response(204)
        self._cors_headers()
        self.end_headers()

    def do_GET(self):
        if self.path == "/v1/health":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"ok":true}\n')
            return
        self._serve_public()

    def do_HEAD(self):
        self._serve_public()

    def _serve_public(self):
        if self.path == "/v1/public-stats":
            try:
                body = self.server.cached_stats()
            except sqlite3.Error:
                self.send_response(503)
                self.send_header("Cache-Control", "no-store")
                self._cors_headers()
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self._cors_headers()
        elif self.path == "/":
            body = self.server.dashboard
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Security-Policy", self.server.dashboard_csp)
            self.send_header("Referrer-Policy", "no-referrer")
        else:
            self.send_response(404)
            self.end_headers()
            return
        self.send_header("Cache-Control", "public, max-age=60")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_POST(self):
        if self.path not in ("/v1/usage-statistics", "/v1/web-events"):
            self.send_response(404)
            self.end_headers()
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self.send_response(400)
            self.end_headers()
            return
        if length <= 0 or length > MAX_BYTES:
            self.send_response(413 if length > MAX_BYTES else 400)
            self.end_headers()
            return
        try:
            data = json.loads(self.rfile.read(length).decode("utf-8"))
            if not isinstance(data, dict):
                raise ValueError("expected json object")
            if self.path == "/v1/usage-statistics":
                record_app_ping(self.server.writer, data)
            else:
                record_web_event(self.server.writer, data)
        except Exception:
            self.send_response(400)
            self._cors_headers()
            self.end_headers()
            return
        self.send_response(204)
        self._cors_headers()
        self.end_headers()


if __name__ == "__main__":
    with StatsServer((BIND, PORT), DB_PATH) as server:
        server.serve_forever()
