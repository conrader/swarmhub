import { test, beforeEach } from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { fakeChrome, FakeWebSocket, fakeTimers, flush } from "./fake-chrome.mjs";
import { createLink, readInvitation, waitingText, FORGET_TOKEN } from "../../Resources/ChromeExtension/link.js";
import { createTabs } from "../../Resources/ChromeExtension/tabs.js";

const SERVER = "https://dmt.example.ts.net";
const TOKEN = "ab".repeat(32);
const UA = "Mozilla/5.0 (Macintosh) Chrome/131.0.0.0";

beforeEach(() => FakeWebSocket.reset());

function setup({ paired = true } = {}) {
  const chrome = fakeChrome();
  if (paired) Object.assign(chrome._store, { server: "https://dmt.example.ts.net", token: TOKEN });
  const timers = fakeTimers();
  let link;
  const tabs = createTabs({ chrome, send: (m) => link.send(m) });
  link = createLink({ chrome, WebSocket: FakeWebSocket, now: timers.now, setTimer: timers.setTimer, tabs, userAgent: UA });
  return { chrome, timers, tabs, link };
}

/// Connects with the stored token and lets the server welcome it.
async function welcomed(env) {
  await env.link.connect();
  const ws = FakeWebSocket.last();
  ws._open();
  await flush();
  await ws._message({ type: "welcome", bot: "Ada", group: "SwarmHub · Ada" });
  await flush();
  return ws;
}

function seedGroup(chrome) {
  const title = "SwarmHub · Ada";
  const groupId = chrome._addGroup(title);
  const pairingId = createHash("sha256").update(JSON.stringify(["SwarmHub tab group", SERVER, TOKEN])).digest("hex");
  chrome._session.group = { pairingId, groupId, title };
  return groupId;
}

test("refuses an http server address", async () => {
  const { link } = setup({ paired: false });
  for (const server of ["http://dmt.example", "ftp://dmt.example", "dmt.example", "http://localhost.evil.example", "https://user:pw@dmt.example"]) {
    await assert.rejects(link.pair(server, "123456", "Mac"), /https/, server);
  }
  assert.equal(FakeWebSocket.instances.length, 0, "no socket to a refused address");

  link.pair("http://localhost:8787", "123456", "Mac").catch(() => {});
  await flush();
  assert.equal(FakeWebSocket.last().url, "ws://localhost:8787/api/browser-chrome/socket");
  link.pair("http://127.0.0.1:8787/", "123456", "Mac").catch(() => {});
  await flush();
  assert.equal(FakeWebSocket.last().url, "ws://127.0.0.1:8787/api/browser-chrome/socket");
  link.pair("https://dmt.example.ts.net/", "123456", "Mac").catch(() => {});
  await flush();
  assert.equal(FakeWebSocket.last().url, "wss://dmt.example.ts.net/api/browser-chrome/socket");
});

test("pairing waits for Allow and keeps the token", async () => {
  const { chrome, link } = setup({ paired: false });
  assert.equal(link.state().status, "Not paired");
  const paired = link.pair("https://dmt.example.ts.net", " 123456 ", "Konrad's MacBook");
  await flush();
  const ws = FakeWebSocket.last();
  assert.ok(!ws.url.includes("123456"));
  ws._open();
  await flush();
  assert.deepEqual(ws.messages()[0], { type: "pair", code: "123456", mac: "Konrad's MacBook", userAgent: UA });
  ws._message({ type: "waiting", bot: "Ada" });
  await flush();
  assert.equal(link.state().status, "Waiting");
  assert.equal(link.state().bot, "Ada", "the bot Konrad is asked to allow");
  ws._message({ type: "paired", token: TOKEN, bot: "Ada", group: "SwarmHub · Ada" });
  await paired;
  assert.equal(chrome._store.token, TOKEN);
  assert.equal(chrome._store.server, "https://dmt.example.ts.net");
  assert.deepEqual(link.state(), { status: "Connected", server: "https://dmt.example.ts.net", bot: "Ada", reason: null, ask: null });
  assert.deepEqual(ws.messages().at(-1), { event: "state", paused: false, attached: 0 });
});

test("a denied pairing says why", async () => {
  const { chrome, link } = setup({ paired: false });
  const paired = link.pair("https://dmt.example.ts.net", "123456", "Mac");
  await flush();
  const ws = FakeWebSocket.last();
  ws._open();
  ws._message({ type: "refused", reason: "The pairing was not allowed in the SwarmHub app." });
  ws.close();
  await assert.rejects(paired, /not allowed/);
  assert.equal(chrome._store.token, undefined);
  assert.equal(link.state().status, "Not paired");
  assert.equal(link.state().reason, "The pairing was not allowed in the SwarmHub app.");
});

