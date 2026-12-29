"""Check Docker selection using a prebuilt candidate and a scratch home.

Run with python3 tests/browser_docker_selection_smoke.py /path/to/candidate.
Only the browser setup CLI and a synthetic Unix socket HTTP service run.
"""

import hashlib
import json
from pathlib import Path
import socketserver
import subprocess
import sys
import tempfile
from threading import Thread


class FakeAPI(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

    def __init__(self, path, identity, trace):
        self.identity = identity
        self.trace = trace
        self.replace_on_ready = None
        self.infos = 0
        super().__init__(str(path), FakeRequest)


class FakeRequest(socketserver.StreamRequestHandler):
    def handle(self):
        for line in self.rfile:
            method, path, _ = line.split()
            for header in self.rfile:
                if header == b"\r\n":
                    break
            else:
                return
            if (method, path) == (b"GET", b"/info"):
                self.server.infos += 1
                body = json.dumps({
                    "ID": self.server.identity,
                    "SecurityOptions": [],
                    "NCPU": 2,
                }).encode()
                if self.server.identity == "approved":
                    self.wfile.write(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    self.wfile.write(f"{len(body):x}\r\n".encode() + body + b"\r\n0\r\n\r\n")
                    continue
            else:
                with self.server.trace.open("a") as out:
                    print(self.server.identity, method.decode(), path.decode(), file=out)
                if path == b"/ready" and self.server.replace_on_ready is not None:
                    replacement, selected = self.server.replace_on_ready
                    self.server.replace_on_ready = None
                    replacement.replace(selected)
                body = b"{}"
            self.wfile.write(f"HTTP/1.1 200 OK\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body)


def main(candidate):
    with tempfile.TemporaryDirectory(prefix="sh-docker-smoke-", dir="/tmp") as directory:
        home = Path(directory)
        selected = home / "approved.sock"
        replacement = home / "replacement.sock"
        trace = home / "api-trace"
        with FakeAPI(selected, "approved", trace) as approved, FakeAPI(replacement, "replacement", trace) as other:
            threads = [Thread(target=server.serve_forever) for server in (approved, other)]
            for thread in threads:
                thread.start()
            try:
                smoke(candidate, home, approved, selected, replacement, trace)
            finally:
                for server in (approved, other):
                    server.shutdown()
                for thread in threads:
                    thread.join()


def smoke(candidate, home, approved, selected, replacement, api_trace):
    tools = home / "terminal-tools"
    tools.mkdir()
    (home / "docker-auth").mkdir()
    (home / "docker-auth/config.json").write_text('{"auths":{"marker":"secret-fixture"}}')
    (home / "context-host").write_text(f"unix://{selected}\n")
    fake = tools / "docker"
    fake.write_text(r"""#!/bin/sh
set -eu
test "$DOCKER_CONFIG" = "$HOME/docker-auth"
test -z "${DOCKER_TLS_VERIFY+x}" && test -z "${DOCKER_CERT_PATH+x}"
case "$1" in
context)
    test "$DOCKER_CONTEXT" = work && test -z "${DOCKER_HOST+x}"
    printf 'work\n%s\nfalse\n{}\n' "$(cat "$HOME/context-host")"
    ;;
image|pull|ps)
    test -z "${DOCKER_CONTEXT+x}"
    case "$DOCKER_HOST" in unix:///tmp/sh-docker-*/api.sock) ;; *) exit 98 ;; esac
    printf '%s\n' "$1" >> "$HOME/trace"
    exec /usr/bin/python3 - "$1" <<'PYCLI'
import os
from pathlib import Path
import socket
import sys

action = sys.argv[1]
method = 'POST' if action == 'pull' else 'GET'
proxy = os.environ['DOCKER_HOST'].removeprefix('unix://')

def request(conn, reply, method, path):
    conn.sendall(f'{method} /{path} HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\n\r\n'.encode())
    if not reply.readline().startswith(b'HTTP/1.1 200 '):
        return False
    headers = {}
    for line in reply:
        if line == b'\r\n':
            return len(reply.read(int(headers[b'content-length']))) == int(headers[b'content-length'])
        key, value = line.split(b':', 1)
        headers[key.lower()] = value.strip()
    return False

def send(ready=False):
    try:
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(12)
            conn.connect(proxy)
            with conn.makefile('rb') as reply:
                return (
                    (not ready or request(conn, reply, 'GET', 'ready'))
                    and request(conn, reply, method, action)
                )
    except (BrokenPipeError, ConnectionResetError):
        return False

race = (Path.home() / 'retry-pull').exists()
retry = race and action == 'pull'
if not send(ready=retry) or (retry and not send()):
    sys.exit('Docker command refused by fixture transport')
if race and action == 'image':
    sys.exit('no such image')
PYCLI
    ;;
*) exit 99 ;;
esac
""")
    fake.chmod(0o700)
    service_env = {"HOME": str(home), "PATH": "/usr/bin:/bin", "SWARMHUB_SERVICE_PATH": "/usr/bin:/bin"}
    terminal_env = {
        **service_env,
        "SWARMHUB_SERVICE_PATH": f"{tools}:/usr/bin:/bin",
        "DOCKER_CONFIG": str(home / "docker-auth"),
        "DOCKER_CONTEXT": "competing",
        "DOCKER_HOST": "unix:///competing.sock",
    }

    def browser(env, *args, ok=True):
        result = subprocess.run(
            [str(candidate), "service", "browser", *args, "--json"],
            env=env, capture_output=True, text=True, timeout=20,
        )
        assert (result.returncode == 0) == ok, (result.stdout, result.stderr)
        assert "secret-fixture" not in result.stdout + result.stderr
        return json.loads(result.stdout)

    refused = browser(terminal_env, "enable", "--docker-context", "work", ok=False)
    assert "--allow-rootful" in refused["error"]
    saved = home / ".local/state/swarmhub-herdr/browser-box.json"
    assert not saved.exists()
    assert browser(terminal_env, "enable", "--docker-context", "work", "--allow-rootful")["isolates"] is True
    settings = json.loads(saved.read_text())
    assert settings["rootful_ok"] and settings["daemon"]
    assert settings["docker"] == {
        "program": str(fake), "config": str(home / "docker-auth"),
        "context": "work", "host": f"unix://{selected}",
    }
    assert saved.stat().st_mode & 0o777 == 0o600
    assert "secret-fixture" not in saved.read_text()
    # A fresh service-like process can find the saved CLI and context without the terminal's PATH.
    assert browser(service_env, "status")["isolates"] is True
    assert browser({**service_env, "DOCKER_TLS_VERIFY": "1"}, "status")["isolates"] is True

    # The identity comes from the daemon's socket; the fake CLI has no `info`.
    approved.identity = "replacement"
    mismatch = browser(service_env, "status")["isolates"]
    assert "has changed" in mismatch and "replacement" not in mismatch
    assert browser(terminal_env, "status")["isolates"] == mismatch
    approved.identity = "approved"

    trace, infos = (home / "trace").read_text(), approved.infos
    (home / "context-host").write_text("unix:///retargeted.sock\n")
    refused = browser(service_env, "status")["isolates"]
    assert "context endpoint has changed" in refused and "retargeted.sock" not in refused
    assert ((home / "trace").read_text(), approved.infos) == (trace, infos), "retargeting must be refused before info"
    assert json.loads(saved.read_text()) == settings
    # The saved socket remains usable for cleanup after the context was edited.
    disabled = browser(service_env, "disable")
    assert disabled["enabled"] is False
    assert "context endpoint has changed" in disabled["isolates"]
    # Discovery and the binding check, then once more on the connection of `ps` itself.
    assert (home / "trace").read_text() == trace + "ps\n" and approved.infos >= infos + 3
    assert json.loads(saved.read_text())["docker"] == settings["docker"]

    (home / "context-host").write_text(f"unix://{selected}\n")
    # An older TCP binding cannot be overwritten by explicitly choosing local Docker.
    legacy = home / "legacy-state"
    legacy.mkdir()
    old_id = hashlib.sha256(b"default\0tcp://legacy:2376\0legacy\0false").hexdigest()
    legacy_config = {"enabled": False, "runtime": "Docker", "rootful_ok": True, "daemon": old_id}
    legacy_file = legacy / "browser-box.json"
    legacy_file.write_text(json.dumps(legacy_config))
    legacy_env = {**terminal_env, "SWARMHUB_DATA_DIR": str(legacy)}
    recovery = browser({**service_env, "SWARMHUB_DATA_DIR": str(legacy)}, "status")
    assert recovery["legacy_recovery"] is True and recovery["install"] is None
    assert recovery["workspace_data"] == str(legacy)
    assert "last server binary" in recovery["isolates"]
    refused = browser(legacy_env, "enable", "--docker-context", "work", "--allow-rootful", ok=False)
    assert "last server binary" in refused["error"]
    assert json.loads(legacy_file.read_text()) == legacy_config
    # GET /ready reaches the original daemon only after the proxy verifies its
    # stream. The fixture replaces the pathname before answering that GET.
    # The following POST stays on the verified stream; a reconnect is refused.
    (home / "retry-pull").touch()
    approved.replace_on_ready = replacement, selected
    api_trace.write_text("")
    browser(terminal_env, "enable", "--docker-context", "work", "--allow-rootful", ok=False)
    assert api_trace.read_text().splitlines() == ["approved GET /image", "approved GET /ready", "approved POST /pull"]
    assert json.loads(saved.read_text()) == {**settings, "enabled": False}
    browser(terminal_env, "enable", "--docker-context", "work", "--allow-rootful", ok=False)
    assert api_trace.read_text().splitlines() == ["approved GET /image", "approved GET /ready", "approved POST /pull"]
    print("Docker browser selection and socket replacement smoke: ok")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(Path(sys.argv[1]).resolve(strict=True))
