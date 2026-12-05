// The `chrome.*` subset the extension's `link.js` and `tabs.js` use, backed by a real Chromium's browser CDP
// WebSocket (Node 22's global WebSocket), for the end-to-end test (`chrome/e2e_tests.rs`).
//
// - `chrome.debugger.attach` is `Target.attachToTarget {flatten:true}`; `sendCommand` goes to that session (or
//   to a child session of the tab); events of the tab's session and of its child sessions fire `onEvent`.
// - `chrome.tabs.create` is `Target.createTarget`; tab ids are small integers mapped to target ids.
// - Tab groups, storage, alarms and the action badge live in memory.
//
// `cdpChrome(endpoint, {record})` writes what the tabs' debugger sessions did to a JSON-lines file;
// `scriptedChrome(path)` answers from such a file without any browser (the test's `SWARMHUB_E2E_SCRIPTED=1`).
// `SWARMHUB_E2E_DEBUG=1` prints each scripted command as it is matched.

import { appendFileSync, readFileSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";

function event() {
  const listeners = [];
  return {
    addListener(fn) { listeners.push(fn); },
    removeListener(fn) { const i = listeners.indexOf(fn); if (i >= 0) listeners.splice(i, 1); },
    hasListener(fn) { return listeners.includes(fn); },
    fire(...args) { for (const fn of [...listeners]) { try { fn(...args); } catch {} } },
  };
}

/// What is the same in every run: the test page's origin (its port changes) becomes `{{PAGE}}`, its host
/// `{{HOST}}`.
function placeholders(page) {
  const host = page ? new URL(page).host : null;
  const out = (text) => (page ? text.split(page).join("{{PAGE}}").split(host).join("{{HOST}}") : text);
  const back = (text) => (page ? text.split("{{PAGE}}").join(page).split("{{HOST}}").join(host) : text);
  return { out, back };
}

const fingerprint = (params) => createHash("sha256").update(JSON.stringify(params ?? {})).digest("hex").slice(0, 16);

/// The parts of `chrome` that do not need a browser, and the tab and group bookkeeping.
function base({ log }) {
  const tabs = new Map();
  const groups = new Map();
  let nextTab = 1;
  let nextGroup = 1;

  const removeGroupIfEmpty = (groupId) => {
    if (groupId < 0 || !groups.has(groupId)) return;
    if ([...tabs.values()].some((t) => t.groupId === groupId)) return;
    groups.delete(groupId);
    tabGroups.onRemoved.fire({ id: groupId });
  };

  const setGroup = (tabId, groupId) => {
    const tab = tabs.get(tabId);
    if (!tab || tab.groupId === groupId) return;
    const before = tab.groupId;
    tab.groupId = groupId;
    log({ log: "group", tabId, group: groups.get(groupId)?.title ?? null });
    tabsApi.onUpdated.fire(tabId, { groupId }, { ...tab });
    removeGroupIfEmpty(before);
  };

  const tabsApi = {
    TAB_ID_NONE: -1,
    onCreated: event(),
    onUpdated: event(),
    onRemoved: event(),
    async get(id) {
      const tab = tabs.get(id);
      if (!tab) throw new Error(`No tab with id: ${id}.`);
      return { ...tab };
    },
    async query(q = {}) {
      return [...tabs.values()]
        .filter((t) => q.groupId === undefined || t.groupId === q.groupId)
        .filter((t) => q.windowId === undefined || t.windowId === q.windowId)
        .map((t) => ({ ...t }));
    },
    async group({ tabIds, groupId, createProperties }) {
      const ids = Array.isArray(tabIds) ? tabIds : [tabIds];
      if (groupId === undefined) {
        const first = tabs.get(ids[0]);
        groupId = nextGroup++;
        groups.set(groupId, { id: groupId, title: "", windowId: createProperties?.windowId ?? first.windowId, color: "grey" });
      }
      if (!groups.has(groupId)) throw new Error(`No group with id: ${groupId}.`);
      for (const id of ids) setGroup(id, groupId);
      return groupId;
    },
    async ungroup(tabIds) {
      for (const id of Array.isArray(tabIds) ? tabIds : [tabIds]) setGroup(id, -1);
    },
  };

  const tabGroups = {
    TAB_GROUP_ID_NONE: -1,
    onUpdated: event(),
    onRemoved: event(),
    async query(q = {}) {
      return [...groups.values()].filter((g) => q.title === undefined || g.title === q.title).map((g) => ({ ...g }));
    },
    async get(id) {
      const g = groups.get(id);
      if (!g) throw new Error(`No group with id: ${id}.`);
      return { ...g };
    },
    async update(id, props) {
      const g = groups.get(id);
      if (!g) throw new Error(`No group with id: ${id}.`);
      Object.assign(g, props);
      log({ log: "groupTitle", groupId: id, title: g.title });
      tabGroups.onUpdated.fire({ ...g });
      return { ...g };
    },
  };

  const area = (store) => ({
    async get(keys) {
      const list = keys == null ? Object.keys(store) : Array.isArray(keys) ? keys : [keys];
      const out = {};
      for (const k of list) if (k in store) out[k] = structuredClone(store[k]);
      return out;
    },
    async set(items) { Object.assign(store, structuredClone(items)); },
    async remove(keys) { for (const k of Array.isArray(keys) ? keys : [keys]) delete store[k]; },
  });

  const chrome = {
    tabs: tabsApi,
    tabGroups,
    storage: { local: area({}), session: area({}) },
    alarms: { onAlarm: event(), async create() {}, async clear() { return true; } },
    action: { async setBadgeText() {}, async setBadgeBackgroundColor() {} },
    runtime: { onMessage: event(), onStartup: event(), onInstalled: event(), async sendMessage() {} },
  };

  /// A tab the browser has (or a scripted one): its id, once per target.
  function addTab(targetId, { url = "about:blank", title = "", openerTabId } = {}) {
    for (const tab of tabs.values()) if (tab.targetId === targetId) return tab;
    const tab = { id: nextTab++, windowId: 1, groupId: -1, url, title, index: tabs.size, active: false, targetId };
    if (openerTabId !== undefined) tab.openerTabId = openerTabId;
    tabs.set(tab.id, tab);
    return tab;
  }

  function removeTab(tabId) {
    const tab = tabs.get(tabId);
    if (!tab) return;
    tabs.delete(tabId);
    tabsApi.onRemoved.fire(tabId, { windowId: 1, isWindowClosing: false });
    removeGroupIfEmpty(tab.groupId);
  }

  /// Every tab and its group's title, for the test's checks.
  function dump() {
    return [...tabs.values()].map((t) => ({
      tabId: t.id, url: t.url, title: t.title, group: groups.get(t.groupId)?.title ?? null,
    }));
  }

  return { chrome, tabs, groups, addTab, removeTab, dump };
}

/// The debugger and tab calls over a real Chromium's browser WebSocket.
export async function cdpChrome(endpoint, { log = () => {}, record = null, page = null } = {}) {
  const version = await (await fetch(`${endpoint}/json/version`)).json();
  const ws = new WebSocket(version.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.onopen = resolve;
    ws.onerror = () => reject(new Error(`Chromium's CDP WebSocket did not open: ${version.webSocketDebuggerUrl}`));
  });
  const { chrome, tabs, addTab, removeTab, dump } = base({ log });
  const { out } = placeholders(page);
  const write = (entry) => {
    if (record) appendFileSync(record, out(JSON.stringify(entry)) + "\n");
  };

  let nextId = 1;
  const waiting = new Map();
  /// Tab sessions (tab id → session id), and every session's tab (tab and child sessions).
  const sessionOf = new Map();
  const tabOf = new Map();

  function send(method, params = {}, sessionId) {
    const id = nextId++;
    const message = { id, method, params };
    if (sessionId) message.sessionId = sessionId;
    ws.send(JSON.stringify(message));
    return new Promise((resolve, reject) => waiting.set(id, { resolve, reject }));
  }

  const tabByTarget = (targetId) => [...tabs.values()].find((t) => t.targetId === targetId);

  function release(tabId, reason) {
    const session = sessionOf.get(tabId);
    if (!session) return false;
    sessionOf.delete(tabId);
    for (const [s, t] of [...tabOf]) if (t === tabId) tabOf.delete(s);
    if (reason) debuggerApi.onDetach.fire({ tabId }, reason);
    return true;
  }

  function targetEvent(method, params) {
    const info = params.targetInfo;
    if (method === "Target.targetCreated" && info.type === "page") {
      const known = tabByTarget(info.targetId);
      const opener = info.openerId ? tabByTarget(info.openerId)?.id : undefined;
      const tab = addTab(info.targetId, { url: info.url, title: info.title, openerTabId: opener });
      if (!known) chrome.tabs.onCreated.fire({ ...tab });
    } else if (method === "Target.targetInfoChanged" && info.type === "page") {
      const tab = tabByTarget(info.targetId);
      if (tab) {
        tab.url = info.url;
        tab.title = info.title;
        chrome.tabs.onUpdated.fire(tab.id, { url: info.url, title: info.title }, { ...tab });
      }
    } else if (method === "Target.targetDestroyed") {
      const tab = tabByTarget(params.targetId);
      if (tab) {
        release(tab.id, "target_closed");
        removeTab(tab.id);
      }
    } else if (method === "Target.detachedFromTarget") {
      const tabId = tabOf.get(params.sessionId);
      if (tabId !== undefined && sessionOf.get(tabId) === params.sessionId) release(tabId, "target_closed");
    }
  }

  ws.onmessage = (e) => {
    const message = JSON.parse(e.data);
    if (message.id !== undefined) {
      const answer = waiting.get(message.id);
      waiting.delete(message.id);
      if (!answer) return;
      if (message.error) answer.reject(new Error(message.error.message));
      else answer.resolve(message.result ?? {});
      return;
    }
    const { method, params = {}, sessionId } = message;
    if (!sessionId) return targetEvent(method, params);
    const tabId = tabOf.get(sessionId);
    if (tabId === undefined) return;
    if (method === "Target.attachedToTarget") tabOf.set(params.sessionId, tabId);
    if (method === "Target.detachedFromTarget") tabOf.delete(params.sessionId);
    const child = sessionOf.get(tabId) === sessionId ? null : sessionId;
    write({ t: "evt", session: child ?? "tab", method, params });
    debuggerApi.onEvent.fire(child ? { tabId, sessionId: child } : { tabId }, method, params);
  };

  const debuggerApi = {
    onEvent: event(),
    onDetach: event(),
    async attach({ tabId }, protocol) {
      const tab = tabs.get(tabId);
      log({ log: "attach", tabId, url: tab?.url ?? null, title: tab?.title ?? null, group: dump().find((t) => t.tabId === tabId)?.group ?? null, protocol });
      if (!tab) throw new Error(`No tab with given id ${tabId}.`);
      if (sessionOf.has(tabId)) throw new Error(`Another debugger is already attached to the tab with id: ${tabId}.`);
      const { sessionId } = await send("Target.attachToTarget", { targetId: tab.targetId, flatten: true });
      sessionOf.set(tabId, sessionId);
      tabOf.set(sessionId, tabId);
      write({ t: "cmd", method: "@attach", session: "tab", key: "" });
      write({ t: "res", method: "@attach", result: {} });
    },
    async detach({ tabId }) {
      const session = sessionOf.get(tabId);
      if (!session) throw new Error(`Debugger is not attached to the tab with id: ${tabId}.`);
      release(tabId, null);
      log({ log: "detach", tabId });
      await send("Target.detachFromTarget", { sessionId: session }).catch(() => {});
    },
    async getTargets() {
      return [...tabs.values()].map((t) => ({
        id: t.targetId, tabId: t.id, type: "page", url: t.url, title: t.title, attached: sessionOf.has(t.id),
      }));
    },
    async sendCommand({ tabId, sessionId }, method, params = {}) {
      const session = sessionOf.get(tabId);
      if (!session) throw new Error(`Debugger is not attached to the tab with id: ${tabId}.`);
      if (sessionId && tabOf.get(sessionId) !== tabId) throw new Error(`No session with given id ${sessionId}.`);
      const kind = sessionId ?? "tab";
      write({ t: "cmd", method, session: kind, key: fingerprint(params), params: JSON.stringify(params).length < 400 ? params : undefined });
      try {
        const result = await send(method, params, sessionId ?? session);
        write({ t: "res", method, result });
        return result;
      } catch (e) {
        write({ t: "err", method, message: e.message });
        throw e;
      }
    },
  };
  chrome.debugger = debuggerApi;

  chrome.tabs.create = async ({ url = "about:blank" } = {}) => {
    const { targetId } = await send("Target.createTarget", { url });
    const tab = tabByTarget(targetId) ?? addTab(targetId, { url });
    log({ log: "created", tabId: tab.id, url });
    return { ...tab };
  };
  chrome.tabs.remove = async (ids) => {
    for (const id of Array.isArray(ids) ? ids : [ids]) {
      const tab = tabs.get(id);
      if (!tab) throw new Error(`No tab with id: ${id}.`);
      await send("Target.closeTarget", { targetId: tab.targetId });
    }
  };

  await send("Target.setDiscoverTargets", { discover: true });
  for (const info of (await send("Target.getTargets")).targetInfos ?? []) {
    if (info.type === "page") addTab(info.targetId, { url: info.url, title: info.title });
  }
  if (record) {
    writeFileSync(record, "");
    write({
      t: "start",
      userAgent: version["User-Agent"],
      tabs: [...tabs.values()].map((t) => ({ url: t.url, title: t.title })),
    });
  }
  return { chrome, userAgent: version["User-Agent"], dump, close: () => ws.close() };
}

