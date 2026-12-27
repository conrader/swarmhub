// Password, one-time-code and card-code values stay out of tool results.
// The first tests need only node. The end-to-end ones run real Chrome and Playwright MCP, so only inside the
// box image: docker run --rm --shm-size 512m -v "$PWD/browser-box:/src:ro" <image> node --test /src/test/protected-fields.test.mjs
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import { after, before, test } from "node:test";
import { startVisualProxy, targetOfTab } from "../cdp-visual.mjs";
import { parseTabs, startMcpProxy } from "../mcp-proxy.mjs";
import { cleanFile, MASK, ProtectedValues, savedFiles } from "../protected-fields.mjs";

test("a protected value is taken out in every form a tool prints it", () => {
  const values = new ProtectedValues();
  values.set("a", 'p"ss wörd&9', "password");
  values.set("b", "482913", "code");
  values.set("c", "737", "card");
  for (const text of [
    'typed p"ss wörd&9 here',
    JSON.stringify('p"ss wörd&9'),
    JSON.stringify(JSON.stringify({ v: 'p"ss wörd&9' })),
    `pw=${encodeURIComponent('p"ss wörd&9')}&x=1`,
    Buffer.from('p"ss wörd&9').toString("base64"),
  ]) {
    const out = values.redact(text);
    assert.ok(out.includes(MASK), `${text} -> ${out}`);
  }
  assert.equal(values.redact("code 482913, order 4829134"), `code ${MASK}, order 4829134`);
  assert.equal(values.redact('["4","8","2","9","1","3"]', { data: true }), `["${MASK}"]`);
  assert.equal(values.redact("Room 737"), "Room 737", "a short code never empties a snapshot");
  assert.equal(values.redact('### Result\n"737"', { data: true }), `### Result\n"${MASK}"`);
});

test("only files this call saved in the files folder are cleaned", () => {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "protected-")));
  const values = new ProtectedValues();
  values.set("a", "Invented-Pass-1", "password");
  const old = path.join(dir, "old.md");
  fs.writeFileSync(old, "Invented-Pass-1");
  fs.utimesSync(old, 1000, 1000);
  fs.writeFileSync(path.join(dir, "page.yml"), "- textbox: Invented-Pass-1");
  fs.writeFileSync(path.join(dir, "shot.png"), Buffer.from("\0Invented-Pass-1"));
  const found = savedFiles(dir, ["### Snapshot\n- [Snapshot](page.yml)\n- [x](old.md)\n- [s](shot.png)\n- [e](../../etc/hosts)"], "", Date.now());
  assert.deepEqual(found.sort(), [path.join(dir, "page.yml"), path.join(dir, "shot.png")]);
  for (const file of found) cleanFile(file, values);
  assert.equal(fs.readFileSync(path.join(dir, "page.yml"), "utf8"), `- textbox: ${MASK}`);
  assert.ok(fs.readFileSync(path.join(dir, "shot.png"), "latin1").includes("Invented-Pass-1"), "a picture is left alone");
  cleanFile(path.join(dir, "page.yml"), values, { reason: "a page did not answer" });
  assert.match(fs.readFileSync(path.join(dir, "page.yml"), "utf8"), /held back/);
  fs.rmSync(dir, { recursive: true });
});

test("a tab is found by Playwright's number and address, not by Chrome's own order", () => {
  const tabs = parseTabs("### Result\n- 0: [One [1]](https://a.test/)\n- 1: (current) [Two](https://b.test/x)");
  assert.deepEqual(tabs, [
    { index: 0, current: false, url: "https://a.test/" },
    { index: 1, current: true, url: "https://b.test/x" },
  ]);
  const pages = [{ id: "B", url: "https://b.test/x" }, { id: "A", url: "https://a.test/" }, { id: "B2", url: "https://b.test/x" }];
  assert.equal(targetOfTab(pages, tabs[0], [["A", "B", "B2"]]).id, "A");
  assert.equal(targetOfTab(pages, tabs[1], [["A", "B", "B2"]]).id, "B");
  assert.equal(targetOfTab(pages, { index: 2, url: "https://b.test/x" }, [["A", "B", "B2"]]).id, "B2");
  assert.equal(targetOfTab(pages, tabs[0], [["B", "A"]]).id, "A", "a different order: the only tab with this address");
  assert.throws(() => targetOfTab(pages, { index: 5, url: "https://b.test/x" }, [["A"]]), /Could not tell/);
});

const CHROME = "/usr/bin/google-chrome-stable";
const e2e = { skip: !fs.existsSync(CHROME) && "needs the box image", timeout: 90000 };
const PW = "Invented-Passw0rd-7";
const FRAME_PW = "Frame-Secret-88!";
const LATE = "Late-Value-55x";
const CODE = "604182";
const CSC = "391";
let rig;

