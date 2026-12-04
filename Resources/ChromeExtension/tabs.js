// The bot's tabs: only the tabs of the "SwarmHub · <bot>" tab group are ever attached with chrome.debugger,
// listed, or have their events forwarded. Every operation re-checks the tab's group at call time, because
// Konrad can drag a tab out of the group (or rename the group) at any moment.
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
  let bot = null;
  let paused = false;
  /// Tabs this extension attached, by tab id.
  const attached = new Set();
  /// Attaches in flight, by tab id.
  const attaching = new Map();
  /// Bumped by detachAll and by Pause: an attach that started before it lets go of its tab.
  let generation = 0;
  /// The bot's group: {bot, groupId}, pinned in chrome.storage.session when createTab made or adopted it.
  /// `undefined` until read from storage.
  let pin;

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

  async function setPin(value) {
    pin = value;
    if (value) await chrome.storage.session.set({ group: value });
    else await chrome.storage.session.remove(["group"]);
  }

  /// The bot's group, as a one-element list (or empty). The pinned group while it exists, and only while it
  /// keeps its title (a renamed group is Konrad's again). A group with the bot's title is adopted (and pinned)
  /// only when none is pinned or the pinned one is gone, so a look-alike group never becomes the bot's.
  async function groupIds() {
    if (!bot) return [];
    const title = groupTitle(bot);
    if (pin === undefined) {
      const { group } = await chrome.storage.session.get(["group"]);
      if (pin === undefined) pin = group ?? null;
    }
    if (pin && pin.bot === bot) {
      let group = null;
      try {
        group = await chrome.tabGroups.get(pin.groupId);
      } catch {}
      if (group) return group.title === title ? [group.id] : [];
    }
    const groups = (await chrome.tabGroups.query({ title })).filter((g) => g.title === title);
    if (groups.length === 0) return [];
    await setPin({ bot, groupId: groups[0].id });
    return [groups[0].id];
  }

  async function inGroup(tabId) {
    if (!Number.isInteger(tabId)) return false;
    let tab;
    try {
      tab = await chrome.tabs.get(tabId);
    } catch {
      return false;
    }
    if (tab.groupId === undefined || tab.groupId < 0) return false;
    return (await groupIds()).includes(tab.groupId);
  }

  async function check(tabId) {
    if (!(await inGroup(tabId))) throw new Error(NOT_IN_GROUP);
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
    await check(tabId);
    if (attached.has(tabId)) return targetInfo(tabId);
    if (attaching.has(tabId)) return attaching.get(tabId);
    const started = generation;
    const attempt = (async () => {
      await chrome.debugger.attach({ tabId }, "1.3");
      // It may have left the group, Pause may have come on, or everything was let go (the socket dropped)
      // while Chrome attached.
      const stillOurs = started === generation && !paused && (await inGroup(tabId)) && started === generation;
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
    const ids = await groupIds();
    if (ids.length === 0) return [];
    const tabs = await chrome.tabs.query({});
    return tabs
      .filter((t) => ids.includes(t.groupId))
      .map((t) => ({ tabId: t.id, url: t.url ?? "", title: t.title ?? "", attached: attached.has(t.id) }));
  }

  async function createTab(url) {
    if (paused) throw new Error(PAUSED);
    if (!bot) throw new Error(NOT_IN_GROUP);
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
    const [groupId] = await groupIds();
    if (groupId !== undefined) {
      const group = await chrome.tabGroups.get(groupId);
      const tab = await chrome.tabs.create({ url: address, windowId: group.windowId, active: true });
      await chrome.tabs.group({ tabIds: [tab.id], groupId });
      return { tabId: tab.id };
    }
    const tab = await chrome.tabs.create({ url: address, active: true });
    const created = await chrome.tabs.group({ tabIds: [tab.id] });
    await setPin({ bot, groupId: created });
    await chrome.tabGroups.update(created, { title: groupTitle(bot), color: "blue" });
    return { tabId: tab.id };
  }

  async function closeTab(tabId) {
    await check(tabId);
    await release(tabId, null);
    await chrome.tabs.remove(tabId);
    return {};
  }

  async function cdp(tabId, sessionId, method, params) {
    if (paused) throw new Error(PAUSED);
    const refusal = denied(method, params);
    if (refusal) throw new Error(refusal);
    await check(tabId);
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

  /// A woken worker starts in the Pause state Konrad left it in, and lets go of any debugger it left attached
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
    for (const tabId of [...attached]) {
      if (!(await inGroup(tabId))) await release(tabId, "detached");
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
    const inside = change.groupId >= 0 && (await groupIds()).includes(change.groupId);
    if (!inside && attached.has(tabId)) {
      await release(tabId, "detached");
    } else if (inside && !attached.has(tabId)) {
      emit({ event: "tabAdded", tabId });
    }
  });

  // A tab opened by a group tab (window.open, target=_blank) joins the group.
  chrome.tabs.onCreated.addListener(async (tab) => {
    if (tab.openerTabId === undefined || tab.openerTabId === null) return;
    const ids = await groupIds();
    if (ids.length === 0) return;
    if (ids.includes(tab.groupId)) {
      emit({ event: "tabAdded", tabId: tab.id });
      return;
    }
    let opener;
    try {
      opener = await chrome.tabs.get(tab.openerTabId);
    } catch {
      return;
    }
    if (!ids.includes(opener.groupId)) return;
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
    setBot(name) {
      bot = typeof name === "string" && name !== "" ? name : null;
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
