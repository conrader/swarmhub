import { test } from "node:test";
import assert from "node:assert/strict";
import { fakeChrome, flush } from "./fake-chrome.mjs";
import { createTabs } from "../../Resources/ChromeExtension/tabs.js";

const NOT_IN_GROUP = "This tab is not in the SwarmHub group.";

/// A Chrome with Ada's group (tabs 1 and 2) and Konrad's "Bank" tab 5 outside it.
function setup() {
  const chrome = fakeChrome();
  const group = chrome._addGroup("SwarmHub · Ada");
  chrome._session.group = { pairingId: "pairing-1", groupId: group, title: "SwarmHub · Ada" };
  chrome._addTab({ id: 1, url: "https://a.example", title: "A", groupId: group });
  chrome._addTab({ id: 2, url: "https://b.example", title: "B", groupId: group });
  chrome._addTab({ id: 5, url: "https://bank.example", title: "Bank" });
  const sent = [];
  const tabs = createTabs({ chrome, send: (m) => sent.push(m) });
  tabs.setSession("pairing-1", "Ada");
  return { chrome, group, sent, tabs };
}

const attaches = (chrome, tabId) =>
  chrome.debugger.calls.filter(([op, target]) => op === "attach" && target.tabId === tabId).length;

test("group title", () => {
  const { tabs } = setup();
  assert.equal(tabs.groupTitle("Ada"), "SwarmHub · Ada");
});

test("never_attaches_outside_the_group", async () => {
  const { chrome, sent, tabs } = setup();
  await assert.rejects(tabs.attach(5), { message: NOT_IN_GROUP });
  assert.equal(attaches(chrome, 5), 0, "chrome.debugger.attach never called on the Bank tab");
  await assert.rejects(tabs.cdp(5, undefined, "Runtime.evaluate", { expression: "document.cookie" }), {
    message: NOT_IN_GROUP,
  });
  assert.ok(!chrome.debugger.calls.some(([op, t]) => op === "sendCommand" && t.tabId === 5));

  const listed = await tabs.listTabs();
  assert.deepEqual(listed.map((t) => t.tabId).sort(), [1, 2]);

  const info = await tabs.attach(1);
  assert.equal(info.targetId, "T1");
  assert.equal(info.browserContextId, "CTX");
  assert.equal(info.url, "https://a.example");
  // Attaching again is fine and does not call Chrome again.
  assert.equal((await tabs.attach(1)).targetId, "T1");
  assert.equal(attaches(chrome, 1), 1);

  sent.length = 0;
  chrome.debugger.onEvent.fire({ tabId: 5 }, "Page.loadEventFired", { timestamp: 1 });
  chrome.debugger.onEvent.fire({ tabId: 2 }, "Page.loadEventFired", { timestamp: 1 });
  assert.deepEqual(sent, [], "events from tabs we did not attach are ignored");
  chrome.debugger.onEvent.fire({ tabId: 1 }, "Page.loadEventFired", { timestamp: 2 });
  chrome.debugger.onEvent.fire({ tabId: 1, sessionId: "C1" }, "Runtime.consoleAPICalled", { type: "log" });
  assert.deepEqual(sent, [
    { event: "cdp", tabId: 1, method: "Page.loadEventFired", params: { timestamp: 2 } },
    { event: "cdp", tabId: 1, sessionId: "C1", method: "Runtime.consoleAPICalled", params: { type: "log" } },
  ]);

  assert.deepEqual(await tabs.cdp(1, undefined, "Page.navigate", { url: "https://a.example/x" }), {});
  // Re-checked at call time: the tab left the group without Chrome telling us yet.
  chrome._tabs.get(1).groupId = -1;
  await assert.rejects(tabs.cdp(1, undefined, "Runtime.evaluate", {}), { message: NOT_IN_GROUP });
  // A tab with no group at all, or a group with another title, is outside too.
  const other = chrome._addGroup("Work");
  chrome._addTab({ id: 6, groupId: other });
  await assert.rejects(tabs.attach(6), { message: NOT_IN_GROUP });
  await assert.rejects(tabs.closeTab(5), { message: NOT_IN_GROUP });
  assert.ok(chrome._tabs.has(5));
});

