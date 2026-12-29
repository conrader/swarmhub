#!/usr/bin/env python3
"""End-to-end check of a bot's browser box on a Linux host with Docker (or Podman).

Usage: browser_box_smoke.py /path/to/hc /path/to/swarmhub-herdr

Runs a private Herdr Core and a private bridge (own temp root, token, port and data folder),
turns the browser box on through `service browser enable`, then uses only the public surfaces:
a bot's `mcp-browser`, the `/api/browser-boxes` routes and the desktop WebSocket. For a pre-publication debug run, set SWARMHUB_SMOKE_IMAGE to the job-private native tag.
The normal run uses the image embedded in the bridge.

Prints PASS/FAIL per check and exits non-zero on any FAIL. Everything it created (containers,
networks, volumes, the temp root, its Core and bridge) is removed at the end; the image stays.
"""

import base64
import re
import json
import os
from pathlib import Path
import queue
import secrets
import shutil
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request

PAUSED = "A person has control of the browser; wait and try again."
PATH = "/usr/local/bin:/usr/bin:/bin"
FIXTURE = r'''
import signal, sys
def idle():
    print("\x1b]7501;state=idle\x1b\\", end="", flush=True)
signal.signal(signal.SIGINT, lambda *_: idle())
idle()
for _ in sys.stdin:
    idle()
'''
results = []


def check(name, function):
    try:
        detail = function()
        results.append((name, True))
        print(f"PASS  {name}" + (f"  ({detail})" if detail else ""), flush=True)
    except Exception as error:  # noqa: BLE001 - every failure is reported and the run goes on
        results.append((name, False))
        print(f"FAIL  {name}: {error!r}", flush=True)
        traceback.print_exc(file=sys.stdout)


def until(function, seconds=15, what="the expected state"):
    deadline = time.monotonic() + seconds
    last = None
    while time.monotonic() < deadline:
        last = function()
        if last:
            return last
        time.sleep(0.2)
    raise AssertionError(f"timed out waiting for {what} (last: {last!r})")


def run(*args, timeout=60, env=None, check_ok=False):
    done = subprocess.run(list(args), capture_output=True, text=True, timeout=timeout, env=env)
    if check_ok and done.returncode != 0:
        raise AssertionError(f"{args} failed ({done.returncode}): {done.stderr.strip() or done.stdout.strip()}")
    return done


# MARK: WebSocket (just enough for the desktop relay: binary frames, client masking)

class WebSocket:
    def __init__(self, port, path, origin=True):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=30)
        key = base64.b64encode(secrets.token_bytes(16)).decode()
        host = f"127.0.0.1:{port}"
        lines = [f"GET {path} HTTP/1.1", f"Host: {host}", "Upgrade: websocket", "Connection: Upgrade",
                 f"Sec-WebSocket-Key: {key}", "Sec-WebSocket-Version: 13"]
        if origin:
            lines.append(f"Origin: http://{host}")
        self.sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = self.sock.recv(4096)
            if not chunk:
                break
            head += chunk
        head, _, self.buffer = head.partition(b"\r\n\r\n")
        self.status = int(head.split(b" ", 2)[1]) if head.startswith(b"HTTP/") else 0
        self.data = b""

    def _exact(self, count):
        while len(self.buffer) < count:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("WebSocket closed")
            self.buffer += chunk
        out, self.buffer = self.buffer[:count], self.buffer[count:]
        return out

    def frame(self):
        first, second = self._exact(2)
        opcode, size = first & 0x0F, second & 0x7F
        if size == 126:
            size = struct.unpack("!H", self._exact(2))[0]
        elif size == 127:
            size = struct.unpack("!Q", self._exact(8))[0]
        mask = self._exact(4) if second & 0x80 else None
        payload = self._exact(size)
        if mask:
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        return opcode, payload

    def first_binary(self):
        while True:
            opcode, payload = self.frame()
            if opcode == 0x8:
                raise ConnectionError("WebSocket closed by the bridge")
            if opcode == 0x2:
                return payload

    def read(self, count):
        """`count` bytes of the binary stream (frames joined)."""
        while len(self.data) < count:
            self.data += self.first_binary()
        out, self.data = self.data[:count], self.data[count:]
        return out

    def send(self, data, opcode=0x2):
        mask = secrets.token_bytes(4)
        size = len(data)
        head = bytes([0x80 | opcode])
        if size < 126:
            head += bytes([0x80 | size])
        elif size < 65536:
            head += bytes([0x80 | 126]) + struct.pack("!H", size)
        else:
            head += bytes([0x80 | 127]) + struct.pack("!Q", size)
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def rfb_handshake(self):
        """Completes RFB 3.8 with no authentication; returns the greeting and the screen size."""
        greeting = self.read(12)
        self.send(b"RFB 003.008\n")
        types = self.read(self.read(1)[0])
        assert 1 in types, f"no 'None' security type: {types!r}"
        self.send(b"\x01")
        assert self.read(4) == b"\0\0\0\0", "security result is not OK"
        self.send(b"\x01")  # shared
        width, height = struct.unpack("!HH", self.read(4))
        self.read(16)
        self.read(struct.unpack("!I", self.read(4))[0])
        return greeting, (width, height)

    def close(self):
        try:
            self.send(struct.pack("!H", 1000), opcode=0x8)
        except OSError:
            pass
        self.sock.close()


