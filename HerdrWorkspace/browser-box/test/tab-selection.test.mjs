// Which tab a saved login goes to, and how long browser_tabs may take. Needs only node.
import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { startMcpProxy } from "../mcp-proxy.mjs";

/** The proxy with a Playwright whose `browser_tabs` gives `tabs` after `delayMs`, and a control port that notes fills. */
async function rig(t, { tabs = "", delayMs = 0, ...options }) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "tab-selection-"));
  const fake = path.join(dir, "fake-pw.mjs");
  fs.writeFileSync(fake, `
    import readline from "node:readline";
    readline.createInterface({ input: process.stdin }).on("line", (line) => {
      const msg = JSON.parse(line);
      const text = msg.params?.name === "browser_tabs" ? ${JSON.stringify(tabs)} : "other tool";
      const answer = JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text }] } });
      setTimeout(() => console.log(answer), msg.params?.name === "browser_tabs" ? ${delayMs} : 0);
    });`);
  const fills = [];
  const control = http.createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const asked = JSON.parse(body);
    if (req.url === "/fill-saved-login") fills.push(asked);
    res.end(JSON.stringify(req.url === "/protect"
      ? { ok: true, texts: asked.texts }
      : { ok: true, filled: true, origin: new URL(asked.listedTab?.url || "https://none.test").origin }));
  });
  await new Promise((r) => control.listen(0, "127.0.0.1", r));
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const answers = [];
  const waiting = new Map();
  let buffer = "";
  stdout.on("data", (chunk) => {
    buffer += chunk;
    for (let at; (at = buffer.indexOf("\n")) >= 0; buffer = buffer.slice(at + 1)) {
      const msg = JSON.parse(buffer.slice(0, at));
      answers.push(msg);
      waiting.get(msg.id)?.(msg);
    }
  });
  const child = startMcpProxy({
    command: process.execPath, args: [fake], filesDir: dir, controlPort: control.address().port, stdin, stdout, ...options,
  });
  t.after(() => {
    child.kill();
    control.closeAllConnections();
    control.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });
  let seq = 0;
  const tool = (name, args = {}) => new Promise((resolve) => {
    const id = ++seq;
    waiting.set(id, (msg) => resolve({ id, isError: Boolean(msg.result.isError), text: msg.result.content[0].text }));
    stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name, arguments: args } }) + "\n");
  });
  return { tool, fills, answers };
}

const TABS = "### Result\n- 0: [Shop](https://shop.test/login)\n- 1: (current) [Bank](https://bank.test/login)\n- 2: [Mail](https://mail.test/)";

test("a saved login goes to the current tab, or to the one that is given", async (t) => {
  const { tool, fills } = await rig(t, { tabs: TABS });
  assert.match((await tool("browser_fill_saved_login")).text, /on https:\/\/bank\.test/);
  assert.match((await tool("browser_fill_saved_login", { tab: 0 })).text, /on https:\/\/shop\.test/);
  assert.deepEqual(fills.map((f) => f.listedTab), [
    { index: 1, url: "https://bank.test/login" },
    { index: 0, url: "https://shop.test/login" },
  ]);
});

test("a tab that does not exist or is no number fills nothing", async (t) => {
  const { tool, fills } = await rig(t, { tabs: TABS });
  for (const [tab, why] of [[9, /tab 9 does not exist \(3 open\)/], [-1, /whole number/], ["1", /whole number/], [0.5, /whole number/]]) {
    const { isError, text } = await tool("browser_fill_saved_login", { tab });
    assert.ok(isError && why.test(text), text);
  }
  assert.deepEqual(fills, []);
});

test("no tab is guessed when the list is late, empty or has no current tab", async (t) => {
  const late = await rig(t, { tabs: TABS, delayMs: 1500, listTimeoutMs: 200 });
  const empty = await rig(t, { tabs: "### Result" });
  const none = await rig(t, { tabs: "- 0: [Shop](https://shop.test/login)\n- 1: [Bank](https://bank.test/login)" });
  for (const [{ tool, fills }, why] of [[late, /could not be listed/], [empty, /could not be listed/], [none, /no open tab is the current one/]]) {
    const { isError, text } = await tool("browser_fill_saved_login");
    assert.ok(isError && why.test(text) && /Nothing was filled/.test(text), text);
    assert.deepEqual(fills, []);
  }
});

test("browser_tabs select has a time limit, and its late answer is not sent a second time", async (t) => {
  const { tool, answers } = await rig(t, { tabs: TABS, delayMs: 700, tabsTimeoutMs: 200 });
  const since = Date.now();
  const { id, isError, text } = await tool("browser_tabs", { action: "select", index: 1 });
  assert.ok(Date.now() - since < 600, "it did not wait for Playwright");
  assert.ok(isError && /select of tab 1 did not finish/.test(text), text);
  assert.match((await tool("browser_click")).text, /other tool/, "other tools go on");
  await new Promise((r) => setTimeout(r, 900));
  assert.equal(answers.filter((msg) => msg.id === id).length, 1);
});

test("a browser_tabs answer in time is passed on", async (t) => {
  const { tool } = await rig(t, { tabs: TABS, tabsTimeoutMs: 2000 });
  const { isError, text } = await tool("browser_tabs", { action: "select", index: 1 });
  assert.ok(!isError && text === TABS, text);
});
