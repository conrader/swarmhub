// An in-memory `chrome` for the extension's node tests: tabs, tab groups, the debugger, storage, alarms,
// the action badge and runtime messaging, plus a fake WebSocket and a manual clock.

function event() {
  const listeners = [];
  return {
    listeners,
    addListener(fn) { listeners.push(fn); },
    removeListener(fn) { const i = listeners.indexOf(fn); if (i >= 0) listeners.splice(i, 1); },
    hasListener(fn) { return listeners.includes(fn); },
    fire(...args) { return listeners.map((fn) => fn(...args)); },
  };
}

export function fakeChrome() {
  const tabs = new Map();
  const groups = new Map();
  let nextTab = 100;
  let nextGroup = 500;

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
    async create({ url = "about:blank", windowId = 1, openerTabId } = {}) {
      const tab = { id: nextTab++, windowId, groupId: -1, url, title: "", index: tabs.size };
      if (openerTabId !== undefined) tab.openerTabId = openerTabId;
      tabs.set(tab.id, tab);
      tabsApi.onCreated.fire({ ...tab });
      return { ...tab };
    },
    async group({ tabIds, groupId, createProperties }) {
      const ids = Array.isArray(tabIds) ? tabIds : [tabIds];
      if (groupId === undefined) {
        const first = tabs.get(ids[0]);
        groupId = nextGroup++;
        groups.set(groupId, { id: groupId, title: "", windowId: createProperties?.windowId ?? first.windowId, color: "grey" });
      }
      if (!groups.has(groupId)) throw new Error(`No group with id: ${groupId}.`);
      for (const id of ids) chrome._setGroup(id, groupId);
      return groupId;
    },
    async ungroup(tabIds) {
      for (const id of Array.isArray(tabIds) ? tabIds : [tabIds]) chrome._setGroup(id, -1);
    },
    async remove(ids) {
      for (const id of Array.isArray(ids) ? ids : [ids]) {
        if (!tabs.has(id)) throw new Error(`No tab with id: ${id}.`);
        const groupId = tabs.get(id).groupId;
        tabs.delete(id);
        if (chrome.debugger._attached.has(id)) {
          chrome.debugger._attached.delete(id);
          chrome.debugger.onDetach.fire({ tabId: id }, "target_closed");
        }
        tabsApi.onRemoved.fire(id, { windowId: 1, isWindowClosing: false });
        removeGroupIfEmpty(groupId);
      }
    },
  };

  const removeGroupIfEmpty = (groupId) => {
    if (groupId < 0 || !groups.has(groupId)) return;
    if ([...tabs.values()].some((t) => t.groupId === groupId)) return;
    groups.delete(groupId);
    tabGroupsApi.onRemoved.fire({ id: groupId });
  };

  const tabGroupsApi = {
    TAB_GROUP_ID_NONE: -1,
    onUpdated: event(),
    onRemoved: event(),
    async query(q = {}) {
      return [...groups.values()]
        .filter((g) => q.title === undefined || g.title === q.title)
        .map((g) => ({ ...g }));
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
      tabGroupsApi.onUpdated.fire({ ...g });
      return { ...g };
    },
  };

  const debuggerApi = {
    _attached: new Set(),
    calls: [],
    /// Answers by method; a function gets (target, params).
    responses: {},
    /// While set to a promise, attach waits for it (an attach racing something else).
    gate: null,
    onEvent: event(),
    onDetach: event(),
    async attach(target, version) {
      debuggerApi.calls.push(["attach", target, version]);
      if (debuggerApi.gate) await debuggerApi.gate;
      if (!tabs.has(target.tabId)) throw new Error(`No tab with given id ${target.tabId}.`);
      if (debuggerApi._attached.has(target.tabId)) {
        throw new Error(`Another debugger is already attached to the tab with id: ${target.tabId}.`);
      }
      debuggerApi._attached.add(target.tabId);
    },
    async detach(target) {
      debuggerApi.calls.push(["detach", target]);
      if (!debuggerApi._attached.has(target.tabId)) {
        throw new Error(`Debugger is not attached to the tab with id: ${target.tabId}.`);
      }
      debuggerApi._attached.delete(target.tabId);
    },
    async getTargets() {
      return [...tabs.values()].map((t) => ({
        id: `T${t.id}`, tabId: t.id, type: "page", url: t.url, title: t.title,
        attached: debuggerApi._attached.has(t.id),
      }));
    },
    async sendCommand(target, method, params) {
      debuggerApi.calls.push(["sendCommand", target, method, params]);
      if (!debuggerApi._attached.has(target.tabId)) {
        throw new Error(`Debugger is not attached to the tab with id: ${target.tabId}.`);
      }
      const answer = debuggerApi.responses[method];
      if (typeof answer === "function") return answer(target, params);
      if (answer !== undefined) return answer;
      if (method === "Target.getTargetInfo") {
        const tab = tabs.get(target.tabId);
        return {
          targetInfo: {
            targetId: `T${target.tabId}`, type: "page", url: tab.url, title: tab.title,
            attached: true, browserContextId: "CTX",
          },
        };
      }
      return {};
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
  const store = {};
  const session = {};
  const storageApi = { local: area(store), session: area(session) };

  const alarmsApi = {
    created: new Map(),
    onAlarm: event(),
    async create(name, info) { alarmsApi.created.set(name, info); },
    async clear(name) { return alarmsApi.created.delete(name); },
    fire(name) { alarmsApi.onAlarm.fire({ name, scheduledTime: 0 }); },
  };

  const actionApi = {
    badge: "",
    async setBadgeText({ text }) { actionApi.badge = text; },
    async setBadgeBackgroundColor() {},
  };

  const runtimeApi = {
    onMessage: event(),
    onStartup: event(),
    onInstalled: event(),
    async sendMessage() {},
  };

  const chrome = {
    tabs: tabsApi,
    tabGroups: tabGroupsApi,
    debugger: debuggerApi,
    storage: storageApi,
    alarms: alarmsApi,
    action: actionApi,
    runtime: runtimeApi,
    _store: store,
    _session: session,
    _tabs: tabs,
    _groups: groups,
    /// A tab that is already open (Konrad's own, or one in a group).
    _addTab({ id, url = "about:blank", title = "", groupId = -1, windowId = 1 } = {}) {
      const tab = { id: id ?? nextTab++, windowId, groupId, url, title, index: tabs.size };
      tabs.set(tab.id, tab);
      return tab.id;
    },
    _addGroup(title, windowId = 1) {
      const id = nextGroup++;
      groups.set(id, { id, title, windowId, color: "grey" });
      return id;
    },
    /// Moves a tab into or out of a group as dragging would, with Chrome's onUpdated.
    _setGroup(tabId, groupId) {
      const tab = tabs.get(tabId);
      if (tab.groupId === groupId) return;
      tab.groupId = groupId;
      tabsApi.onUpdated.fire(tabId, { groupId }, { ...tab });
    },
  };
  return chrome;
}

/// A WebSocket the test drives: `_open()`, `_message(obj)`, `_drop()`.
export class FakeWebSocket {
  static instances = [];
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;

  constructor(url) {
    this.url = url;
    this.readyState = 0;
    this.sent = [];
    this.onopen = null;
    this.onmessage = null;
    this.onclose = null;
    this.onerror = null;
    FakeWebSocket.instances.push(this);
  }

  static reset() { FakeWebSocket.instances = []; }
  static last() { return FakeWebSocket.instances.at(-1); }

  send(data) {
    if (this.readyState !== 1) throw new Error("WebSocket is not open");
    this.sent.push(data);
  }

  messages() { return this.sent.map((s) => JSON.parse(s)); }

  close() {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code: 1000, reason: "" });
  }

  _open() { this.readyState = 1; this.onopen?.({}); }
  _message(obj) { return this.onmessage?.({ data: JSON.stringify(obj) }); }
  _drop() {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code: 1006, reason: "" });
  }
}

/// A manual clock: `setTimer(fn, ms)` returns a cancel function; `advance(ms)` runs what falls due.
export function fakeTimers() {
  let time = 0;
  let timers = [];
  let next = 0;
  return {
    now: () => time,
    setTimer(fn, ms) {
      const timer = { at: time + ms, fn, id: next++ };
      timers.push(timer);
      return () => { timers = timers.filter((t) => t !== timer); };
    },
    pending: () => timers.map((t) => t.at - time).sort((a, b) => a - b),
    async advance(ms) {
      const end = time + ms;
      for (;;) {
        timers.sort((a, b) => a.at - b.at || a.id - b.id);
        const due = timers[0];
        if (!due || due.at > end) break;
        timers.shift();
        time = due.at;
        due.fn();
        await flush();
      }
      time = end;
      await flush();
    },
  };
}

/// Lets queued promise callbacks run.
export async function flush() {
  for (let i = 0; i < 20; i++) await new Promise((resolve) => setImmediate(resolve));
}