# MARK: The agent's browser tool

class Mcp:
    def __init__(self, bridge, journal, launch_key, log):
        env = {"PATH": PATH, "SWARMHUB_JOURNAL": str(journal), "SWARMHUB_LAUNCH_KEY": launch_key}
        self.process = subprocess.Popen([bridge, "mcp-browser"], env=env, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=log)
        self.lines = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def notify(self, method, params=None):
        message = {"jsonrpc": "2.0", "method": method, **({"params": params} if params is not None else {})}
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method, params=None, timeout=120):
        self.next_id += 1
        ident = self.next_id
        message = {"jsonrpc": "2.0", "id": ident, "method": method, **({"params": params} if params is not None else {})}
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise AssertionError(f"no answer to {method} within {timeout}s")
            try:
                line = self.lines.get(timeout=left)
            except queue.Empty:
                continue
            if line is None:
                raise AssertionError(f"mcp-browser closed while waiting for {method}")
            reply = json.loads(line)
            if reply.get("id") == ident and "method" not in reply:
                return reply

    def call(self, tool, arguments=None, timeout=120):
        reply = self.request("tools/call", {"name": tool, "arguments": arguments or {}}, timeout=timeout)
        assert "result" in reply, f"{tool}: {reply}"
        result = reply["result"]
        text = "\n".join(c.get("text", "") for c in result.get("content", []) if c.get("type") == "text")
        return text, bool(result.get("isError"))

    def close(self):
        if self.process.poll() is None:
            try:
                self.process.stdin.close()
            except OSError:
                pass
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)