test("cdp refuses denied methods and tabs it did not attach", async () => {
  const { chrome, tabs } = setup();
  await tabs.attach(1);
  await assert.rejects(tabs.cdp(1, undefined, "Browser.close", {}), /Browser\.close is not available/);
  await assert.rejects(tabs.cdp(1, undefined, "Target.createTarget", { url: "x" }), /not available/);
  await assert.rejects(tabs.cdp(1, undefined, "Target.getTargetInfo", { targetId: "T5" }), /not available/);
  await assert.rejects(tabs.cdp(2, undefined, "Page.navigate", { url: "x" }), /not attached/);
  const sends = chrome.debugger.calls.filter(([op]) => op === "sendCommand").map(([, , m]) => m);
  assert.deepEqual(sends, ["Target.getTargetInfo"], "only the attach's own lookup reached Chrome");
  await tabs.cdp(1, "C1", "Runtime.enable", {});
  assert.deepEqual(chrome.debugger.calls.at(-1), ["sendCommand", { tabId: 1, sessionId: "C1" }, "Runtime.enable", {}]);
});

test("tab_leaving_the_group_is_detached", async () => {
  const { chrome, group, sent, tabs } = setup();
  await tabs.attach(1);
  await tabs.attach(2);
  sent.length = 0;
  chrome._setGroup(1, -1);
  // Forgotten before any await: an event that follows at once is not forwarded.
  assert.equal(tabs.status().attached, 1);
  chrome.debugger.onEvent.fire({ tabId: 1 }, "Runtime.consoleAPICalled", { type: "log" });
  assert.ok(!sent.some((m) => m.event === "cdp"));
  await flush();
  assert.ok(!chrome.debugger._attached.has(1), "detached at once");
  assert.ok(chrome.debugger._attached.has(2));
  assert.deepEqual(sent.filter((m) => m.event === "detached"), [{ event: "detached", tabId: 1 }]);
  assert.deepEqual(sent.filter((m) => m.event === "state").at(-1), { event: "state", paused: false, attached: 1 });
  // Events from it are no longer forwarded.
  sent.length = 0;
  chrome.debugger.onEvent.fire({ tabId: 1 }, "Page.loadEventFired", {});
  assert.deepEqual(sent, []);

  // Dragged into the group: offered to the bot.
  chrome._setGroup(5, group);
  await flush();
  assert.deepEqual(sent, [{ event: "tabAdded", tabId: 5 }]);
  assert.equal(attaches(chrome, 5), 0, "offered, not attached until asked");

  // The bot's tab closed.
  sent.length = 0;
  await chrome.tabs.remove(2);
  await flush();
  assert.deepEqual(sent.filter((m) => m.event === "tabRemoved"), [{ event: "tabRemoved", tabId: 2 }]);
  assert.equal(sent.filter((m) => m.event === "detached").length, 0);

  // The group renamed: nothing stays attached to it.
  await tabs.attach(5);
  sent.length = 0;
  await chrome.tabGroups.update(group, { title: "Mine now" });
  await flush();
  assert.ok(!chrome.debugger._attached.has(5));
  assert.deepEqual(sent.filter((m) => m.event === "detached"), [{ event: "detached", tabId: 5 }]);
});

test("a popup from a group tab joins the group", async () => {
  const { chrome, group, sent, tabs } = setup();
  await tabs.attach(1);
  sent.length = 0;
  const popup = await chrome.tabs.create({ url: "https://a.example/login", openerTabId: 1 });
  await flush();
  assert.equal(chrome._tabs.get(popup.id).groupId, group);
  assert.deepEqual(sent.filter((m) => m.event === "tabAdded"), [{ event: "tabAdded", tabId: popup.id }]);

  // A tab Konrad opens from his own tab stays his.
  sent.length = 0;
  const own = await chrome.tabs.create({ url: "https://bank.example/statement", openerTabId: 5 });
  await flush();
  assert.equal(chrome._tabs.get(own.id).groupId, -1);
  assert.deepEqual(sent, []);
});