test("token goes in the first message, never the URL", async () => {
  const env = setup();
  await env.link.connect();
  const ws = FakeWebSocket.last();
  assert.equal(ws.url, "wss://dmt.example.ts.net/api/browser-chrome/socket");
  assert.ok(!ws.url.includes(TOKEN));
  ws._open();
  await flush();
  assert.deepEqual(ws.messages(), [{ type: "hello", token: TOKEN, version: "1", userAgent: UA }]);
  // Connecting again while connected does not open a second socket.
  await env.link.connect();
  assert.equal(FakeWebSocket.instances.length, 1);
});

test("reconnects with backoff and an alarm wakes it", async () => {
  const env = setup();
  const { chrome, timers, link } = env;
  await link.connect();
  assert.ok(chrome.alarms.created.has("swarmhub-keepalive"));
  assert.equal(chrome.alarms.created.get("swarmhub-keepalive").periodInMinutes, 0.5);

  FakeWebSocket.last()._drop();
  await flush();
  assert.equal(link.state().status, "Connecting");
  for (const delay of [1000, 2000, 4000]) {
    assert.deepEqual(timers.pending(), [delay]);
    await timers.advance(delay - 1);
    assert.equal(FakeWebSocket.instances.length, 1 + [1000, 2000, 4000].indexOf(delay));
    await timers.advance(1);
    FakeWebSocket.last()._drop();
    await flush();
  }
  assert.equal(FakeWebSocket.instances.length, 4);
  assert.deepEqual(timers.pending(), [8000]);
  // The worker slept through its timer; the alarm reconnects at once.
  chrome.alarms.fire("swarmhub-keepalive");
  await flush();
  assert.equal(FakeWebSocket.instances.length, 5);
  assert.deepEqual(timers.pending(), [15000], "the waiting retry is dropped; only the handshake deadline is left");
  // An alarm while connected does nothing.
  chrome.alarms.fire("swarmhub-keepalive");
  await flush();
  assert.equal(FakeWebSocket.instances.length, 5);

  // A welcome resets the backoff, and keeps the socket alive every 20 s.
  const ws = FakeWebSocket.last();
  ws._open();
  await ws._message({ type: "welcome", bot: "Ada", group: "SwarmHub · Ada" });
  await flush();
  assert.equal(link.state().status, "Connected");
  await timers.advance(20000);
  assert.deepEqual(ws.messages().filter((m) => m.event === "ping").length, 1);
  await timers.advance(20000);
  assert.deepEqual(ws.messages().filter((m) => m.event === "ping").length, 2);
  ws._drop();
  await flush();
  assert.deepEqual(timers.pending(), [1000], "back to 1 s, no ping left");
});

test("backoff stops at 60 s", async () => {
  const { timers, link } = setup();
  await link.connect();
  const seen = [];
  for (let i = 0; i < 9; i++) {
    FakeWebSocket.last()._drop();
    await flush();
    seen.push(timers.pending()[0]);
    await timers.advance(seen.at(-1));
  }
  assert.deepEqual(seen, [1000, 2000, 4000, 8000, 16000, 30000, 60000, 60000, 60000]);
});

test("a refused token is forgotten", async () => {
  const { chrome, timers, link } = setup();
  await link.connect();
  const ws = FakeWebSocket.last();
  ws._open();
  ws._message({ type: "refused", code: "not_paired", reason: "This Chrome is not paired with this server any more. Pair it again in the SwarmHub app." });
  ws.close();
  await flush();
  assert.equal(chrome._store.token, undefined);
  assert.equal(link.state().status, "Not paired");
  assert.match(link.state().reason, /not paired/);
  assert.deepEqual(timers.pending(), [], "no reconnect");
  chrome.alarms.fire("swarmhub-keepalive");
  await flush();
  assert.equal(FakeWebSocket.instances.length, 1, "nothing to reconnect with");
});

test("a token paired for another bot is forgotten too", async () => {
  const { chrome, timers, link } = setup();
  await link.connect();
  const ws = FakeWebSocket.last();
  ws._open();
  ws._message({ type: "refused", code: "holder_changed", reason: "Chrome was paired for Ada; pair it again for Ben." });
  ws.close();
  await flush();
  assert.equal(chrome._store.token, undefined);
  assert.equal(link.state().status, "Not paired");
  assert.equal(link.state().reason, "Chrome was paired for Ada; pair it again for Ben.");
  assert.deepEqual(timers.pending(), [], "no reconnect");
  assert.deepEqual([...FORGET_TOKEN].sort(), ["holder_changed", "not_paired"]);
});

