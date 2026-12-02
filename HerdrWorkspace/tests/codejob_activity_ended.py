"""The shipped probe reports recently ended sb-codejob jobs, with a redacted, bounded log tail.

Runs the probe exactly as the bridge does (python3 -I -B -c PROBE <scope>) on scratch records.
"""
import datetime
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile

PROBE = (Path(__file__).resolve().parents[1] / "src/codejob_activity/probe.py").read_text()
OWNER = "00112233-4455-6677-8899-aabbccddeeff"


def iso(minutes_ago):
    at = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(minutes=minutes_ago)
    return at.isoformat(timespec="seconds")


def private(path, text):
    path.write_text(text)
    path.chmod(0o600)


def probe(scope):
    p = subprocess.run(["/usr/bin/python3", "-I", "-B", "-c", PROBE, json.dumps(scope)],
                       capture_output=True, timeout=10)
    assert p.returncode == 0, p.stderr
    return json.loads(p.stdout)


def probe_module():
    namespace = {"__name__": "probe"}
    exec(compile(PROBE, "probe.py", "exec"), namespace)
    return namespace


def test_redaction():
    redact = probe_module()["tail_of"]
    text = "\n".join([
        "\x1b[32mstarting\x1b[0m",
        "",
        "API_KEY = sk-live-123",
        "export GITHUB_TOKEN=ghp_x",
        "my Password: hunter2",
        "Authorization: Bearer abc",
        "blob QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlq tail",
        "sha 0123456789abcdef0123456789abcdef01 seen",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "fine line",
    ])
    tail = redact(text)
    assert "starting" in tail and "fine line" in tail and "\x1b" not in tail, tail
    for secret in ("sk-live", "ghp_", "hunter2", "Bearer", "QUJD", "0123456789abcdef", "BEGIN"):
        assert secret not in tail, (secret, tail)
    # Escapes, control, zero-width and fullwidth characters cannot split a secret past the check.
    for split in ("tok\x1b[0men=abc123", "tok\x00en=abc123", "tok\u200ben=abc123",
                  "\uff54\uff4f\uff4b\uff45\uff4e=abc123", "pass\x7fword: abc123",
                  "\x1b]0;x\x07token=abc123"):
        assert "abc123" not in redact("before\n" + split + "\nafter"), split
    assert redact("caf\u00e9 \uff41") == "caf\u00e9 a"
    many = "\n".join("line %d" % n for n in range(40))
    assert redact(many).splitlines() == ["line %d" % n for n in range(25, 40)]
    long = "\n".join(("word " * 200) + str(n) for n in range(15))
    assert len(redact(long)) <= 1500 and redact(long).endswith("14")
    print("PASS conservative tail redaction, 15 lines, 1500 characters")


def test_probe(root):
    records = root / "records"
    work = root / "project"
    work.mkdir()
    folder = records / "Swarmhub"
    folder.mkdir(mode=0o700, parents=True)
    worker = root / "fixture-worker"
    worker.write_text("")
    scope = dict(hostname=socket.gethostname(), runner_host="fixture", root=str(records),
                 executables={"codex": str(worker)},
                 owners=[dict(agent="Swarmhub", workdir=str(work), bot_id=OWNER)])

    def status(name, **fields):
        path = folder / (name + ".json")
        rec = {"tool": "sb-codejob", "host": "fixture", "agent": "Swarmhub", "pid": 999999,
               "supervisor_pid": 999998, "pid_starttime": 1, "supervisor_starttime": 1,
               "boot_id": None, "workdir": str(work), "log": str(path.with_suffix(".log")),
               "started": iso(30), "ended": None, "exit_code": None}
        rec.update(fields)
        private(path, json.dumps(rec))
        return path

    log_lines = ["step %d" % n for n in range(30)] + ["token: abc123", "done, all good"]
    recent = status("20261202T010000Z-deploy-fix", ended=iso(2), exit_code=3, minutes=4.2, wake="HTTP 200")
    private(recent.with_suffix(".log"), "\n".join(log_lines) + "\n")
    status("20261202T010001Z-old-run", ended=iso(20), exit_code=0, minutes=1.0, wake="HTTP 200")
    relayed = status("20261202T010002Z-with-summary", ended=iso(1), exit_code=0, minutes=0.5,
                     payload={"summary_tail": "redacted by secretscan\npassword=leak", "tail_redacted": True})
    private(relayed.with_suffix(".log"), "raw log line\n")
    status("20261202T010003Z-elsewhere", ended=iso(1), exit_code=0, host="other-host")

    reading = probe(scope)
    assert reading["complete"], reading
    jobs = {job["finish"]["slug"]: job for job in reading["jobs"]}
    assert set(jobs) == {"deploy-fix", "with-summary"}, reading
    job = jobs["deploy-fix"]
    assert job["state"] == "ended" and job["provider"] is None and job["owner"] == OWNER
    assert job["exit_code"] == 3 and job["minutes"] == 4.2
    assert "label" not in job, "labels stay on the host unless opted in"
    finish = job["finish"]
    assert finish["log"] == str(recent.with_suffix(".log")) and finish["workdir"] == str(work)
    assert finish["woke"] is True and finish["ended"] == json.loads(recent.read_text())["ended"]
    lines = finish["tail"].splitlines()
    assert lines[-1] == "done, all good" and "abc123" not in finish["tail"] and len(lines) <= 15, lines
    import hashlib
    assert job["job"] == hashlib.sha256(os.fsencode(folder / recent.name)).hexdigest()
    summary = jobs["with-summary"]["finish"]
    assert summary["tail"] == "redacted by secretscan" and summary["woke"] is False, summary

    # Opted-in labels name ended jobs too; preview never opens an ended job's log.
    labelled = probe(dict(scope, include_labels=True))
    assert {j["label"] for j in labelled["jobs"]} == {"deploy-fix", "with-summary"}
    preview = probe(dict(scope, preview={"job": job["job"], "owner": OWNER}))
    assert preview == {"text": None}, preview
    print("PASS probe reports jobs ended within 15 minutes with exit code, minutes and redacted tail")


def main():
    test_redaction()
    with tempfile.TemporaryDirectory() as temp:
        test_probe(Path(temp).resolve())


if __name__ == "__main__":
    sys.exit(main())
