"""Fixed read-only machine.exec probe. Its only argument is operator-supplied scope."""
import calendar
import datetime
import hashlib
import heapq
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import time
import unicodedata
import uuid

STATUS = re.compile(r"[0-9]{8}T[0-9]{6}Z-[A-Za-z0-9._-]+\.json")
LABEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
STATUS_LOG = re.compile(r"[0-9]{8}T[0-9]{6}Z-[A-Za-z0-9._-]+\.log")
# The model id the runner recorded for the job ("gpt-6.2-astra"). Anything else stays on its host.
MODEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,79}")
DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
# Jobs that ended this recently are reported once more, so the bridge can wake their bot.
# A wake read may ask for a longer window (scope "ended_window", seconds), up to a day.
ENDED_WINDOW, MAX_WINDOW = 15 * 60, 86400
# Oldest first; at most MAX_ENDED rows and ENDED_BYTES of JSON, tails for the first TAILED.
# The bridge takes at most 96 KiB of JSON (128 KiB of base64); running rows come first.
MAX_ENDED, TAILED, OUTPUT_BYTES = 64, 16, 88 * 1024
TAIL_LINES, TAIL_CHARS, TAIL_BUDGET = 15, 1500, 24 * 1024
# A status file that started this long ago and was not written within the window is not
# opened: its job ended long ago (a still-running job's file is rewritten when it ends).
STALE = 30 * 86400
# Directory entries scanned and records opened per folder before the host reads incomplete.
MAX_ENTRIES, MAX_RECORDS = 262144, 16384
# Ended jobs considered before sorting; over this the oldest are kept and the reading is capped.
MAX_CANDIDATES = 4096
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?|\x1b.")
# sb-codejob's secretscan is not loaded: this fixed probe never executes host code. Instead
# drop any line that might hold a secret: key/token assignments, long encoded runs, PEM blocks.
SECRET_LINE = re.compile(r"(?i)(api[_-]?key|token|secret|password|bearer)\s*[:=]|bearer\s|-----BEGIN|[0-9A-Fa-f]{32,}")
# A long base64-like run is a secret unless it is a plain path (slashes, no digits).
ENCODED = re.compile(r"[A-Za-z0-9+/_=-]{32,}")


def secret_line(line):
    return bool(SECRET_LINE.search(line)) or any(
        "/" not in run or re.search(r"[0-9]", run) for run in ENCODED.findall(line))