const form = (pw) => `<form onsubmit="return false">
  <label>User <input name="user" value="visible-user"></label>
  <label>Password <input id="pw" type="password" name="password"></label>
  <button type="button" id="show" onclick="pw.type = pw.type === 'password' ? 'text' : 'password'">Show password</button></form>
  <script>
    // Chrome's autofill sets the value natively and then fires both events.
    const fill = (el, v) => { Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, v);
      el.dispatchEvent(new Event("input", { bubbles: true })); el.dispatchEvent(new Event("change", { bubbles: true })); };
    fill(pw, ${JSON.stringify(pw)});
  </script>`;
const pages = {
  "/main": (port) => `<title>Main</title><h1>Pay here</h1>${form(PW)}
    <label>Security code <input name="cvc" autocomplete="cc-csc" value="${CSC}"></label>
    <label>Code we sent <input autocomplete="one-time-code" value="${CODE}"></label>
    <div id="split">${[..."735190"].map((d) => `<input maxlength="1" size="1" value="${d}">`).join("")}</div>
    <iframe title="same" src="/frame"></iframe><iframe title="cross" src="http://other.test:${port}/frame"></iframe>`,
  "/frame": () => `<title>Frame</title>${form(FRAME_PW)}<div id="host"></div><script>
    const root = host.attachShadow({ mode: "open" });
    root.innerHTML = '<label>Late <input type="password" id="late"></label>';
    setTimeout(() => fill(root.getElementById("late"), ${JSON.stringify(LATE)}), 1200);</script>`,
  "/second": () => `<title>Second</title><p>Nothing secret</p>`,
};

before(async () => {
  if (e2e.skip) return;
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "protected-e2e-")));
  const files = path.join(dir, "files");
  fs.mkdirSync(files);
  const site = http.createServer((req, res) => {
    const page = pages[new URL(req.url, "http://x").pathname];
    res.writeHead(page ? 200 : 404, { "content-type": "text/html; charset=utf-8" });
    res.end(page ? page(site.address().port) : "");
  });
  await new Promise((r) => site.listen(0, "127.0.0.1", r));
  const chrome = spawn(CHROME, ["--headless=new", "--no-sandbox", "--disable-gpu", "--remote-debugging-port=9333", `--user-data-dir=${dir}/profile`,
    "--site-per-process", "--host-resolver-rules=MAP *.test 127.0.0.1", "--no-first-run", "about:blank"], { stdio: "ignore" });
  for (let i = 0; !(await fetch("http://127.0.0.1:9333/json/version").then((r) => r.ok, () => false)); i++) {
    assert.ok(i < 700, "Chrome did not start within 70 s"); // A busy machine reads it from disk slowly.
    await new Promise((r) => setTimeout(r, 100));
  }
  const visual = await startVisualProxy({ upstreamPort: 9333, listenPort: 0, controlPort: 0, filesDir: files, glideDelayMs: 0 });
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  process.env.CDP_ENDPOINT = `http://127.0.0.1:${visual.cdpPort}`;
  const mcp = startMcpProxy({ filesDir: files, controlPort: visual.controlPort, stdin, stdout, stderr: new PassThrough().resume() });
  const waiting = new Map();
  let buffer = "";
  stdout.on("data", (chunk) => {
    buffer += chunk;
    for (let at; (at = buffer.indexOf("\n")) >= 0; buffer = buffer.slice(at + 1)) {
      const msg = JSON.parse(buffer.slice(0, at));
      waiting.get(msg.id)?.(msg);
    }
  });
  let seq = 0;
  const rpc = (method, params) => new Promise((resolve) => {
    waiting.set(++seq, resolve);
    stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: seq, method, params })}\n`);
  });
  await rpc("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "test", version: "1" } });
  stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })}\n`);
  const tool = async (name, args = {}) => {
    const reply = await rpc("tools/call", { name, arguments: args });
    return (reply.result?.content || []).map((c) => c.text || "").join("\n");
  };
  rig = { dir, files, site, chrome, visual, mcp, tool, base: `http://main.test:${site.address().port}` };
});
after(async () => {
  if (!rig) return;
  rig.mcp.kill();
  rig.chrome.kill("SIGKILL");
  rig.site.closeAllConnections();
  rig.site.close();
  await rig.visual.close();
});

const SECRETS = [PW, FRAME_PW, LATE, CODE, "735190"];
function clean(text, what) {
  for (const secret of SECRETS) assert.ok(!text.includes(secret), `${what} shows ${secret}:\n${text}`);
}
const refOf = (snapshot, pattern) => pattern.exec(snapshot)?.[1];

