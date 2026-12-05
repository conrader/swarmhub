// The SwarmHub extension outside Chrome, for the end-to-end test (`chrome/e2e_tests.rs`): the real
// `createLink` and `createTabs`, with `chrome` backed by a real Chromium (`cdpChrome`) or by a recording
// (`scriptedChrome`).
//
//   node fake-extension.mjs --server ws://127.0.0.1:<port> --token <t> --origin chrome-extension://<id>
//                           (--cdp http://127.0.0.1:<port> [--record <file>] | --replay <file>) [--page <origin>]
//
// Prints one JSON object per line: `{"log":"tab",…}` for each tab it starts with, `{"log":"attach",…}` for each
// debugger attach (with the tab's group), `{"log":"refused",…}` for each CDP method the extension's allow list
// refused, `{"log":"cdp-error",…}` for any other failed CDP call, and `ready` once the server welcomed it.
// The line `dump` on stdin prints `{"log":"dump","tabs":[…]}`; `probe <tabId>` asks the tabs code to send a
// `cdp` to that tab and to attach it, and prints `{"log":"probe","cdp":…,"attach":…}` ("ok" or the error);
// the end of stdin ends it.

import { createInterface } from "node:readline";
import { createLink } from "../../Resources/ChromeExtension/link.js";
import { createTabs } from "../../Resources/ChromeExtension/tabs.js";
import { denied } from "../../Resources/ChromeExtension/deny.js";
import { cdpChrome, scriptedChrome } from "./cdp-chrome.mjs";

const args = {};
for (let i = 2; i < process.argv.length; i += 2) args[process.argv[i].replace(/^--/, "")] = process.argv[i + 1];

const print = (value) => process.stdout.write((typeof value === "string" ? value : JSON.stringify(value)) + "\n");

const browser = args.replay
  ? scriptedChrome(args.replay, { log: print, page: args.page })
  : await cdpChrome(args.cdp, { log: print, record: args.record, page: args.page });
const { chrome } = browser;
for (const tab of browser.dump()) print({ log: "tab", ...tab });

let link = null;
const tabs = createTabs({ chrome, send: (message) => link?.send(message) });
// The calls the server makes, seen on their way in: the allow list's refusals and other failures are printed.
const watched = {
  ...tabs,
  async cdp(tabId, sessionId, method, params) {
    const refusal = denied(method, params);
    if (refusal) print({ log: "refused", method, reason: refusal });
    try {
      return await tabs.cdp(tabId, sessionId, method, params);
    } catch (e) {
      if (!refusal) print({ log: "cdp-error", method, error: String(e?.message ?? e) });
      throw e;
    }
  },
};

/// Chrome sends the extension's Origin with every socket it opens.
class ExtensionSocket extends WebSocket {
  constructor(url) {
    super(url, { headers: { Origin: args.origin } });
  }
}

link = createLink({
  chrome,
  WebSocket: ExtensionSocket,
  now: () => Date.now(),
  setTimer: (fn, ms) => {
    const timer = setTimeout(fn, ms);
    return () => clearTimeout(timer);
  },
  tabs: watched,
  userAgent: browser.userAgent,
});

const server = args.server.replace(/^ws:/, "http:").replace(/^wss:/, "https:");
await chrome.storage.local.set({ server, token: args.token });
await tabs.restore();
await link.connect();
const deadline = Date.now() + 20000;
while (link.state().status !== "Connected") {
  if (Date.now() > deadline) {
    print({ log: "never-welcomed", state: link.state() });
    process.exit(1);
  }
  await new Promise((resolve) => setTimeout(resolve, 20));
}
print("ready");

const input = createInterface({ input: process.stdin });
input.on("line", async (line) => {
  const [command, arg] = line.trim().split(/\s+/);
  if (command === "dump") print({ log: "dump", tabs: browser.dump() });
  if (command === "probe") {
    // A tab outside the group, asked for directly: the tabs code must refuse both.
    const tabId = Number(arg);
    const result = { log: "probe", tabId };
    try {
      await tabs.cdp(tabId, undefined, "Runtime.evaluate", { expression: "document.title" });
      result.cdp = "ok";
    } catch (e) {
      result.cdp = String(e?.message ?? e);
    }
    try {
      await tabs.attach(tabId);
      result.attach = "ok";
    } catch (e) {
      result.attach = String(e?.message ?? e);
    }
    print(result);
  }
});
input.on("close", () => {
  browser.close();
  process.exit(0);
});
