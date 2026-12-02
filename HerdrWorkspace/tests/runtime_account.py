"""Read account status through the authenticated workspace and its Core machine, using literal launch templates."""
import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def fixtures(root, templates, bridge):
    helper = root / "account-tools/swarmhub-herdr"
    helper.parent.mkdir()
    helper.symlink_to(bridge)
    cli = root / "cli-account"
    cli.write_text("""#!/usr/bin/python3
import json, os, sys, time
from pathlib import Path
fixture = Path(os.environ['ACCOUNT_FIXTURE'])
if sys.argv[1:] == ['login', '--device-auth']:
    print('https://example.test/' + fixture.stem, flush=True)
    time.sleep(60)
    sys.exit(0)
with fixture.with_suffix('.calls').open('a') as calls:
    calls.write('call\\n')
value = json.loads(fixture.read_text())
if sys.argv[1:4] == ['auth','status','--json']:
    print(json.dumps(value))
    sys.exit(0 if value.get('loggedIn') else 1)
assert sys.argv[1] == 'app-server' and 'check_for_update_on_startup=false' in sys.argv
for line in sys.stdin:
    message=json.loads(line)
    method=message['method']
    if method=='initialized':continue
    if method=='initialize':
        result={}
    else:
        assert method=='account/read' and message['params']=={'refreshToken':False}
        result=value
    print(json.dumps({'id':message['id'],'result':result}),flush=True)
""")
    cli.chmod(0o700)
    def add(name, provider, data):
        f = root / (name + ".json")
        f.write_text(json.dumps(data))
        (templates / (name + ".md")).write_text(
            f"---\ndescription: Account fixture\ncommand: SWARMHUB_{provider.upper()}_BIN={cli} "
            f"ACCOUNT_FIXTURE={f} {helper} run-{provider}\n---\n")
    add("account-plus", "codex", {"account":{"type":"chatgpt","email":"private@example.test","planType":"plus"}})
    add("account-key", "codex", {"account":{"type":"apiKey","credential":"secret"}})
    add("account-external", "codex", {"account":None,"requiresOpenaiAuth":False})
    add("account-absent", "codex", {"account":None,"requiresOpenaiAuth":True})
    add("account-max", "claude", {"loggedIn":True,"subscriptionType":"max","authMethod":"claude.ai","organizationId":"private"})
    add("account-logout", "claude", {"loggedIn":False,"error":"private diagnostic"})
    add("account-error", "claude", {"error":"private diagnostic"})


def exercise(root, request, until):
    def status(template):
        return request("/api/runtime-account/" + template)
    # `sign_in`: the server can sign these programs in from the app; a template it cannot leaves it out.
    plus = {"state":"signed_in","billing":"Subscription · Plus","sign_in":True}
    with ThreadPoolExecutor(max_workers=5) as pool:
        assert list(pool.map(status, ["account-plus"] * 5)) == [plus] * 5
    assert (root / "account-plus.calls").read_text().splitlines() == ["call"]
    for template, expected in [
        ("account-key", {"state":"signed_in", "billing":"API key", "sign_in":True}),
        ("account-max", {"state":"signed_in", "billing":"Subscription · Max", "sign_in":True}),
        ("account-logout", {"state":"signed_out", "sign_in":True}), ("account-absent", {"state":"signed_out", "sign_in":True}),
        ("account-external", {"state":"unreported", "sign_in":True}), ("account-error", {"state":"unreported", "sign_in":True}),
        ("fixture", {"state":"unreported"}), ("missing-template", {"state":"unreported"}),
    ]:
        assert status(template) == expected, template
    print("Account labels matched the selected CLI and launch environment. Concurrent reads shared one probe.")

    def sign_in(template):
        return request(f"/api/runtime-account/{template}/sign-in", {})["agent"]

    first = sign_in("account-plus")
    with ThreadPoolExecutor(max_workers=2) as pool:
        second, reopened = pool.map(sign_in, ["account-key", "account-key"])
    assert second == reopened
    assert first != second, ("two templates shared one live sign-in", first, second)
    for template, agent in [("account-plus", first), ("account-key", second)]:
        assert sign_in(template) == agent
        path = f"/api/runtime-account/sign-in/{agent['address']}/{agent['created_ms']}"
        until(lambda: request(path).get("url") == "https://example.test/" + template)
