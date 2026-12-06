"""Check Docker selection using a prebuilt candidate and a scratch home.

Run with python3 tests/browser_docker_selection_smoke.py /path/to/candidate.
Only the browser setup CLI runs. The fake Docker never opens a socket.
"""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def main(candidate):
    with tempfile.TemporaryDirectory(prefix="browser-docker-selection-") as directory:
        home = Path(directory)
        tools = home / "terminal-tools"
        tools.mkdir()
        (home / "docker-auth").mkdir()
        (home / "docker-auth/config.json").write_text('{"auths":{"marker":"secret-fixture"}}')
        (home / "context-host").write_text("unix:///approved.sock\n")
        (home / "daemon-id").write_text("approved\n")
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
    info|image|pull|ps)
        test "$DOCKER_HOST" = unix:///approved.sock && test -z "${DOCKER_CONTEXT+x}"
        printf '%s\n' "$1" >> "$HOME/trace"
        if [ "$1" = info ]; then printf '%s\n[]\n' "$(cat "$HOME/daemon-id")"; fi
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
            "context": "work", "host": "unix:///approved.sock",
        }
        assert saved.stat().st_mode & 0o777 == 0o600
        assert "secret-fixture" not in saved.read_text()
        # A fresh service-like process can find the saved CLI and context without the terminal's PATH.
        assert browser(service_env, "status")["isolates"] is True
        assert browser({**service_env, "DOCKER_TLS_VERIFY": "1"}, "status")["isolates"] is True

        (home / "daemon-id").write_text("replacement\n")
        mismatch = browser(service_env, "status")["isolates"]
        assert "has changed" in mismatch and "replacement" not in mismatch
        assert browser(terminal_env, "status")["isolates"] == mismatch
        (home / "daemon-id").write_text("approved\n")

        trace = (home / "trace").read_text()
        (home / "context-host").write_text("unix:///retargeted.sock\n")
        refused = browser(service_env, "status")["isolates"]
        assert "context endpoint has changed" in refused and "retargeted.sock" not in refused
        assert (home / "trace").read_text() == trace, "retargeting must be refused before info"
        assert json.loads(saved.read_text()) == settings
        # The saved socket remains usable for cleanup after the context was edited.
        disabled = browser(service_env, "disable")
        assert disabled["enabled"] is False
        assert "context endpoint has changed" in disabled["isolates"]
        assert (home / "trace").read_text().endswith("info\ninfo\nps\n")
        assert json.loads(saved.read_text())["docker"] == settings["docker"]

        (home / "context-host").write_text("unix:///approved.sock\n")
        # An older TCP binding cannot be overwritten by explicitly choosing local Docker.
        legacy = home / "legacy-state"
        legacy.mkdir()
        old_id = hashlib.sha256(b"default\0tcp://legacy:2376\0legacy\0false").hexdigest()
        legacy_config = {"enabled": False, "runtime": "Docker", "rootful_ok": True, "daemon": old_id}
        legacy_file = legacy / "browser-box.json"
        legacy_file.write_text(json.dumps(legacy_config))
        legacy_env = {**terminal_env, "SWARMHUB_DATA_DIR": str(legacy)}
        refused = browser(legacy_env, "enable", "--docker-context", "work", "--allow-rootful", ok=False)
        assert "previous workspace server" in refused["error"]
        assert json.loads(legacy_file.read_text()) == legacy_config
        print("Docker browser selection smoke: ok")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(Path(sys.argv[1]).resolve(strict=True))