test("createTab opens tabs in the group, creating it once", async () => {
  const chrome = fakeChrome();
  const tabs = createTabs({ chrome, send: () => {} });
  tabs.setSession("pairing-1", "Ada");
  const { tabId } = await tabs.createTab("about:blank");
  const tab = chrome._tabs.get(tabId);
  const [group] = await chrome.tabGroups.query({ title: "SwarmHub · Ada" });
  assert.ok(group, "group created and titled");
  assert.equal(tab.groupId, group.id);
  const second = await tabs.createTab("https://example.com/");
  assert.equal(chrome._tabs.get(second.tabId).groupId, group.id);
  assert.equal((await chrome.tabGroups.query({})).length, 1);
  await assert.rejects(tabs.createTab("file:///etc/passwd"), /can't be opened/);

  await tabs.attach(second.tabId);
  await tabs.closeTab(second.tabId);
  assert.ok(!chrome._tabs.has(second.tabId));
  assert.ok(!chrome.debugger._attached.has(second.tabId));
});

test("cancel on Chrome's bar pauses", async () => {
  const { chrome, sent, tabs } = setup();
  await tabs.attach(1);
  await tabs.attach(2);
  sent.length = 0;
  // Konrad clicks Cancel on "… started debugging this browser": Chrome detaches every debugger.
  chrome.debugger._attached.delete(1);
  chrome.debugger.onDetach.fire({ tabId: 1 }, "canceled_by_user");
  await flush();
  assert.ok(!chrome.debugger._attached.has(2), "detachAll");
  assert.deepEqual(sent.filter((m) => m.event === "state").at(-1), { event: "state", paused: true, attached: 0 });
  assert.ok(sent.some((m) => m.event === "detached" && m.tabId === 1));
  assert.equal(tabs.status().paused, true);
  await assert.rejects(tabs.attach(1), { message: "Paused in Chrome." });
  await assert.rejects(tabs.cdp(1, undefined, "Page.reload", {}), { message: "Paused in Chrome." });
  assert.equal(chrome._store.paused, true, "Pause survives the worker sleeping");

  // A worker that wakes up later starts paused.
  const again = createTabs({ chrome, send: () => {} });
  await again.restore();
  again.setSession("pairing-1", "Ada");
  await assert.rejects(again.attach(1), { message: "Paused in Chrome." });

  sent.length = 0;
  await tabs.setPaused(false);
  assert.deepEqual(sent, [{ event: "state", paused: false, attached: 0 }]);
  assert.equal((await tabs.attach(1)).targetId, "T1");
});

test("detachAll detaches every tab", async () => {
  const { chrome, tabs } = setup();
  await tabs.attach(1);
  await tabs.attach(2);
  assert.deepEqual(await tabs.detachAll(), {});
  assert.equal(chrome.debugger._attached.size, 0);
  assert.equal(tabs.status().attached, 0);
  // A tab Chrome already let go of does not stop the others.
  await tabs.attach(1);
  await tabs.attach(2);
  chrome.debugger._attached.delete(1);
  await tabs.detachAll();
  assert.equal(chrome.debugger._attached.size, 0);
});

test("an attach racing detachAll or Pause leaves nothing attached", async () => {
  for (const cancel of [(tabs) => tabs.detachAll(), (tabs) => tabs.setPaused(true)]) {
    const { chrome, tabs } = setup();
    let open;
    chrome.debugger.gate = new Promise((resolve) => { open = resolve; });
    const attach = tabs.attach(1);
    await flush();
    await cancel(tabs);
    chrome.debugger.gate = null;
    open();
    await assert.rejects(attach);
    assert.equal(chrome.debugger._attached.size, 0);
    assert.equal(tabs.status().attached, 0);
  }
});

test("a woken worker lets go of debuggers it left attached", async () => {
  const chrome = fakeChrome();
  chrome._addTab({ id: 1 });
  chrome._addTab({ id: 2 });
  chrome.debugger._attached.add(1);
  const tabs = createTabs({ chrome, send: () => {} });
  await tabs.restore();
  assert.equal(chrome.debugger._attached.size, 0);
  assert.deepEqual(chrome.debugger.calls.filter(([op]) => op === "detach").map(([, t]) => t), [{ tabId: 1 }]);
});

test("the group createTab made is pinned; a look-alike group is not the bot's", async () => {
  const chrome = fakeChrome();
  const tabs = createTabs({ chrome, send: () => {} });
  tabs.setSession("pairing-1", "Ada");
  const { tabId } = await tabs.createTab("about:blank");
  const pinned = chrome._tabs.get(tabId).groupId;
  assert.equal(chrome._session.group.groupId, pinned);
  // Another group with the same title (made by hand, or by a page that names a group) is not adopted.
  const lookalike = chrome._addGroup("SwarmHub · Ada");
  chrome._addTab({ id: 9, groupId: lookalike });
  await assert.rejects(tabs.attach(9), { message: NOT_IN_GROUP });
  assert.deepEqual((await tabs.listTabs()).map((t) => t.tabId), [tabId]);
  await tabs.attach(tabId);
  // If the pinned group goes away, a same-title group still belongs to the user.
  await tabs.closeTab(tabId);
  assert.ok(!chrome._groups.has(pinned));
  await assert.rejects(tabs.attach(9), { message: NOT_IN_GROUP });
  const replacement = await tabs.createTab("about:blank");
  const replacementGroup = chrome._tabs.get(replacement.tabId).groupId;
  assert.notEqual(replacementGroup, lookalike);
  // A worker that wakes up keeps the verified pin.
  const again = createTabs({ chrome, send: () => {} });
  await again.setSession("pairing-1", "Ada");
  assert.deepEqual((await again.listTabs()).map((t) => t.tabId), [replacement.tabId]);
  // Renaming the pinned group also excludes it.
  await chrome.tabGroups.update(replacementGroup, { title: "Mine" });
  await assert.rejects(again.attach(replacement.tabId), { message: NOT_IN_GROUP });
  await assert.rejects(again.attach(9), { message: NOT_IN_GROUP });
});

test("legacy title-only pins are ignored without touching their tabs", async () => {
  const chrome = fakeChrome();
  const legacy = chrome._addGroup("SwarmHub · Ada");
  chrome._addTab({ id: 1, groupId: legacy });
  chrome._session.group = { bot: "Ada", groupId: legacy };
  const tabs = createTabs({ chrome, send: () => {} });
  await tabs.setSession("pairing-1", "Ada");
  assert.deepEqual(await tabs.listTabs(), []);
  await assert.rejects(tabs.attach(1), { message: NOT_IN_GROUP });
  const created = await tabs.createTab("about:blank");
  assert.notEqual(chrome._tabs.get(created.tabId).groupId, legacy);
  assert.equal(chrome._tabs.get(1).groupId, legacy);
});

test("concurrent first tabs share a single group", async () => {
  const chrome = fakeChrome();
  const tabs = createTabs({ chrome, send: () => {} });
  await tabs.setSession("pairing-1", "Ada");
  const [first, second] = await Promise.all([
    tabs.createTab("about:blank"),
    tabs.createTab("https://example.com/"),
  ]);
  assert.equal((await chrome.tabGroups.query({})).length, 1);
  assert.deepEqual((await tabs.listTabs()).map((tab) => tab.tabId), [first.tabId, second.tabId]);
});

test("a create in flight cannot add a tab to the next pairing's group", async () => {
  const { chrome, group, tabs } = setup();
  const create = chrome.tabs.create;
  let resume;
  const gate = new Promise((resolve) => { resume = resolve; });
  chrome.tabs.create = async (properties) => {
    await gate;
    return create(properties);
  };
  const old = tabs.createTab("https://example.com/old");
  await flush();
  await tabs.setSession("pairing-2", "Ada");
  const next = tabs.createTab("https://example.com/new");
  resume();
  await assert.rejects(old, { message: NOT_IN_GROUP });
  const { tabId } = await next;
  assert.notEqual(chrome._tabs.get(tabId).groupId, group);
  assert.deepEqual((await tabs.listTabs()).map((tab) => tab.tabId), [tabId]);
});
