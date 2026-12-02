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
    assert 100 <= finish["age"] <= 140 and "ended_capped" not in reading, finish

    # The ended time goes out as canonical UTC RFC 3339, whatever ISO form the record used.
    local_time = (datetime.datetime.now(datetime.timezone(datetime.timedelta(hours=1)))
                  - datetime.timedelta(minutes=3)).isoformat(timespec="microseconds")
    odd = status("20261202T010004Z-odd-time", ended=local_time, exit_code=0, wake="x")
    # Rows that cannot be strict UTF-8 or whose workdir is not canonical are skipped alone.
    status("20261202T010005Z-surrogate", ended=iso(1), exit_code=0, workdir=str(work) + "/\udc80x")
    status("20261202T010006Z-dotted", ended=iso(1), exit_code=0, workdir=str(work) + "/../project")
    reading = probe(scope)
    assert reading["complete"], reading
    jobs = {job["finish"]["slug"]: job for job in reading["jobs"]}
    assert set(jobs) == {"deploy-fix", "with-summary", "odd-time"}, sorted(jobs)
    ended = jobs["odd-time"]["finish"]["ended"]
    assert ended.endswith("+00:00") and "." not in ended, ended
    assert datetime.datetime.fromisoformat(ended) == datetime.datetime.fromisoformat(local_time).replace(microsecond=0)
    for path in (odd,):
        path.unlink()

    # A wake read may ask for a longer window (bounded to 24 h).
    wide = probe(dict(scope, ended_window=3600))
    assert {j["finish"]["slug"] for j in wide["jobs"]} == {"deploy-fix", "with-summary", "old-run"}
    assert {j["finish"]["slug"] for j in probe(dict(scope, ended_window=10 ** 9))["jobs"]} >= {"old-run"}
    print("PASS probe reports jobs ended within 15 minutes with exit code, minutes and redacted tail")


def test_many_ended(root):
    """Oldest first, at most 64 rows, tails for the first 16 with a fair share each, and a flag."""
    records = root / "records"
    work = root / "project"
    work.mkdir()
    folder = records / "Swarmhub"
    folder.mkdir(mode=0o700, parents=True)
    scope = dict(hostname=socket.gethostname(), runner_host="fixture", root=str(records), auto=True,
                 owners=[dict(agent="Swarmhub", workdir="/", bot_id=OWNER)], ended_window=7200)
    for n in range(70):
        path = folder / ("20261202T01%04dZ-job-%02d.json" % (n, n))
        private(path, json.dumps({"tool": "sb-codejob", "host": "fixture", "agent": "Swarmhub",
                                  "workdir": str(work), "log": str(path.with_suffix(".log")),
                                  "ended": iso(100 - n), "exit_code": 0, "wake": "HTTP 200"}))
        private(path.with_suffix(".log"), ("\u00e9" * 400 + "\n") * 20)
    reading = probe(scope)
    assert reading["complete"] and reading.get("ended_capped") is True, reading.keys()
    ended = sorted(reading["jobs"], key=lambda j: -j["finish"]["age"])
    assert len(ended) == 64 and ended[0]["finish"]["slug"] == "job-00" and ended[-1]["finish"]["slug"] == "job-63"
    tails = [j["finish"]["tail"] for j in ended]
    assert all(t for t in tails[:16]) and not any(tails[16:]), [bool(t) for t in tails]
    assert sum(len(json.dumps(t)) for t in tails[:16]) <= 24 * 1024
    assert len(json.dumps(reading)) < 96 * 1024
    print("PASS 70 ended jobs: oldest 64 first, 16 fair tails, capped flag, bounded output")


def test_tails_go_to_new_jobs(root):
    """A wake read names how far back its last read reached: only jobs after that get tails."""
    records = root / "records"
    work = root / "project"
    work.mkdir()
    folder = records / "Swarmhub"
    folder.mkdir(mode=0o700, parents=True)
    scope = dict(hostname=socket.gethostname(), runner_host="fixture", root=str(records), auto=True,
                 owners=[dict(agent="Swarmhub", workdir="/", bot_id=OWNER)], ended_window=3600)

    def write(n, **extra):
        path = folder / ("20261202T0100%02dZ-job-%02d.json" % (n, n))
        rec = {"tool": "sb-codejob", "host": "fixture", "agent": "Swarmhub", "workdir": str(work),
               "log": str(path.with_suffix(".log")), "ended": iso(40 - n), "exit_code": 0, "wake": "HTTP 200"}
        rec.update(extra)
        private(path, json.dumps(rec))
        private(path.with_suffix(".log"), "output of job %d\n" % n)

    for n in range(20):
        write(n)
    # Jobs 0..15 ended before the last read (24 minutes ago) and were already told.
    reading = probe(dict(scope, tail_within=24 * 60 + 30))
    tailed = sorted(j["finish"]["slug"] for j in reading["jobs"] if j["finish"]["tail"])
    assert tailed == ["job-%02d" % n for n in range(16, 20)], tailed
    # A job still waiting for its wake to be recorded keeps its tail, whenever it ended.
    write(3, wake=None)
    os.utime(folder / "20261202T010003Z-job-03.json")
    reading = probe(dict(scope, tail_within=24 * 60 + 30))
    tailed = sorted(j["finish"]["slug"] for j in reading["jobs"] if j["finish"]["tail"])
    assert tailed == ["job-03"] + ["job-%02d" % n for n in range(16, 20)], tailed
    # Without a mark (the sidebar's read, or a first read) the oldest get tails as before.
    assert sum(1 for j in probe(scope)["jobs"] if j["finish"]["tail"]) == 16

    # Over the candidate cap the OLDEST are kept, and the reading says it was capped.
    module = probe_module()
    module["MAX_CANDIDATES"] = 5
    reading = module["snapshot"](dict(scope))
    assert reading.get("ended_capped") is True
    assert sorted(j["finish"]["slug"] for j in reading["jobs"]) == ["job-%02d" % n for n in range(5)]
    print("PASS tails go to jobs after the last read (and unwoken ones); the oldest candidates are kept")


def test_stale_files_and_caps(root):
    records = root / "records"
    folder = records / "Swarmhub"
    folder.mkdir(mode=0o700, parents=True)
    scope = dict(hostname=socket.gethostname(), runner_host="fixture", root=str(records), auto=True,
                 owners=[dict(agent="Swarmhub", workdir="/", bot_id=OWNER)])
    # A months-old status file untouched for months is not even opened (it is not valid JSON here).
    stale = folder / "20260101T000000Z-stale.json"
    private(stale, "{not json")
    os.utime(stale, (1767225600, 1767225600))
    assert probe(scope) == {"complete": True, "jobs": []}
    # The same file touched recently (its job may still run or just ended) is read.
    os.utime(stale)
    assert probe(scope)["complete"] is False
    stale.unlink()
    # A folder over the entry cap makes the host incomplete instead of silently blank.
    for n in range(6):
        private(folder / ("20261202T0100%02dZ-x.log" % n), "")
    module = probe_module()
    module["MAX_ENTRIES"] = 5
    assert module["snapshot"](scope)["complete"] is False
    module["MAX_ENTRIES"] = 50
    assert module["snapshot"](scope)["complete"] is True
    print("PASS stale status files are skipped unread; entry caps mark the host incomplete")


def main():
    test_redaction()
    for test in (test_probe, test_many_ended, test_tails_go_to_new_jobs, test_stale_files_and_caps):
        with tempfile.TemporaryDirectory() as temp:
            test(Path(temp).resolve())


if __name__ == "__main__":
    sys.exit(main())
