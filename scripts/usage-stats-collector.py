#!/usr/bin/env python3
"""Minimal zero-IP, zero-cookie anonymous aggregate stats collector for SwarmHub.

Designed to sit behind nginx with `access_log off` and stripped client IP headers
(see docs/usage-stats-nginx.conf). Stores ONLY daily aggregate counters in SQLite;
never logs IP addresses, user agents, cookies, or raw request payloads.

Endpoints:
  POST /v1/usage-statistics   — Opt-in daily Mac app counts
  POST /v1/web-events         — Cookieless website pageview / download counts
  GET  /v1/health             — Local health check
"""

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import re
import sqlite3
from datetime import datetime, timezone

BIND = os.environ.get("SWARMHUB_STATS_BIND", "127.0.0.1")
PORT = int(os.environ.get("SWARMHUB_STATS_PORT", "8766"))
DB_PATH = os.environ.get("SWARMHUB_STATS_DB", "/var/lib/swarmhub-stats/stats.sqlite3")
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


CONN = init_db(DB_PATH)


def record_app_ping(data):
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

    with CONN:
        CONN.execute("""
            INSERT INTO daily_app_pings (day, app_version, macos, arch, pings, remote_servers, goal_users, total_bots)
            VALUES (?, ?, ?, ?, 1, ?, ?, ?)
            ON CONFLICT(day, app_version, macos, arch) DO UPDATE SET
                pings = pings + 1,
                remote_servers = remote_servers + excluded.remote_servers,
                goal_users = goal_users + excluded.goal_users,
                total_bots = total_bots + excluded.total_bots
        """, (day, app_version, macos, arch, has_remote, uses_goals, bot_count))
        for p in set(providers):
            CONN.execute("""
                INSERT INTO daily_providers (day, provider, pings) VALUES (?, ?, 1)
                ON CONFLICT(day, provider) DO UPDATE SET pings = pings + 1
            """, (day, p))


def record_web_event(data):
    day = datetime.now(timezone.utc).strftime("%Y-%m-%d")
    path = str(data.get("path", "/"))
    event = str(data.get("event", ""))
    version = str(data.get("version", ""))[:32]
    if not PATH_RE.match(path) or event not in ALLOWED_WEB_EVENTS:
        raise ValueError("invalid web event")
    if version and not VER_RE.match(version):
        version = ""
    with CONN:
        CONN.execute("""
            INSERT INTO daily_web_events (day, path, event, version, count) VALUES (?, ?, ?, ?, 1)
            ON CONFLICT(day, path, event, version) DO UPDATE SET count = count + 1
        """, (day, path, event, version))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        return  # Never log client IPs or request metadata.

    def _cors_headers(self):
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
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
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
                record_app_ping(data)
            elif self.path == "/v1/web-events":
                record_web_event(data)
            else:
                self.send_response(404)
                self.end_headers()
                return
        except Exception:
            self.send_response(400)
            self._cors_headers()
            self.end_headers()
            return
        self.send_response(204)
        self._cors_headers()
        self.end_headers()


if __name__ == "__main__":
    HTTPServer((BIND, PORT), Handler).serve_forever()