def private_directory(path, allow_group_write=False):
    # Open each component relative to the pinned descriptor. A replaced symlink
    # in a project or runner directory must never expand the read scope.
    fd = os.open("/", DIRECTORY)
    try:
        for component in Path(path).parts[1:]:
            child = os.open(component, DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        info = os.fstat(fd)
        mask = 0o002 if allow_group_write else 0o022
        if info.st_uid != os.geteuid() or info.st_mode & mask:
            raise ValueError()
        return fd
    except BaseException:
        os.close(fd)
        raise


def record(directory, name):
    fd = os.open(name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=directory)
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o600:
            raise ValueError()
        data = source.read(256 * 1024 + 1)
        if len(data) > 256 * 1024:
            raise ValueError()
        return json.loads(data)


class Capped(Exception):
    """A folder exceeded a scan bound: the reading is incomplete, not silently short."""


class Gone(Exception):
    """The recorded process identity has expired."""


class Linux:
    def __init__(self):
        self.boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()

    def process(self, pid):
        folder = Path("/proc", str(pid))
        fields = (folder / "stat").read_text().rsplit(")", 1)[1].split()
        if fields[0] in ("Z", "X"):
            raise Gone()
        if fields[0] in ("T", "t") or folder.stat().st_uid != os.geteuid():
            raise ValueError()
        return int(fields[1]), int(fields[19])

    def descendants(self, pid):
        folder = Path("/proc", str(pid))
        children = set()
        for thread in (folder / "task").iterdir():
            try:
                children.update(map(int, (thread / "children").read_text().split()))
            except FileNotFoundError:
                continue
        return children

    def executable(self, pid):
        return os.readlink("/proc/%d/exe" % pid)

    def queued(self, pid):
        # The kernel confirms this thread is waiting on a lock.
        return Path("/proc", str(pid), "wchan").read_text().strip() in (
            "locks_lock_inode_wait", "flock_lock_inode_wait", "locks_lock_file_wait")


class Darwin:
    boot = None

    def __init__(self):
        # lstart in the C locale is the installed runner's Darwin start token.
        # comm is the executable path. Never request args, command or environment.
        text = subprocess.check_output(
            ["/bin/ps", "-ww", "-U", str(os.geteuid()), "-o", "pid=,ppid=,state=,lstart=,comm="],
            env={"LC_ALL": "C"}, timeout=2).decode()
        self.rows, self.children, self.states = {}, {}, {}
        for line in text.splitlines():
            m = re.fullmatch(r"\s*(\d+)\s+(\d+)\s+(\S+)\s+(\w{3} \w{3} [ \d]\d [\d:]{8} \d{4})\s+(.+)", line)
            if not m:
                raise ValueError()
            pid, parent = int(m[1]), int(m[2])
            self.states[pid] = m[3]
            self.rows[pid] = (parent, m[4], m[5])
            self.children.setdefault(parent, []).append(pid)

    def process(self, pid):
        if pid not in self.rows:
            raise ProcessLookupError()
        if self.states[pid].startswith("Z"):
            raise Gone()
        if self.states[pid].startswith("T"):
            raise ValueError()
        return self.rows[pid][:2]

    def descendants(self, pid):
        return self.children.get(pid, [])

    def executable(self, pid):
        return self.rows[pid][2]

    def queued(self, pid):
        return False


def auto_provider(exe):
    low = exe.lower()
    base = os.path.basename(low)
    if base == "codex" or "/@openai/codex/" in low:
        return "codex"
    if base == "claude" or "/claude/versions/" in low:
        return "claude"
    if base == "gemini":
        return "gemini"
    if base == "opencode":
        return "opencode"
    return None


def activity(rec, processes, executables, auto_exec=False):
    pid, supervisor = rec["pid"], rec["supervisor_pid"]
    if any(type(n) is not int or n <= 1 for n in (pid, supervisor)):
        raise ValueError()

    def verify():
        boot = rec["boot_id"]
        if processes.boot is not None:
            if not isinstance(boot, str) or str(uuid.UUID(boot)) != boot:
                raise ValueError()
            if boot != processes.boot:
                raise Gone()
        elif boot is not None:
            raise ValueError()
        primary_start, supervisor_start = rec["pid_starttime"], rec["supervisor_starttime"]
        token_type = int if isinstance(processes, Linux) else str
        tokens = (primary_start, supervisor_start)
        if any(type(t) is not token_type for t in tokens):
            raise ValueError()
        if token_type is int and min(tokens) < 0:
            raise ValueError()
        if token_type is str and any(not re.fullmatch(r"[A-Z][a-z]{2} [A-Z][a-z]{2} [ \d]\d [\d:]{8} \d{4}", t) for t in tokens):
            raise ValueError()
        try:
            parent, start = processes.process(pid)
        except (FileNotFoundError, ProcessLookupError):
            raise Gone()
        if start != primary_start:
            raise Gone()
        if parent != supervisor:
            raise ValueError()
        try:
            actual_start = processes.process(supervisor)[1]
        except Gone:
            raise ValueError()
        if actual_start != supervisor_start:
            raise ValueError()

    verify()
    pending = [pid]
    seen = set()
    waiting = incomplete = False
    while pending:
        current = pending.pop()
        if current in seen or len(seen) >= 512:
            raise ValueError()
        seen.add(current)
        # Look only in this primary's live subtree. A label, a model ledger
        # entry or 'codex' in a shell command can all precede actual execution.
        try:
            identity = processes.process(current)
            exe = processes.executable(current)
            provider = executables.get(exe) or (auto_provider(exe) if auto_exec else None)
            if provider:
                # Recheck the sampled PID and ancestry (exit / PID reuse).
                ancestor = current
                for _ in range(len(seen)):
                    if ancestor == pid:
                        verify()
                        if processes.process(current) == identity:
                            return "working", provider
                        raise ValueError()
                    ancestor = processes.process(ancestor)[0]
                raise ValueError()
            pending.extend(processes.descendants(current))
            waiting |= processes.queued(current)
        except (FileNotFoundError, ProcessLookupError, Gone):
            continue  # A short-lived sibling must not hide a live worker.
        except (PermissionError, KeyError, ValueError):
            incomplete = True
    if incomplete:
        raise ValueError()
    verify()
    return ("queued" if waiting else "wrapper"), None


def log_tail(directory, name):
    fd = os.open(name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=directory)
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or
                info.st_nlink != 1 or info.st_mode & 0o022):
            raise ValueError()
        source.seek(max(0, info.st_size - 8192))
        return source.read(8192).decode("utf-8", errors="replace")