test("the waiting popup names where to Allow", () => {
  assert.equal(waitingText("Ada"), "Allow it in SwarmHub → Ada → Details → Desktop.");
  assert.equal(waitingText(null), "Allow it in SwarmHub → Details → Desktop.");
  assert.equal(waitingText(""), "Allow it in SwarmHub → Details → Desktop.");
});

test("calls are answered, errors as text", async () => {
  const env = setup();
  const group = seedGroup(env.chrome);
  env.chrome._addTab({ id: 1, url: "https://a.example", groupId: group });
  env.chrome._addTab({ id: 5, url: "https://bank.example" });
  const ws = await welcomed(env);
  ws.sent.length = 0;
  ws._message({ id: 1, method: "listTabs", params: {} });
  ws._message({ id: 2, method: "attach", params: { tabId: 1 } });
  ws._message({ id: 3, method: "attach", params: { tabId: 5 } });
  await flush();
  ws._message({ id: 4, method: "cdp", params: { tabId: 1, method: "Page.navigate", params: { url: "https://a.example/2" } } });
  ws._message({ id: 5, method: "nonsense", params: {} });
  await flush();
  const answers = Object.fromEntries(ws.messages().filter((m) => "id" in m).map((m) => [m.id, m]));
  assert.deepEqual(answers[1].result.map((t) => t.tabId), [1]);
  assert.equal(answers[2].result.targetId, "T1");
  assert.deepEqual(answers[3], { id: 3, error: "This tab is not in the SwarmHub group." });
  assert.deepEqual(answers[4], { id: 4, result: {} });
  assert.match(answers[5].error, /nonsense/);
});

test("socket close detaches everything", async () => {
  const env = setup();
  const group = seedGroup(env.chrome);
  env.chrome._addTab({ id: 1, groupId: group });
  env.chrome._addTab({ id: 2, groupId: group });
  const ws = await welcomed(env);
  await env.tabs.attach(1);
  await env.tabs.attach(2);
  assert.equal(env.chrome.debugger._attached.size, 2);
  ws._drop();
  await flush();
  assert.equal(env.chrome.debugger._attached.size, 0);
});

test("askUnpause shows a badge and a line", async () => {
  const env = setup();
  const ws = await welcomed(env);
  await env.tabs.setPaused(true);
  ws._message({ method: "askUnpause", params: { bot: "Ada" } });
  await flush();
  assert.equal(env.chrome.action.badge, "!");
  assert.equal(env.link.state().ask, "Ada asks you to switch Pause off.");
  await env.link.setPaused(false);
  assert.equal(env.chrome.action.badge, "");
  assert.equal(env.link.state().ask, null);
});

test("unpair forgets the token and closes the socket", async () => {
  const env = setup();
  const ws = await welcomed(env);
  await env.link.unpair();
  assert.equal(ws.readyState, 3);
  assert.equal(env.chrome._store.token, undefined);
  assert.equal(env.link.state().status, "Not paired");
  assert.deepEqual(env.timers.pending(), []);
});

test("other refusals keep the token and back off", async () => {
  for (const refusal of [
    { type: "refused", code: "no_holder", reason: "No bot on this server has the browser." },
    { type: "refused", code: "unavailable", reason: "The server could not check this Chrome right now." },
    { type: "refused", reason: "An older server without a code." },
  ]) {
    FakeWebSocket.reset();
    const { chrome, timers, link } = setup();
    await link.connect();
    const ws = FakeWebSocket.last();
    ws._open();
    ws._message(refusal);
    ws.close();
    await flush();
    assert.equal(chrome._store.token, TOKEN, refusal.reason);
    assert.equal(link.state().status, "Connecting");
    assert.equal(link.state().reason, refusal.reason);
    assert.deepEqual(timers.pending(), [1000]);
  }
});

test("a refused frame inside a session is ignored", async () => {
  const env = setup();
  const ws = await welcomed(env);
  ws._message({ type: "refused", code: "not_paired", reason: "x" });
  await flush();
  assert.equal(env.chrome._store.token, TOKEN);
  assert.equal(env.link.state().status, "Connected");
});