def main(hc, bridge):
    global PATH
    runtime = shutil.which("docker", path=PATH) or shutil.which("podman", path=PATH)
    if not runtime:
        sys.exit("Docker or Podman is required.")
    base_dir = os.environ.get("SWARMHUB_TEST_TMPDIR", "/var/tmp")
    root = Path(tempfile.mkdtemp(prefix="sbtest-browser-box-", dir=base_dir))
    root.chmod(0o700)
    suffix = secrets.token_hex(3)
    bot, other_bot = f"smoke-{suffix}", f"smoke-{suffix}-b"
    data = root / "workspace"
    identity = data / ".browser-box-workspace-id"

    def workspace_id():
        value = identity.read_text().strip()
        assert re.fullmatch(r"[a-f0-9]{64}", value), "invalid private workspace identity"
        return value

    def name(role, owner=bot):
        return f"swarmhub-browser-{role}-{workspace_id()}-{owner}"

    image = os.environ.get("SWARMHUB_SMOKE_IMAGE")
    if image:
        # Translate only the dev image argument, keeping the installed image intact.
        cli = root / "bin"
        cli.mkdir()
        wrapper = cli / "docker"
        wrapper.write_text("#!/usr/bin/python3\nimport os,sys\nr=" + repr(runtime) +
                           "\nos.execv(r,[r]+[" + repr(image) +
                           " if a=='local/swarmhub-browser:dev' else a for a in sys.argv[1:]])\n")
        wrapper.chmod(0o700)
        PATH = str(cli) + ":" + PATH
    print(f"Temp root {root}; bots {bot}, {other_bot}; runtime {runtime}", flush=True)
    core_env = {
        "HOME": str(root), "PATH": PATH, "HC_SESSION": "swarmhub-browser-smoke",
        "XDG_RUNTIME_DIR": str(root / "run"), "XDG_STATE_HOME": str(root / "state"),
        "XDG_CONFIG_HOME": str(root / "config"), "HC_SOCKET": str(root / "hc.sock"),
        "HC_SETTLE_MS": "0", "HC_STARTED_MS": "5000", "LANG": "C.UTF-8",
    }
    token = secrets.token_hex(32)
    journal = data / "workspace.sqlite3"
    bots_registered = False
    core_started = False
    bridge_process = None
    log = (root / "bridge.log").open("w")
    mcp = None
    held = []
    try:
        for folder in ("run", "state", "config", "agents"):
            (root / folder).mkdir(mode=0o700)
        templates = root / "config/herdr-core/templates"
        templates.mkdir(parents=True)
        (root / "config/herdr-core/config.toml").write_text("notes_quiet = 0\ndraft_wait = 0\n")
        (root / "fixture.py").write_text(FIXTURE)
        (templates / "fixture.md").write_text(
            f"---\ndescription: Model-free test agent\ncommand: python3 {root / 'fixture.py'}\nstop: ctrl+c\n---\n")
        run(hc, "server", "start", env=core_env, timeout=20, check_ok=True)
        core_started = True

        bridge_env = {**core_env, "SWARMHUB_ACCESS_TOKEN": token, "SWARMHUB_PORT": "0",
                      "SWARMHUB_DATA_DIR": str(data), "SWARMHUB_AGENT_CWD": str(root / "agents")}
        bridge_process = subprocess.Popen([bridge], env=bridge_env, stdout=subprocess.PIPE, stderr=log, text=True)
        first = bridge_process.stdout.readline()
        assert first.startswith("SwarmHub · http://"), first
        base = first.strip().split(" · ", 1)[1]
        port = int(base.rsplit(":", 1)[1])
        assert port != 8787
        # Keep the bridge's stdout drained.
        threading.Thread(target=lambda: [log.write(l) for l in bridge_process.stdout], daemon=True).start()
        print(f"Private bridge {base} (Core socket {core_env['HC_SOCKET']})", flush=True)

        def request(path, body=None, status=200, timeout=600):
            headers = {"Authorization": f"Bearer {token}"}
            raw = None
            if body is not None:
                raw = json.dumps(body).encode()
                headers.update({"Content-Type": "application/json", "Origin": base})
            try:
                response = urllib.request.urlopen(urllib.request.Request(base + path, data=raw, headers=headers),
                                                  timeout=timeout)
            except urllib.error.HTTPError as error:
                response = error
            with response:
                payload = response.read()
                assert response.status == status, (path, response.status, payload[:500])
                return json.loads(payload) if payload else None

        def docker(*args, timeout=60):
            return run(runtime, *args, timeout=timeout)

        def containers():
            out = docker("ps", "-a", "--filter", "name=swarmhub-browser-", "--format", "{{.Names}}").stdout
            return set(out.split()) & {name(role, b) for b in (bot, other_bot) for role in ("box", "door")}

        def volume_exists(name):
            return docker("volume", "inspect", name).returncode == 0

        def network_exists(name):
            return docker("network", "inspect", name).returncode == 0

        cli_env = {"HOME": str(root), "PATH": PATH, "XDG_CONFIG_HOME": str(root / "config"),
                   "XDG_STATE_HOME": str(root / "state"), "SWARMHUB_DATA_DIR": str(data)}

        # 1. Turning the box on.
        def enable():
            done = run(bridge, "service", "browser", "enable", "--allow-rootful", env=cli_env, timeout=300)
            assert done.returncode == 0, done.stdout + done.stderr
            status = run(bridge, "service", "browser", "status", "--json", env=cli_env, timeout=60, check_ok=True)
            said = json.loads(status.stdout)
            assert said["enabled"] is True and said["runtime"] in ("docker", "podman"), said
            assert request("/api/browser-box")["enabled"] is True
            return f"runtime {said['runtime']}, rootless {said['rootless']}, image {said['image']}"
        check("1 service browser enable; status says enabled", enable)

        # A bot with a running agent of its own, whose launch key the tool uses.
        request("/api/bots", {"bots": [{"id": bot, "name": "Smoke", "agent_name": bot + "-agent"},
                                       {"id": other_bot, "name": "Smoke B", "agent_name": other_bot + "-agent"}]})
        bots_registered = True
        request("/api/agents", {"name": bot + "-agent", "template": "fixture", "task": "Start"}, status=201)

        def launch_key():
            with sqlite3.connect(str(journal)) as db:
                row = db.execute("SELECT launch_key FROM journal WHERE agent=? AND launch_key IS NOT NULL",
                                 (bot + "-agent",)).fetchone()
            return row and row[0]
        key = until(launch_key, 30, "the bot's launch key")
        assert request(f"/api/browser-boxes/{bot}")["state"] == "stopped"
        mcp = Mcp(bridge, journal, key, log)

        def navigate(url, timeout=120):
            return mcp.call("browser_navigate", {"url": url}, timeout=timeout)

        # 2. The tool through the bridge, starting the box on first use.
        def tool():
            reply = mcp.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                               "clientInfo": {"name": "browser-box-smoke", "version": "1"}})
            assert "result" in reply, reply
            mcp.notify("notifications/initialized")
            tools = mcp.request("tools/list", timeout=540)
            assert "result" in tools, tools
            names = [t["name"] for t in tools["result"]["tools"]]
            assert "browser_navigate" in names and "browser_snapshot" in names, names
            assert request(f"/api/browser-boxes/{bot}")["state"] == "running"
            text, error = navigate("https://example.com")
            assert not error, text
            text, error = mcp.call("browser_snapshot")
            assert not error and "Example Domain" in text, text[:800]
            return f"{len(names)} tools: {' '.join(sorted(names))}"
        check("2 mcp-browser: initialize, tools/list, navigate example.com, snapshot", tool)

        box, door, network, volume = (name(role) for role in ("box", "door", "net", "profile"))
        print(f"Fixture workspace label {workspace_id()}", flush=True)

        # 3. Watching, and one person in control at a time.
        def watching():
            view = WebSocket(port, request(f"/api/browser-boxes/{bot}", {"control": False})["path"])
            held.append(view)
            assert view.status == 101, view.status
            greeting = view.read(12)
            assert greeting == b"RFB 003.008\n", greeting
            refused = WebSocket(port, request(f"/api/browser-boxes/{bot}", {"control": False})["path"], origin=False)
            assert refused.status == 403, f"no Origin: {refused.status}"
            refused.sock.close()
            control = WebSocket(port, request(f"/api/browser-boxes/{bot}", {"control": True})["path"])
            held.append(control)
            assert control.status == 101, control.status
            greeting, size = control.rfb_handshake()
            assert greeting == b"RFB 003.008\n", greeting
            second = WebSocket(port, request(f"/api/browser-boxes/{bot}", {"control": True})["path"])
            assert second.status == 409, second.status
            second.sock.close()
            return f"view greeting {greeting!r}, control screen {size[0]}x{size[1]}, second control 409"
        check("3 view WebSocket gets RFB 003.008; second control ticket 409", watching)

        # 4. Take-over pauses the tool; returning control resumes it.
        def take_over():
            assert len(held) == 2, "no control socket from check 3"
            text, error = navigate("https://example.com")
            assert error and text == PAUSED, (error, text)
            control = held.pop()
            control.close()

            def resumed():
                text, error = mcp.call("browser_snapshot")
                return None if text == PAUSED else (text, error)
            text, error = until(resumed, 15, "control to be released")
            assert not error, text
            text, error = navigate("https://example.com")
            assert not error and "Example Domain" in mcp.call("browser_snapshot")[0], text
            return f"paused text {PAUSED!r}"
        check("4 navigate while a person has control answers the wait text; works after release", take_over)
        for socket_held in held:
            socket_held.close()
        held.clear()

        def isolation():
            def inspect(kind, object_name):
                return json.loads(docker(kind, "inspect", object_name).stdout)[0]
            box_info, door_info = (inspect("container", n) for n in (box, door))
            private = inspect("network", network)
            assert private["Internal"] and private["Driver"] == "bridge"
            assert private["Options"] == {"com.docker.network.bridge.inhibit_ipv4": "true"}
            assert set(private["Containers"]) == {box_info["Id"], door_info["Id"]}
            assert set(box_info["NetworkSettings"]["Networks"]) == {network}
            assert set(door_info["NetworkSettings"]["Networks"]) == {network, "bridge"}
            assert set(door_info["NetworkSettings"]["Ports"]) == {"7000/tcp"}
            assert [b["HostIp"] for b in door_info["NetworkSettings"]["Ports"]["7000/tcp"]] == ["127.0.0.1"]
            for obj in (box_info, door_info):
                assert obj["Config"]["User"] == "10001:10001"
                host = obj["HostConfig"]
                assert host["ReadonlyRootfs"] and not host["Privileged"] and "ALL" in host["CapDrop"]
                assert not any(m["Type"] == "bind" for m in obj["Mounts"])
            assert door_info["HostConfig"]["NanoCpus"] == 500_000_000
            assert door_info["HostConfig"]["Memory"] == 256 * 1024 * 1024
            if image:
                expected = docker("image", "inspect", image, "--format", "{{.Id}}").stdout.strip()
                assert box_info["Image"] == door_info["Image"] == expected
            profile = inspect("volume", volume)
            assert profile["Driver"] == "local" and not profile["Options"]
            ip = door_info["NetworkSettings"]["Networks"][network]["IPAddress"]
            expected = socket.inet_aton(ip)[::-1].hex().upper() + ":0C38"
            table = docker("exec", door, "cat", "/proc/net/tcp", "/proc/net/tcp6")
            assert table.returncode == 0
            listeners = [row.split()[1] for row in table.stdout.splitlines()
                         if len(row.split()) > 3 and row.split()[3] == "0A" and row.split()[1].endswith(":0C38")]
            assert listeners == [expected], listeners
            return "paired private proxy listener, loopback gate, sealed containers and owned local profile"
        check("5 live isolation configuration", isolation)

        # 6. Password pages are blocked by policy.
        def password_page():
            text, error = navigate("chrome://password-manager")
            assert "ERR_BLOCKED_BY_ADMINISTRATOR" in text, text[:800]
            snapshot = mcp.call("browser_snapshot")[0]
            assert "This page is blocked" in snapshot, snapshot[:800]
            return "ERR_BLOCKED_BY_ADMINISTRATOR, 'This page is blocked'"
        check("6 chrome://password-manager shows the policy block page", password_page)

        # 7. Stop keeps the profile; the next call starts the box again.
        def stop_and_restart():
            marker = secrets.token_hex(16)
            assert docker("exec", box, "sh", "-c", 'echo "$1" > /profile/smoke-marker', "sh", marker).returncode == 0
            assert request(f"/api/browser-boxes/{bot}/stop", {}) == {"state": "stopped"}
            until(lambda: not containers() & {box, door}, 30, "the box's containers to go")
            assert volume_exists(volume), "the profile volume went with the stop"
            assert request(f"/api/browser-boxes/{bot}")["state"] == "stopped"
            text, error = navigate("https://example.com", timeout=600)
            assert not error, text
            assert "Example Domain" in mcp.call("browser_snapshot")[0]
            assert {box, door} <= containers()
            assert docker("exec", box, "cat", "/profile/smoke-marker").stdout.strip() == marker
            return "containers gone, profile content persisted, restarted on the next call"
        check("7 POST stop removes the containers, keeps the volume; next tool call restarts it", stop_and_restart)

        # 7b. Passwords from a Chrome export are written into the box's Chrome while it is stopped,
        # and Chrome fills them in for the agent afterwards.
        def import_passwords():
            known = "S3cret-" + secrets.token_hex(6)
            login = {"url": "https://example.com/login", "username": "alice@example.com", "password": known}
            done = request(f"/api/browser-boxes/{bot}/passwords", {"logins": [login]})
            assert done == {"imported": 1, "added": 1, "updated": 0, "state": "stopped"}, done
            assert not containers() & {box, door}, "the box still runs after the import"
            again = request(f"/api/browser-boxes/{bot}/passwords", {"logins": [login]})
            assert again["added"] == 0 and again["updated"] == 1, again
            text, error = navigate("https://example.com", timeout=600)
            assert not error, text
            form = ('<form action="/login" method="post"><input id="u" name="username" autocomplete="username">'
                    '<input id="p" type="password" name="password" autocomplete="current-password">'
                    '<button>Sign in</button></form>')
            # Only the agent's own tools: put a login form on the page, click its password field, read it.
            text, error = mcp.call("browser_evaluate", {"function": "() => { document.body.innerHTML = "
                                   + json.dumps(form) + "; return 'form'; }"})
            assert not error, text
            time.sleep(3)
            snapshot = mcp.call("browser_snapshot")[0]
            boxes = re.findall(r"textbox[^\n]*\[ref=(\w+)\]", snapshot)
            assert len(boxes) == 2, snapshot[:800]
            text, error = mcp.call("browser_click", {"element": "password field", "target": boxes[1]})
            assert not error, text
            time.sleep(1)
            text, error = mcp.call("browser_evaluate", {"function": "() => document.getElementById('u').value + '|' + "
                                   "(document.getElementById('p').value === " + json.dumps(known) + " ? 'filled' : 'empty')"})
            assert not error and "alice@example.com|filled" in text, text[:800]
            log.flush()
            assert known.encode() not in (root / "bridge.log").read_bytes(), "the password reached the bridge log"
            return "stopped box, written, Chrome autofilled the known login on the agent's page"
        check("7b passwords import while stopped; Chrome fills them in for the agent", import_passwords)

        mcp.close()
        mcp = None

        # 8. Removing the bot removes its box and volume (the app removes through /remove).
        def removed():
            request(f"/api/bots/{bot}/remove", {})
            until(lambda: not volume_exists(volume) and not containers() & {box, door} and not network_exists(network),
                  240, "the removed bot's containers, network and volume to go")
            return "containers, network and volume gone"
        check("8 POST /api/bots/{bot}/remove removes the box and its volume", removed)

        def removed_by_sync():
            request(f"/api/browser-boxes/{other_bot}", {"control": False})  # starts its box
            other = name("profile", other_bot)
            until(lambda: volume_exists(other), 60, "the second bot's volume")
            request("/api/bots", {"bots": [], "replace": True})
            until(lambda: not volume_exists(other) and not network_exists(name("net", other_bot))
                  and not containers() & {name("box", other_bot), name("door", other_bot)},
                  240, "the second bot's containers, network and volume to go")
            return "containers, network and volume gone"
        check("8b removing a bot by sync (replace) removes the box and its volume", removed_by_sync)
    finally:
        for socket_held in held:
            socket_held.close()
        if mcp:
            mcp.close()
        # A timed-out HTTP caller can leave a cold start running under the bridge's
        # bot lock. Drain its durable deletion before tearing down the private journal.
        drained = not bots_registered
        if bots_registered and bridge_process.poll() is None:
            try:
                request("/api/bots", {"bots": [], "replace": True})
                def journal_clear():
                    with sqlite3.connect(str(journal)) as db:
                        return not db.execute("SELECT 1 FROM browser_box_cleanup WHERE bot IN (?,?)",
                                              (bot, other_bot)).fetchone()
                until(journal_clear, 960, "all fixture cleanup obligations to settle")
                drained = True
            except Exception:
                results.append(("drain fixture cleanup", False))
                print("Fixture cleanup is still pending; preserving its private journal.", flush=True)
        if bridge_process and bridge_process.poll() is None:
            bridge_process.terminate()
            try:
                bridge_process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                bridge_process.kill()
                bridge_process.wait(timeout=5)
        if core_started:
            run(hc, "server", "stop", env=core_env, timeout=20)
        # Verify ownership before removing even the randomly named fixture resources.
        leftovers = []
        for b in ((bot, other_bot) if identity.exists() else ()):
            for role, kind in (("box","container"), ("door","container"), ("net","network"), ("profile","volume")):
                obj = name(role, b)
                inspected = run(runtime, kind, "inspect", obj)
                if inspected.returncode == 0:
                    obj_info = json.loads(inspected.stdout)[0]
                    labels = (obj_info["Config"] if kind == "container" else obj_info)["Labels"]
                    if (labels.get("io.swarmhub.browser.workspace"), labels.get("io.swarmhub.browser.bot"),
                        labels.get("io.swarmhub.browser.role")) == (workspace_id(), b, role):
                        args = ["-f"] if kind == "container" else []
                        run(runtime, kind, "rm", *args, obj_info.get("Id", obj), timeout=180, check_ok=True)
                probe = run(runtime, kind, "inspect", obj)
                absent = probe.returncode and any(t in probe.stderr.lower() for t in ("no such", "not found"))
                if not absent:
                    leftovers.append(obj)
        log.close()
        if os.environ.get("SWARMHUB_KEEP_LOG"):
            shutil.copy(root / "bridge.log", os.environ["SWARMHUB_KEEP_LOG"])
        assert not leftovers, f"Could not verify fixture cleanup: {leftovers}"
        if drained:
            shutil.rmtree(root)
        print("Cleanup verified for both bots' containers, networks and volumes")

    failed = [name for name, ok in results if not ok]
    print(f"\n{len(results) - len(failed)} PASS, {len(failed)} FAIL")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("Usage: browser_box_smoke.py /path/to/hc /path/to/swarmhub-herdr")
    main(*(str(Path(arg).absolute()) for arg in sys.argv[1:]))