def tail_of(text):
    """The last TAIL_LINES non-empty lines, ANSI stripped, secret-looking lines dropped, then
    cut to the last TAIL_CHARS. Whole lines are dropped before the cut, so it cannot split one."""
    # Normalise before checking, and emit only the normalised text: an escape sequence, a
    # control, format (zero-width) or fullwidth character must not split a secret past the check.
    text = unicodedata.normalize("NFKC", ANSI.sub("", text).replace("\r", "\n"))
    text = "".join(c for c in text if c in "\n\t" or not unicodedata.category(c).startswith("C"))
    lines = [ln.rstrip() for ln in text.splitlines()]
    lines = [ln for ln in lines if ln.strip()][-TAIL_LINES:]
    return "\n".join(ln for ln in lines if not secret_line(ln))[-TAIL_CHARS:]


def ended_at(value):
    if not isinstance(value, str) or len(value) > 64:
        raise ValueError()
    at = datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
    if at.tzinfo is None:
        raise ValueError()
    return at.timestamp()


def finished(entry_name, rec, folder, ended, age):
    """The bridge's wake details for an ended job, without its tail (read later for a few)."""
    detail = dict(ended=datetime.datetime.fromtimestamp(ended, datetime.timezone.utc).isoformat(timespec="seconds"),
                  age=max(0, int(round(age))), slug=safe_slug(entry_name) or "job", woke=rec.get("wake") is not None,
                  log=str(folder / (entry_name[:-5] + ".log")), workdir=rec["workdir"], tail=None)
    for key in ("review", "wake_reason"):
        value = rec.get(key)
        if isinstance(value, str) and LABEL.fullmatch(value):
            detail[key] = value
    return detail


def ended_tail(folder, entry_name, rec, auto):
    """sb-codejob's own redacted tail when the record has one, else the log's, redacted here."""
    payload = rec.get("payload")
    summary = payload.get("summary_tail") if isinstance(payload, dict) else None
    if isinstance(summary, str) and payload.get("tail_redacted") is True:
        return tail_of(summary[-65536:])
    directory = private_directory(folder, allow_group_write=auto)
    try:
        return tail_of(log_tail(directory, entry_name[:-5] + ".log"))
    finally:
        os.close(directory)