test("an attach racing the socket's drop leaves nothing attached", async () => {
  const env = setup();
  const group = seedGroup(env.chrome);
  env.chrome._addTab({ id: 1, groupId: group });
  const ws = await welcomed(env);
  let open;
  env.chrome.debugger.gate = new Promise((resolve) => { open = resolve; });
  ws._message({ id: 1, method: "attach", params: { tabId: 1 } });
  await flush();
  ws._drop();
  await flush();
  env.chrome.debugger.gate = null;
  open();
  await flush();
  assert.equal(env.chrome.debugger._attached.size, 0);
  assert.equal(env.tabs.status().attached, 0);
});

test("answers and events too large for the link are not sent", async () => {
  const env = setup();
  const group = seedGroup(env.chrome);
  env.chrome._addTab({ id: 1, groupId: group });
  const ws = await welcomed(env);
  await env.tabs.attach(1);
  const big = "A".repeat(Math.round(4.2 * 1024 * 1024));
  env.chrome.debugger.responses["Page.captureScreenshot"] = { data: big };
  ws.sent.length = 0;
  ws._message({ id: 7, method: "cdp", params: { tabId: 1, method: "Page.captureScreenshot", params: {} } });
  await flush();
  assert.deepEqual(ws.messages(), [
    { id: 7, error: "The answer is too large for the link (4.2 MiB). Try a smaller screenshot or element." },
  ]);
  ws.sent.length = 0;
  env.chrome.debugger.onEvent.fire({ tabId: 1 }, "Network.dataReceived", { data: big });
  env.chrome.debugger.onEvent.fire({ tabId: 1 }, "Page.loadEventFired", {});
  assert.deepEqual(ws.messages().map((m) => m.method), ["Page.loadEventFired"]);
  // Just under the cap still goes through.
  env.chrome.debugger.responses["Page.captureScreenshot"] = { data: "A".repeat(3 * 1024 * 1024) };
  ws.sent.length = 0;
  ws._message({ id: 8, method: "cdp", params: { tabId: 1, method: "Page.captureScreenshot", params: {} } });
  await flush();
  assert.equal(ws.messages()[0].result.data.length, 3 * 1024 * 1024);
});

test("invitations carry a canonical server, holder and editable label", () => {
  const invite = {
    server: "https://box.example.ts.net/",
    code: "ab".repeat(32),
    bot: "ana-id",
    botName: "Ana",
    mac: "Office Mac",
  };
  const paste = (value) => readInvitation("SwarmHub pairing " + JSON.stringify(value));
  assert.deepEqual(paste(invite), { ...invite, server: "https://box.example.ts.net" });
  assert.equal(readInvitation(invite.code), null);
  assert.throws(() => paste({ ...invite, server: "http://example.test" }));
  assert.throws(() => paste({ ...invite, code: "ABCD-2345" }));
});

test("a verified pairing reconnects to its own group only", async () => {
  const env = setup();
  const first = await welcomed(env);
  const { tabId } = await env.tabs.createTab("about:blank");
  const previous = env.chrome._tabs.get(tabId).groupId;
  const manual = env.chrome._addGroup("SwarmHub · Ada");
  env.chrome._addTab({ id: 1, groupId: manual });

  first._drop();
  assert.deepEqual(await env.tabs.listTabs(), []);
  let ws = await welcomed(env);
  assert.deepEqual((await env.tabs.listTabs()).map((tab) => tab.tabId), [tabId]);

  for (const [server, token] of [[SERVER, "cd".repeat(32)], ["https://other.example", TOKEN]]) {
    ws._drop();
    Object.assign(env.chrome._store, { server, token });
    ws = await welcomed(env);
    assert.deepEqual(await env.tabs.listTabs(), []);
    await assert.rejects(env.tabs.attach(tabId), /not in the SwarmHub group/);
    await assert.rejects(env.tabs.attach(1), /not in the SwarmHub group/);
  }
  const created = await env.tabs.createTab("about:blank");
  assert.notEqual(env.chrome._tabs.get(created.tabId).groupId, previous);
  assert.equal(env.chrome._tabs.get(tabId).groupId, previous);
});

test("pair approval and subsequent token hello select the same pin", async () => {
  const env = setup({ paired: false });
  const pending = env.link.pair(SERVER, "code", "Mac");
  await flush();
  const ws = FakeWebSocket.last();
  ws._open();
  const approved = ws._message({ type: "paired", token: TOKEN, bot: "Ada" });
  const call = ws._message({ id: 1, method: "createTab", params: {} });
  await Promise.all([pending, approved, call]);
  const { tabId } = ws.messages().find((message) => message.id === 1).result;
  ws._drop();
  await welcomed(env);
  assert.deepEqual((await env.tabs.listTabs()).map((tab) => tab.tabId), [tabId]);
});
