"""Private stateful Docker CLI fixture for the Rust browser lifecycle tests."""
import json
import os
from pathlib import Path
import sys

root = Path(os.environ["SWARMHUB_FAKE_DIR"])
objects = root / "fake-docker"
objects.mkdir(exist_ok=True)
args = sys.argv[1:]


def fail(message):
    print("Error response from daemon: " + message, file=sys.stderr)
    sys.exit(1)


def load(kind, key):
    for path in objects.glob(kind + "-*.json"):
        obj = json.loads(path.read_text())
        if key in (obj["Name"].lstrip("/"), obj.get("Id")):
            return path, obj
    fail("No such " + kind + ": " + key)


def save(path, obj):
    tmp = path.with_suffix("." + str(os.getpid()))
    tmp.write_text(json.dumps(obj))
    tmp.replace(path)


def values(flag):
    return [args[n+1] for n, value in enumerate(args[:-1]) if value == flag]


def labels():
    return dict(item.split("=", 1) for item in values("--label"))


if args[0] == "run" and any(v.endswith(":/files") for v in values("-v")):
    vol = [v[:-len(":/files")] for v in values("-v") if v.endswith(":/files")][0]
    load("volume", vol)
    vol_dir = objects / ("vol-" + vol)
    vol_dir.mkdir(exist_ok=True)
    tail = args[args.index("--") + 1:]
    op = tail[0] if tail else ""
    name = tail[1] if len(tail) > 1 else ""
    max_file = 50 * 1024 * 1024
    max_total = 512 * 1024 * 1024
    if op == "list":
        files = []
        total = 0
        for p in vol_dir.iterdir():
            if p.name.startswith(".swarmhub-tmp-") or p.is_symlink() or not p.is_file():
                continue
            st = p.lstat()
            total += st.st_size
            files.append({"name": p.name, "size": st.st_size, "modified_ms": int(st.st_mtime * 1000)})
        files.sort(key=lambda f: (-f["modified_ms"], f["name"]))
        print(json.dumps({"files": files, "total_bytes": total, "max_file_bytes": max_file, "max_total_bytes": max_total}))
        sys.exit(0)
    target = vol_dir / name
    if op == "get":
        if not target.exists():
            print("NOT_FOUND", file=sys.stderr)
            sys.exit(3)
        sys.stdout.buffer.write(target.read_bytes())
        sys.stdout.buffer.flush()
        sys.exit(0)
    if op == "put":
        data = sys.stdin.buffer.read()
        if len(data) > max_file:
            print("TOO_LARGE", file=sys.stderr)
            sys.exit(4)
        target.write_bytes(data)
        st = target.lstat()
        print(json.dumps({"name": name, "size": st.st_size, "modified_ms": int(st.st_mtime * 1000)}))
        sys.exit(0)
    if op == "delete":
        if not target.exists():
            print("NOT_FOUND", file=sys.stderr)
            sys.exit(3)
        target.unlink()
        print(json.dumps({"deleted": True}))
        sys.exit(0)
    fail("unexpected files op: " + op)

if args[0] == "run" and "--name" in args:
    # `run -i --rm --name ...` (Chrome mode's tool): records a running container, then echoes stdin.
    name = values("--name")[0]
    path = objects / ("container-" + name + ".json")
    if path.exists():
        fail('Conflict. The container name "/' + name + '" is already in use.')
    save(path, {"Name": "/" + name, "Id": os.urandom(32).hex(), "Config": {"Labels": labels()},
                "State": {"Running": True}})
    while True:
        line = sys.stdin.readline()
        if not line:
            break
        sys.stdout.write(line)
        sys.stdout.flush()
    sys.exit(0)

if args[0] == "create":
    name = values("--name")[0]
    kind = "container"
elif args[:2] in (["network", "create"], ["volume", "create"]):
    name = args[-1]
    kind = args[0]
else:
    name = None

if name:
    path = objects / (kind + "-" + name + ".json")
    if path.exists() and kind != "volume":
        fail(name + " already exists")
    identifier = os.urandom(32).hex()
    if kind == "container":
        obj = {"Name": "/" + name, "Id": identifier, "Config": {"Labels": labels()},
               "State": {"Running": False}}
        if labels().get("io.swarmhub.browser.role") == "door":
            obj["Config"]["Env"] = [key + "=" + os.environ[key] for key in values("-e") if key in os.environ]
            with (root / "envlog").open("a") as out:
                print(*(os.environ.get("SWARMHUB_SECRET_" + role, "")
                        for role in ("VIEW", "CONTROL", "TOOL")), file=out)
    elif kind == "network":
        obj = {"Name": name, "Id": identifier, "Labels": labels(), "Driver": "bridge",
               "Internal": "--internal" in args, "Ingress": False, "ConfigOnly": False,
               "Attachable": False, "ConfigFrom": {"Network": ""}, "Scope": "local",
               "EnableIPv4": True, "EnableIPv6": False, "IPAM": {"Driver": "default", "Options": None},
               "Options": dict(o.split("=", 1) for o in values("-o")), "Containers": {}}
    else:
        obj = {"Name": name, "Labels": labels(), "Driver": "local", "Scope": "local", "Options": None}
    if not path.exists():
        save(path, obj)
    print(name if kind == "volume" else identifier)
elif args[0] == "ps":
    filters = [item.split("=", 2) for item in values("--filter")]
    assert all(prefix == "label" for prefix, _, _ in filters)
    for path in objects.glob("container-*.json"):
        tags = json.loads(path.read_text())["Config"]["Labels"]
        if all(tags.get(key) == value for _, key, value in filters):
            print(tags["io.swarmhub.browser.bot"])
elif args[:2] in (["network", "ls"], ["volume", "ls"]):
    prefix, key, workspace = values("--filter")[0].split("=", 2)
    assert prefix == "label"
    for path in objects.glob(args[0] + "-*.json"):
        obj = json.loads(path.read_text())
        if obj["Labels"].get(key) == workspace:
            print(obj.get("Id", obj["Name"]))
elif args[0] == "start":
    path, obj = load("container", args[-1])
    obj["State"]["Running"] = True
    save(path, obj)
elif args[0] in ("stop", "rm"):
    path, obj = load("container", args[-1])
    if (root / "fail-chrome-rm").exists() and obj["Config"]["Labels"].get("io.swarmhub.browser.role") == "chrome":
        fail("cannot remove the Chrome tool (fixture)")
    path.unlink()
elif len(args) > 2 and args[0] in ("network", "volume") and args[1] == "rm":
    path, obj = load(args[0], args[-1])
    path.unlink()
    if args[0] == "volume":
        import shutil
        shutil.rmtree(objects / ("vol-" + obj["Name"]), ignore_errors=True)
else:
    fail("unexpected Docker invocation: " + " ".join(args))
