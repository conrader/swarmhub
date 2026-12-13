"""Synthetic stdio/Unix relay regression. Run with a path to swarmhub-herdr.

The default exercises the real 120s recovery window. Use --delay 1 for
a quick restart check. --expect-closed documents the old long-outage failure.
"""
import argparse
import json
import os
from pathlib import Path
import selectors
import socket
import subprocess
import tempfile
import time


def send(stream, **message):
    stream.write(json.dumps(message).encode() + b"\n")
    stream.flush()


def receive(stream):
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        assert selector.select(10), "read timeout"
    line = stream.readline()
    assert line, "unexpected EOF"
    return json.loads(line)


def run(binary, delay, expect_closed, directory):
    start = time.monotonic()

    def event(label):
        print(f"{time.monotonic() - start:8.3f}s {label}", flush=True)

    relay = directory / "browser-relay"
    relay.mkdir(mode=0o700)
    path = relay / "browser.sock"

    def listen():
        path.unlink(missing_ok=True)
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(path))
        path.chmod(0o600)
        listener.listen()
        listener.settimeout(10)
        return listener

    key = "0" * 32
    env = {"SWARMHUB_JOURNAL": str(directory / "fixture"), "SWARMHUB_LAUNCH_KEY": key}

    def launch():
        return subprocess.Popen([binary, "mcp-browser"], env=env, bufsize=0,
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL)

    def handshake(listener, refuse=False):
        with listener.accept()[0] as conn:
            peer = conn.makefile("rwb", buffering=0)
        assert receive(peer) == {"launch": key}
        if refuse:
            send(peer, refused="fixture")
            return peer
        send(peer, ok=True)
        init = receive(peer)
        assert init["method"] == "initialize"
        send(peer, jsonrpc="2.0", id=init["id"], result={"protocolVersion": "2025-06-18"})
        return peer

    def discover(listener, child):
        send(child.stdin, jsonrpc="2.0", id=1, method="initialize",
             params={"protocolVersion": "2025-06-18", "capabilities": {},
                     "clientInfo": {"name": "fixture", "version": "1"}})
        peer = handshake(listener)
        assert receive(child.stdout)["id"] == 1
        send(child.stdin, jsonrpc="2.0", method="notifications/initialized")
        assert receive(peer)["method"] == "notifications/initialized"
        send(child.stdin, jsonrpc="2.0", id=2, method="tools/list")
        assert receive(peer)["method"] == "tools/list"
        tools = [{"name": name, "inputSchema": {"type": "object"}}
                 for name in ("browser_click", "browser_tabs")]
        send(peer, jsonrpc="2.0", id=2, result={"tools": tools})
        assert receive(child.stdout)["result"]["tools"] == tools
        event("discovered")
        return peer

    def safe(child, number):
        send(child.stdin, jsonrpc="2.0", id=number, method="tools/call",
             params={"name": "browser_tabs", "arguments": {"action": "list"}})

    def recovered(listener, child, number):
        with handshake(listener) as peer:
            assert receive(peer)["method"] == "notifications/initialized"
            request = receive(peer)
            assert request["id"] == number and request["params"]["name"] == "browser_tabs"
            send(peer, jsonrpc="2.0", id=number, result={"content": []})
            reply = receive(child.stdout)
            assert reply["id"] == number and reply["result"]["content"] == []
            event("same child reauthenticated, next safe call succeeded")

    with listen() as listener, launch() as child:
        with discover(listener, child) as peer:
            child.stdout.close()
            safe(child, 3)
            assert receive(peer)["id"] == 3
        assert child.wait(10) != 0
        event("parent stdout closed, child exited")

    with launch() as child:
        with listen() as listener, discover(listener, child) as peer:
            send(child.stdin, jsonrpc="2.0", id=3, method="tools/call",
                 params={"name": "browser_click", "arguments": {}})
            assert receive(peer)["id"] == 3
            event("action received, relay EOF")
        path.unlink()
        error = receive(child.stdout)
        assert error["id"] == 3 and error["result"]["isError"]
        event("in-flight action failed once")
        safe(child, 4)
        time.sleep(0.8)
        with listen() as listener:
            recovered(listener, child, 4)
        path.unlink()
        event("idle relay EOF, endpoint absent")
        if expect_closed:
            assert child.wait(delay) == 1 and child.stdout.read() == b""
            event("child exited, parent saw stdout EOF")
            try:
                safe(child, 5)
            except BrokenPipeError:
                event("next safe call hit broken pipe")
                return
            raise AssertionError("expected broken pipe")
        time.sleep(delay)
        with listen() as listener:
            safe(child, 5)
            recovered(listener, child, 5)
            safe(child, 6)
            with handshake(listener, refuse=True) as peer:
                assert child.wait(10) == 1
                assert peer.read() == b"" and child.stdout.read() == b""
                event("explicit refusal terminal, no queued call forwarded")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--delay", type=float, default=122)
    parser.add_argument("--expect-closed", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        run(args.binary.resolve(), args.delay, args.expect_closed, Path(tmp))
