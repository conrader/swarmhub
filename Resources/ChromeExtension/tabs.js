// The bot's tabs: only the tabs of the "SwarmHub · <bot>" tab group are ever attached with chrome.debugger,
// listed, or have their events forwarded. Every operation re-checks the tab's group at call time, because
// the person can drag a tab out of the group (or rename the group) at any moment.
//
// The attach and the command/event forwarding are ported from the Playwright MCP Bridge extension,
// `extension/src/relayConnection.ts` in https://github.com/microsoft/playwright-mcp (commit
// d142f13d8011bb8b11bc90e8d468688a5ee11964). Copyright (c) Microsoft Corporation. Licensed under the Apache
// License, Version 2.0 (see LICENSE-playwright-mcp.txt). Ported: chrome.debugger.attach at protocol "1.3"
// followed by Target.getTargetInfo for the attach's answer; commands sent to `{tabId, sessionId}` for child
// sessions; onEvent forwarded with its child session id; onDetach reported. Changed: many tabs (the
// group's) instead of one, the group check, the deny list, Pause, and popups joining the group.

import { denied } from "./deny.js";

export const NOT_IN_GROUP = "This tab is not in the SwarmHub group.";
export const PAUSED = "Paused in Chrome.";
const NOT_ATTACHED = "This tab is not attached.";
const BAD_URL = "This address can't be opened in the SwarmHub group.";