/// A `chrome` with no browser behind it: the tabs the recording started with, and every debugger command
/// answered from the recording. A command is matched to the first unused recorded one with its method (and
/// its parameters, when they are the same); answers and events then come in the recorded order, each answer
/// once its command came.
export function scriptedChrome(path, { log = () => {}, page = null } = {}) {
  const { back } = placeholders(page);
  const entries = readFileSync(path, "utf8").split("\n").filter(Boolean).map((line) => JSON.parse(back(line)));
  const start = entries.find((e) => e.t === "start");
  const script = entries.filter((e) => e.t !== "start");
  const { chrome, tabs, addTab, removeTab, dump } = base({ log });
  for (const [i, t] of (start?.tabs ?? []).entries()) addTab(`SCRIPTED-${i}`, t);

  let attachedTab = null;
  /// Recorded command index → the caller's resolve/reject, once that command came.
  const callers = new Map();
  const used = new Set();
  let cursor = 0;
  let stuckSince = null;
  /// Names this run chose differently from the recorded run (Playwright's utility world has a fresh guid):
  /// recorded text → this run's, in every answer and event given out.
  const renamed = [];
  const now = (value) => {
    if (renamed.length === 0 || value === undefined) return value;
    let text = JSON.stringify(value);
    for (const [from, to] of renamed) text = text.split(from).join(to);
    return JSON.parse(text);
  };

  function match(method, kind, key) {
    let fallback = -1;
    for (let i = 0; i < script.length; i++) {
      const e = script[i];
      if (e.t !== "cmd" || used.has(i) || e.method !== method) continue;
      if (e.session === "tab" ? kind !== "tab" : kind === "tab") continue;
      if (e.key === key) return i;
      if (fallback < 0) fallback = i;
    }
    return fallback;
  }

  /// The recorded command a result belongs to: the last command of its method before it whose result has not
  /// been seen yet.
  const owners = new Map();
  {
    const open = [];
    script.forEach((e, i) => {
      if (e.t === "cmd") open.push(i);
      else if (e.t === "res" || e.t === "err") {
        const at = open.findIndex((c) => script[c].method === e.method);
        if (at >= 0) owners.set(i, open.splice(at, 1)[0]);
      }
    });
  }

  function pump() {
    while (cursor < script.length) {
      const e = script[cursor];
      if (e.t === "cmd") {
        cursor++;
        continue;
      }
      if (e.t === "evt") {
        cursor++;
        if (attachedTab !== null) {
          const frame = e.params?.frame;
          if (e.session === "tab" && e.method === "Page.frameNavigated" && frame && !frame.parentId) {
            tabs.get(attachedTab).url = frame.url;
          }
          const source = e.session === "tab" ? { tabId: attachedTab } : { tabId: attachedTab, sessionId: e.session };
          debuggerApi.onEvent.fire(source, e.method, now(e.params));
        }
        continue;
      }
      const owner = owners.get(cursor);
      const caller = callers.get(owner);
      if (!caller) {
        // Its command has not come (yet): wait a little, then go on without it.
        stuckSince ??= Date.now();
        if (Date.now() - stuckSince < 500) {
          setTimeout(pump, 20);
          return;
        }
        log({ log: "scripted-skip", method: e.method, cursor, at: Date.now() });
      } else {
        callers.delete(owner);
        if (e.t === "err") caller.reject(new Error(e.message));
        else caller.resolve(now(e.result ?? {}));
        stuckSince = null;
        cursor++;
        // The answer reaches the shim before the events recorded after it.
        setTimeout(pump, 10);
        return;
      }
      stuckSince = null;
      cursor++;
    }
  }

  function call(method, kind, params) {
    const i = match(method, kind, fingerprint(params));
    if (i < 0) {
      log({ log: "scripted-unmatched", method });
      return Promise.resolve({});
    }
    used.add(i);
    const recorded = script[i].params?.worldName;
    if (typeof recorded === "string" && typeof params?.worldName === "string" && recorded !== params.worldName) {
      renamed.push([recorded, params.worldName]);
    }
    if (process.env.SWARMHUB_E2E_DEBUG) log({ log: "scripted-call", method, i, cursor, at: Date.now() });
    return new Promise((resolve, reject) => {
      callers.set(i, { resolve, reject });
      // A command whose answer's place has passed already (it was skipped) is answered at once.
      const res = [...owners].find(([, c]) => c === i)?.[0];
      if (res === undefined || res < cursor) {
        callers.delete(i);
        const e = res === undefined ? { t: "res", result: {} } : script[res];
        if (e.t === "err") reject(new Error(e.message));
        else resolve(now(e.result ?? {}));
        return;
      }
      setImmediate(pump);
    });
  }

  const debuggerApi = {
    onEvent: event(),
    onDetach: event(),
    async attach({ tabId }, protocol) {
      const tab = tabs.get(tabId);
      log({ log: "attach", tabId, url: tab?.url ?? null, title: tab?.title ?? null, group: dump().find((t) => t.tabId === tabId)?.group ?? null, protocol });
      if (!tab) throw new Error(`No tab with given id ${tabId}.`);
      attachedTab = tabId;
      await call("@attach", "tab", {});
    },
    async detach({ tabId }) {
      log({ log: "detach", tabId });
      if (attachedTab === tabId) attachedTab = null;
    },
    async getTargets() {
      return [...tabs.values()].map((t) => ({ id: t.targetId, tabId: t.id, type: "page", url: t.url, title: t.title, attached: t.id === attachedTab }));
    },
    async sendCommand({ tabId, sessionId }, method, params = {}) {
      if (tabId !== attachedTab) throw new Error(`Debugger is not attached to the tab with id: ${tabId}.`);
      return call(method, sessionId ?? "tab", params);
    },
  };
  chrome.debugger = debuggerApi;
  let created = 0;
  chrome.tabs.create = async ({ url = "about:blank" } = {}) => {
    const tab = addTab(`SCRIPTED-NEW-${created++}`, { url });
    log({ log: "created", tabId: tab.id, url });
    return { ...tab };
  };
  chrome.tabs.remove = async (ids) => {
    for (const id of Array.isArray(ids) ? ids : [ids]) removeTab(id);
  };
  return { chrome, userAgent: start?.userAgent ?? "", dump, close() {} };
}