def fit(tail, share):
    """The end of tail whose JSON encoding takes at most share bytes, cut at a line when it can."""
    while tail and len(json.dumps(tail)) > share:
        cut = tail.find("\n")
        tail = tail[cut + 1:] if 0 <= cut < len(tail) - 1 else tail[max(1, len(tail) // 8):]
    return tail or None


def stale(entry, now, window):
    try:
        started = calendar.timegm(time.strptime(entry.name[:15], "%Y%m%dT%H%M%S"))
    except ValueError:
        return False
    return now - started > max(STALE, window) and now - entry.stat(follow_symlinks=False).st_mtime > window


def norm_key(name):
    return re.sub(r"[^a-z0-9]+", "", name.lower())


def safe_slug(filename):
    stem = filename[:-5]
    parts = stem.split("-", 1)
    raw = parts[1] if len(parts) == 2 else stem
    cleaned = re.sub(r"[^A-Za-z0-9._-]+", "-", raw).strip("._-")[:64]
    return cleaned if cleaned and cleaned[0].isalnum() else None


def match_bot_id(agent_name, by_key):
    key = norm_key(agent_name)
    bot_id = by_key.get(key)
    if bot_id is None and key.endswith("caretaker"):
        bot_id = by_key.get(key[:-9])
    return bot_id


def discover_live_folders(by_key):
    """Discover custom SB_CODEJOB_WORKROOT agent folders from own live process log FDs on Linux."""
    found = {}
    if not sys.platform.startswith("linux"):
        return found
    uid = os.geteuid()
    try:
        pids = os.listdir("/proc")
    except OSError:
        return found
    for name in pids:
        if not name.isdigit():
            continue
        pdir = "/proc/" + name
        try:
            if os.stat(pdir).st_uid != uid:
                continue
            fds = os.listdir(pdir + "/fd")
        except OSError:
            continue
        for fd in fds:
            try:
                target = os.readlink(pdir + "/fd/" + fd)
            except OSError:
                continue
            if not target.startswith("/") or not target.endswith(".log"):
                continue
            base = os.path.basename(target)
            if not STATUS_LOG.fullmatch(base):
                continue
            folder = Path(os.path.dirname(target))
            bot_id = match_bot_id(folder.name, by_key)
            if not bot_id:
                continue
            try:
                real = Path(os.path.realpath(folder))
            except OSError:
                continue
            if real not in found:
                found[real] = (folder.name, [{"agent": folder.name, "workdir": "/", "bot_id": bot_id}])
    return found


def snapshot(scope):
    auto = bool(scope.get("auto"))
    include_labels = bool(scope.get("include_labels")) or auto
    expected_host = scope.get("hostname") or socket.gethostname()
    if socket.gethostname() != expected_host:
        raise ValueError()
    runner_host = scope.get("runner_host") or expected_host
    if sys.platform == "darwin":
        processes = Darwin()
    elif sys.platform.startswith("linux"):
        processes = Linux()
    else:
        raise ValueError()
    executables = {}
    for provider, path in (scope.get("executables") or {}).items():
        resolved = os.path.realpath(path)
        if resolved in executables or not os.path.isfile(resolved):
            if not auto:
                raise ValueError()
            continue
        executables[resolved] = provider
    rows, complete = [], True
    root_raw = scope.get("root") or os.environ.get("SB_CODEJOB_WORKROOT") or "~/work"
    root_path = Path(os.path.realpath(os.path.expanduser(root_raw)))
    targets = {}
    if auto:
        by_key = {}
        for owner in scope["owners"]:
            key = norm_key(owner["agent"])
            if key and key not in by_key:
                by_key[key] = owner["bot_id"]
        if root_path.is_dir():
            try:
                root_fd = private_directory(root_path, allow_group_write=True)
                try:
                    with os.scandir(root_fd) as root_entries:
                        for entry in root_entries:
                            if not entry.is_dir(follow_symlinks=False):
                                continue
                            bot_id = match_bot_id(entry.name, by_key)
                            if bot_id:
                                targets[root_path / entry.name] = (
                                    entry.name,
                                    [{"agent": entry.name, "workdir": "/", "bot_id": bot_id}],
                                )
                finally:
                    os.close(root_fd)
            except (OSError, ValueError):
                complete = False
        for folder, info in discover_live_folders(by_key).items():
            targets.setdefault(folder, info)
        if not targets and complete:
            return {"text": None} if "preview" in scope else dict(complete=True, jobs=[])
    else:
        bindings = {}
        for owner in scope["owners"]:
            bindings.setdefault(owner["agent"], []).append(owner)
        for agent, owners in bindings.items():
            targets[root_path / agent] = (agent, owners)
    ended_rows, now = [], time.time()
    window = scope.get("ended_window")
    window = min(max(window, ENDED_WINDOW), MAX_WINDOW) if type(window) is int else ENDED_WINDOW
    # A wake read's last read reached back this many seconds: older woken jobs were already told.
    tail_within = scope.get("tail_within")
    tail_within = tail_within if type(tail_within) is int and tail_within >= 0 else None
    dropped = []

    def report_ended(name, rec, folder, owners):
        # A finished record that does not fit is skipped, never a reason to call the host incomplete.
        try:
            ended = ended_at(rec["ended"])
            age = now - ended
            if not -300 <= age <= window:
                return
            workdir = rec["workdir"]
            if (rec["host"] != runner_host or rec["agent"] != agent_of[folder] or
                    rec["log"] != str(folder / (name[:-5] + ".log")) or not isinstance(workdir, str) or
                    len(workdir) > 1024 or len(str(folder)) > 1000 or not Path(workdir).is_absolute() or
                    os.path.realpath(workdir) != workdir):
                return
            here = [o for o in owners if Path(o["workdir"]) in (Path(workdir), *Path(workdir).parents)]
            if len(here) != 1:
                return
            exit_code, minutes = rec.get("exit_code"), rec.get("minutes")
            item = dict(job=hashlib.sha256(os.fsencode(folder / name)).hexdigest(), owner=here[0]["bot_id"],
                        state="ended", provider=None,
                        exit_code=exit_code if type(exit_code) is int and -1024 <= exit_code <= 1024 else None,
                        minutes=float(minutes) if type(minutes) in (int, float) and 0 <= minutes <= 1e6 else None)
            if include_labels and safe_slug(name):
                item["label"] = safe_slug(name)
            item["finish"] = finished(name, rec, folder, ended, age)
            # The wire is strict UTF-8: a path with undecodable bytes (lone surrogates) stays here.
            json.dumps(item, ensure_ascii=False).encode("utf-8")
            # A bounded min-heap on age keeps the oldest candidates, whatever the scan order.
            entry = (age, len(dropped) + len(ended_rows), item, folder, name, rec)
            if len(ended_rows) < MAX_CANDIDATES:
                heapq.heappush(ended_rows, entry)
            else:
                dropped.append(heapq.heappushpop(ended_rows, entry)[1])
        except (OSError, KeyError, ValueError, TypeError, OverflowError):
            return

    agent_of = {folder: agent for folder, (agent, _) in targets.items()}
    for folder, (agent, owners) in targets.items():
        try:
            directory = private_directory(folder, allow_group_write=auto)
            opened = 0
            try:
                with os.scandir(directory) as entries:
                    for i, entry in enumerate(entries):
                        if i >= MAX_ENTRIES:
                            raise Capped()
                        if not STATUS.fullmatch(entry.name):
                            continue
                        if auto and not entry.is_file(follow_symlinks=False):
                            continue
                        try:
                            if stale(entry, now, window):
                                continue
                        except OSError:
                            pass
                        opened += 1
                        if opened > MAX_RECORDS:
                            raise Capped()
                        try:
                            rec = record(directory, entry.name)
                            if not isinstance(rec, dict):
                                raise ValueError()
                            if rec.get("tool") != "sb-codejob":
                                continue
                            if rec["ended"] is not None or rec["exit_code"] is not None:
                                if "preview" not in scope:
                                    report_ended(entry.name, rec, folder, owners)
                                continue
                            if (rec["host"] != runner_host or rec["agent"] != agent or
                                    rec["log"] != str(folder / (entry.name[:-5] + ".log"))):
                                raise ValueError()
                            workdir = Path(rec["workdir"])
                            if not workdir.is_absolute() or str(workdir) != os.path.realpath(workdir):
                                raise ValueError()
                            owners_here = [o for o in owners if Path(o["workdir"]) in (workdir, *workdir.parents)]
                            if not owners_here:
                                continue
                            if len(owners_here) != 1:
                                raise ValueError()
                            try:
                                state, provider = activity(rec, processes, executables, auto_exec=auto)
                            except Gone:
                                continue
                            except (OSError, KeyError, ValueError, TypeError, IndexError):
                                state, provider = "unknown", None
                            # The log basename is unique across same-second launches.
                            # Hash it so even a sensitive slug stays on its host unless explicitly opted in.
                            job = hashlib.sha256(os.fsencode(folder / entry.name)).hexdigest()
                            if "preview" in scope:
                                if (job == scope["preview"]["job"] and
                                        owners_here[0]["bot_id"].lower() == scope["preview"]["owner"] and state == "working"):
                                    text = log_tail(directory, entry.name[:-5] + ".log")
                                    if activity(rec, processes, executables, auto_exec=auto) == (state, provider):
                                        return {"text": text}
                                continue
                            item = dict(job=job, owner=owners_here[0]["bot_id"], state=state, provider=provider)
                            model = rec.get("model")
                            if isinstance(model, str) and MODEL.fullmatch(model):
                                item["model"] = model
                            if include_labels:
                                slug = safe_slug(entry.name)
                                if slug:
                                    item["label"] = slug
                            rows.append(item)
                        except (OSError, KeyError, ValueError, TypeError, RecursionError):
                            complete = False
            finally:
                os.close(directory)
        except Capped:
            complete = False
        except (OSError, ValueError):
            if not auto:
                complete = False
    if "preview" in scope:
        return {"text": None}
    if len(rows) > 256:
        raise ValueError()
    # Oldest first, so a wake read that cannot take them all resumes from the newest it got.
    # Tails go to the first TAILED, each in a fair share of one budget.
    running = {row["job"] for row in rows}
    candidates = sorted((c for c in ended_rows if c[2]["job"] not in running), key=lambda c: -c[0])
    room, size, taken, tails = max(0, min(MAX_ENDED, 256 - len(rows))), len(json.dumps(rows)), 0, 0
    for age, _, item, folder, name, rec in candidates[:room]:
        # Tails go to jobs whose wake is still to come: after the last read, or not yet woken.
        if tails < TAILED and (tail_within is None or age <= tail_within or not item["finish"]["woke"]):
            tails += 1
            try:
                item["finish"]["tail"] = fit(ended_tail(folder, name, rec, auto), TAIL_BUDGET // TAILED)
            except (OSError, ValueError):
                pass
        size += len(json.dumps(item))
        if size > OUTPUT_BYTES:
            break
        rows.append(item)
        taken += 1
    reading = dict(complete=complete, jobs=sorted(rows, key=lambda row: row["job"]))
    if taken < len(candidates) or dropped:
        reading["ended_capped"] = True
    return reading


if __name__ == "__main__":
    try:
        print(json.dumps(snapshot(json.loads(sys.argv[1]))))
    except Exception:
        sys.exit(1)  # Raw exceptions and record contents stay off the wire.