export function createTabs({ chrome, send }) {
  let session = null;
  let paused = false;
  /// Tabs this extension attached, by tab id.
  const attached = new Set();
  /// Attaches in flight, by tab id.
  const attaching = new Map();
  /// Bumped by detachAll and by Pause: an attach that started before it lets go of its tab.
  let generation = 0;
  // Chrome group IDs and their pins last for the browser session.
  let pin;
  let creating = Promise.resolve();

  const emit = (message) => {
    try {
      send(message);
    } catch {
      // No socket: the server learns the state again after its welcome.
    }
  };
  const sendState = () => emit({ event: "state", paused, attached: attached.size });

  function groupTitle(name) {
    return `SwarmHub · ${name}`;
  }

  // A title is only a display label. Legacy pins lack a verified pairing ID and cannot be adopted.
  async function groupIds(owner = session) {
    if (!owner || owner !== session) return [];
    if (pin === undefined) {
      const { group } = await chrome.storage.session.get(["group"]);
      if (pin === undefined) pin = group ?? null;
    }
    if (owner !== session || pin?.pairingId !== owner.pairingId) return [];
    const pinned = pin;
    try {
      const group = await chrome.tabGroups.get(pinned.groupId);
      if (owner === session && pin === pinned && group.title === pinned.title) return [group.id];
    } catch {
      // The pinned group was closed.
    }
    return [];
  }

  async function inGroup(tabId, owner = session) {
    if (!Number.isInteger(tabId)) return false;
    let tab;
    try {
      tab = await chrome.tabs.get(tabId);
    } catch {
      return false;
    }
    if (tab.groupId === undefined || tab.groupId < 0) return false;
    return (await groupIds(owner)).includes(tab.groupId);
  }

  async function check(tabId, owner) {
    if (!(await inGroup(tabId, owner)) || owner !== session) throw new Error(NOT_IN_GROUP);
  }

  async function targetInfo(tabId) {
    try {
      const { targetInfo: info } = await chrome.debugger.sendCommand({ tabId }, "Target.getTargetInfo");
      return {
        targetId: info.targetId,
        url: info.url ?? "",
        title: info.title ?? "",
        browserContextId: info.browserContextId ?? "",
      };
    } catch {
      return { targetId: "", url: "", title: "", browserContextId: "" };
    }
  }

  /// Lets go of a tab this extension attached; `event` ("detached" / "tabRemoved") tells the server. The tab
  /// is forgotten before the first await, so no event of it is forwarded after this call starts.
  async function release(tabId, event) {
    if (!attached.delete(tabId)) return;
    if (event) emit({ event, tabId });
    try {
      await chrome.debugger.detach({ tabId });
    } catch {
      // Chrome already let it go (tab closed, Cancel on the bar).
    }
    sendState();
  }

  async function attach(tabId) {
    if (paused) throw new Error(PAUSED);
    const owner = session;
    const started = generation;
    await check(tabId, owner);
    if (paused) throw new Error(PAUSED);
    if (started !== generation) throw new Error("The attach was cancelled.");
    if (attached.has(tabId)) return targetInfo(tabId);
    if (attaching.has(tabId)) return attaching.get(tabId);
    const attempt = (async () => {
      await chrome.debugger.attach({ tabId }, "1.3");
      // It may have left the group, Pause may have come on, or everything was let go (the socket dropped)
      // while Chrome attached.
      const stillOurs = started === generation && !paused && (await inGroup(tabId, owner)) && started === generation;
      if (!stillOurs) {
        try {
          await chrome.debugger.detach({ tabId });
        } catch {}
        throw new Error(paused ? PAUSED : started !== generation ? "The attach was cancelled." : NOT_IN_GROUP);
      }
      attached.add(tabId);
      sendState();
      return targetInfo(tabId);
    })();
    attaching.set(tabId, attempt);
    try {
      return await attempt;
    } finally {
      attaching.delete(tabId);
    }
  }

  async function detach(tabId) {
    await release(tabId, null);
    return {};
  }

  async function detachAll() {
    generation += 1;
    await Promise.all([...attached].map((tabId) => release(tabId, null)));
    return {};
  }

  async function listTabs() {
    const owner = session;
    const ids = await groupIds(owner);
    if (ids.length === 0) return [];
    const tabs = await chrome.tabs.query({});
    if (owner !== session) return [];
    return tabs
      .filter((t) => ids.includes(t.groupId))
      .map((t) => ({ tabId: t.id, url: t.url ?? "", title: t.title ?? "", attached: attached.has(t.id) }));
  }

  function createTab(url) {
    const owner = session;
    const pending = creating.then(() => openTab(url, owner));
    creating = pending.catch(() => {});
    return pending;
  }

  async function openTab(url, owner) {
    if (paused) throw new Error(PAUSED);
    if (!owner || owner !== session) throw new Error(NOT_IN_GROUP);
    const address = typeof url === "string" && url !== "" ? url : "about:blank";
    let parsed;
    try {
      parsed = new URL(address);
    } catch {
      throw new Error(BAD_URL);
    }
    if (address !== "about:blank" && parsed.protocol !== "https:" && parsed.protocol !== "http:") {
      throw new Error(BAD_URL);
    }
    const [groupId] = await groupIds(owner);
    const group = groupId === undefined ? null : await chrome.tabGroups.get(groupId);
    if (owner !== session) throw new Error(NOT_IN_GROUP);
    const properties = { url: address, active: true };
    if (group) properties.windowId = group.windowId;
    const tab = await chrome.tabs.create(properties);
    if (owner !== session) throw new Error(NOT_IN_GROUP);
    if (group) {
      // Check again after opening the tab in case the user reclaimed the group.
      if (!(await groupIds(owner)).includes(groupId) || owner !== session) throw new Error(NOT_IN_GROUP);
      await chrome.tabs.group({ tabIds: [tab.id], groupId });
    } else {
      const created = await chrome.tabs.group({ tabIds: [tab.id] });
      if (owner !== session) throw new Error(NOT_IN_GROUP);
      const title = groupTitle(owner.name);
      await chrome.tabGroups.update(created, { title, color: "blue" });
      if (owner !== session) throw new Error(NOT_IN_GROUP);
      pin = { pairingId: owner.pairingId, groupId: created, title };
      await chrome.storage.session.set({ group: pin });
    }
    return { tabId: tab.id };
  }

  async function closeTab(tabId) {
    const owner = session;
    await check(tabId, owner);
    await release(tabId, null);
    await check(tabId, owner);
    if (owner !== session) throw new Error(NOT_IN_GROUP);
    await chrome.tabs.remove(tabId);
    return {};
  }

  async function cdp(tabId, sessionId, method, params) {
    if (paused) throw new Error(PAUSED);
    const refusal = denied(method, params);
    if (refusal) throw new Error(refusal);
    const owner = session;
    await check(tabId, owner);
    if (paused) throw new Error(PAUSED);
    if (!attached.has(tabId)) throw new Error(NOT_ATTACHED);
    const target = typeof sessionId === "string" && sessionId !== "" ? { tabId, sessionId } : { tabId };
    const result = await chrome.debugger.sendCommand(target, method, params ?? {});
    return result ?? {};
  }

  async function setPaused(value) {
    paused = Boolean(value);
    if (paused) generation += 1;
    await chrome.storage.local.set({ paused });
    if (paused) {
      await Promise.all([...attached].map((tabId) => release(tabId, "detached")));
    }
    sendState();
  }

  /// A woken worker starts in the Pause state the person left it in, and lets go of any debugger it left attached
  /// before it slept (it no longer knows those tabs). Detaching only ever affects this extension's own
  /// sessions; other debuggers' tabs answer an error, which is ignored.
  async function restore() {
    const { paused: stored } = await chrome.storage.local.get(["paused"]);
    paused = stored === true;
    let targets = [];
    try {
      targets = await chrome.debugger.getTargets();
    } catch {}
    await Promise.all(
      targets
        .filter((t) => t.attached && Number.isInteger(t.tabId) && !attached.has(t.tabId))
        .map((t) => chrome.debugger.detach({ tabId: t.tabId }).catch(() => {})),
    );
  }

  /// Detaches attached tabs that are no longer in the group (a renamed or removed group).
  async function recheck() {
    const owner = session;
    for (const tabId of [...attached]) {
      if (!(await inGroup(tabId, owner)) && owner === session) await release(tabId, "detached");
    }
  }

  chrome.debugger.onEvent.addListener((source, method, params) => {
    if (!attached.has(source.tabId)) return;
    const message = { event: "cdp", tabId: source.tabId };
    if (source.sessionId) message.sessionId = source.sessionId;
    message.method = method;
    message.params = params ?? {};
    emit(message);
  });

  chrome.debugger.onDetach.addListener((source, reason) => {
    const tabId = source.tabId;
    if (attached.delete(tabId)) {
      emit({ event: reason === "target_closed" ? "tabRemoved" : "detached", tabId });
    }
    if (reason === "canceled_by_user") {
      setPaused(true).catch(() => {});
    } else {
      sendState();
    }
  });

  chrome.tabs.onRemoved.addListener((tabId) => {
    if (attached.delete(tabId)) {
      emit({ event: "tabRemoved", tabId });
      sendState();
    }
  });

  chrome.tabs.onUpdated.addListener(async (tabId, change) => {
    if (!("groupId" in change)) return;
    // Out of every group: forgotten at once, before any await.
    if (change.groupId < 0) {
      if (attached.has(tabId)) await release(tabId, "detached");
      return;
    }
    const owner = session;
    const inside = (await groupIds(owner)).includes(change.groupId);
    if (owner !== session) return;
    if (!inside && attached.has(tabId)) {
      await release(tabId, "detached");
    } else if (inside && !attached.has(tabId)) {
      emit({ event: "tabAdded", tabId });
    }
  });

  // A tab opened by a group tab (window.open, target=_blank) joins the group.
  chrome.tabs.onCreated.addListener(async (tab) => {
    if (tab.openerTabId === undefined || tab.openerTabId === null) return;
    const owner = session;
    const ids = await groupIds(owner);
    if (ids.length === 0 || owner !== session) return;
    if (ids.includes(tab.groupId)) {
      emit({ event: "tabAdded", tabId: tab.id });
      return;
    }
    if (tab.groupId >= 0) return;
    let opener;
    let current;
    try {
      [opener, current] = await Promise.all([chrome.tabs.get(tab.openerTabId), chrome.tabs.get(tab.id)]);
    } catch {
      return;
    }
    if (current.groupId >= 0 || !ids.includes(opener.groupId)) return;
    if (!(await groupIds(owner)).includes(opener.groupId) || owner !== session) return;
    try {
      // Its onUpdated (groupId) tells the server.
      await chrome.tabs.group({ tabIds: [tab.id], groupId: opener.groupId });
    } catch {
      // A popup window cannot hold a tab group; that popup stays out of the bot's reach.
    }
  });

  chrome.tabGroups.onUpdated.addListener(() => recheck().catch(() => {}));
  chrome.tabGroups.onRemoved.addListener(() => recheck().catch(() => {}));

  return {
    groupTitle,
    setSession(pairingId, name) {
      session = pairingId && name ? { pairingId, name } : null;
      return detachAll();
    },
    listTabs,
    attach,
    detach,
    detachAll,
    createTab,
    closeTab,
    cdp,
    setPaused,
    restore,
    status: () => ({ paused, attached: attached.size }),
    sendState,
  };
}