test("snapshots, the ones other tools append, evaluations and files hide the values in all frames", e2e, async () => {
  const { tool, base, files } = rig;
  const opened = await tool("browser_navigate", { url: `${base}/main` });
  clean(opened, "browser_navigate");
  await new Promise((r) => setTimeout(r, 1500)); // The shadow field in both frames is filled now.
  const snap = await tool("browser_snapshot");
  clean(snap, "browser_snapshot");
  assert.ok(snap.includes("visible-user") && snap.includes("Pay here"), `the rest stays usable:\n${snap}`);
  assert.equal(snap.split("visible-user").length - 1, 3, "both frames are in the snapshot");
  assert.ok(snap.split(MASK).length - 1 >= 7, `filled fields say so:\n${snap}`);
  assert.ok(!new RegExp(`textbox[^\\n]*: "?${CSC}`).test(snap), snap);
  // "Show password" in the page and in the cross-origin frame.
  for (const ref of [...snap.matchAll(/button "Show password"[^\n]*\[ref=(\w+)\]/g)].map((m) => m[1])) {
    clean(await tool("browser_click", { element: "Show password", ref, target: ref }), "browser_click after show password");
  }
  clean(await tool("browser_snapshot"), "browser_snapshot after show password");
  clean(await tool("browser_find", { text: "Password" }), "browser_find");
  for (const fn of [
    "() => pw.value",
    "() => ({ all: [...document.querySelectorAll('input')].map((i) => i.value) })",
    "() => document.querySelector('iframe').contentDocument.getElementById('pw').value",
    "() => { const v = pw.value; pw.remove(); return 'taken ' + v; }",
  ]) {
    const out = await tool("browser_evaluate", { function: fn });
    clean(out, fn);
    assert.ok(out.includes(MASK), `${fn}: ${out}`);
    assert.ok(!out.includes(`"${CSC}"`), out);
  }
  assert.match(await tool("browser_evaluate", { function: "() => 6 * 7" }), /42/, "an ordinary answer passes");
  await tool("browser_snapshot", { filename: "kept.yml" });
  await tool("browser_evaluate", { function: "() => [...document.querySelectorAll('input')].map((i) => i.value).join('|') + ' end'", filename: "values.txt" });
  for (const name of ["kept.yml", "values.txt"]) {
    const text = fs.readFileSync(path.join(files, name), "utf8");
    clean(text, name);
    assert.ok(text.includes(MASK), `${name}: ${text}`);
  }
});

test("a dialog holds back an answer that cannot be checked and says why", e2e, async () => {
  const { tool } = rig;
  await tool("browser_evaluate", { function: "() => { setTimeout(() => alert('stop'), 300); return 1; }" });
  await new Promise((r) => setTimeout(r, 700));
  const held = await tool("browser_console_messages", { level: "info" });
  assert.ok(/held back this browser result: a dialog/.test(held) || /dialog/i.test(held), held);
  await tool("browser_handle_dialog", { accept: true });
  assert.match(await tool("browser_evaluate", { function: "() => 'after'" }), /after/);
});

test("the saved login goes to the current or the given tab, not to tab 0", e2e, async () => {
  const { tool, base } = rig;
  await tool("browser_tabs", { action: "new", url: `${base}/second` });
  await tool("browser_navigate", { url: `http://other.test:${new URL(base).port}/frame` });
  // There is no saved login here; the answer names the origin of the tab that was looked at.
  assert.match(await tool("browser_fill_saved_login"), /other\.test/, "the current tab");
  assert.match(await tool("browser_fill_saved_login", { tab: 0 }), /main\.test/, "the given tab");
  assert.match(await tool("browser_fill_saved_login", { tab: 9 }), /tab 9 does not exist/);
});

test("a hung background tab holds up neither browser_tabs select nor the saved login", e2e, async () => {
  const { tool, base } = rig;
  await tool("browser_tabs", { action: "select", index: 0 });
  await tool("browser_evaluate", { function: "() => { setTimeout(() => { const end = Date.now() + 14000; while (Date.now() < end); }, 800); return 1; }" });
  await tool("browser_tabs", { action: "select", index: 1 });
  await new Promise((r) => setTimeout(r, 2000)); // A background tab's timer runs once a second.
  const since = Date.now();
  const selected = await tool("browser_tabs", { action: "select", index: 1 });
  assert.match(selected, /- 0: \[.*\(not responding\)\]/, "the tab was hung");
  assert.match(selected, /- 1: \(current\)/);
  assert.match(await tool("browser_fill_saved_login"), /other\.test/, "still the current tab, not tab 0");
  assert.ok(Date.now() - since < 9000, `took ${Date.now() - since} ms`);
});
