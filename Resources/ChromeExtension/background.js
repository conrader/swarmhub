// The service worker: wires the real `chrome` into the link and the tabs, and answers the popup.
// Listeners are registered at the top level so a sleeping worker wakes for them.

import { checkServer, createLink } from "./link.js";
import { createTabs } from "./tabs.js";

let link = null;
const tabs = createTabs({ chrome, send: (message) => link?.send(message) });
link = createLink({
  chrome,
  WebSocket,
  now: () => Date.now(),
  setTimer: (fn, ms) => {
    const timer = setTimeout(fn, ms);
    return () => clearTimeout(timer);
  },
  tabs,
  userAgent: navigator.userAgent,
});

const ready = tabs.restore().then(() => link.connect()).catch(() => {});

chrome.runtime.onStartup.addListener(() => ready);
chrome.runtime.onInstalled.addListener(() => ready);

async function status() {
  await ready;
  const { server } = await chrome.storage.local.get(["server"]);
  return { ...link.state(), ...tabs.status(), savedServer: server ?? "" };
}

async function handle(message) {
  switch (message?.type) {
    case "status":
      return status();
    case "pair":
      try {
        checkServer(message.server);
      } catch (e) {
        return { ...(await status()), error: e.message };
      }
      if (!String(message.code ?? "").trim()) {
        return { ...(await status()), error: "Enter the code shown in SwarmHub → Details → Desktop." };
      }
      // The popup closes when it loses focus; the pairing goes on here and the popup polls `status`.
      link.pair(message.server, message.code, message.mac, message.holder).catch(() => {});
      await new Promise((resolve) => setTimeout(resolve, 50));
      return status();
    case "unpair":
      await link.unpair();
      return status();
    case "pause":
      await link.setPaused(message.paused === true);
      return status();
    default:
      return { error: "Unknown request." };
  }
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  // Only this extension's own popup talks to the worker.
  if (sender.id !== chrome.runtime.id || sender.tab) return false;
  handle(message).then(reply, (e) => reply({ error: String(e?.message ?? e) }));
  return true;
});
