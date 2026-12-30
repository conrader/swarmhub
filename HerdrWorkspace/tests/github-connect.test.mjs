import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const accounts = { app_configured: true, vault_configured: true, install_url: "", bots: [], accounts: [] };
const attempt = { attempt_id: "a1", state: "pending", user_code: "WXYZ-1234", verification_uri: "https://github.com/login/device", interval_ms: 5000 };
const draft = { id: "gh_1", status: "pending", body: "Private words", payload_digest: "d", account_login: "octo-example",
  repo_full_name: "acme/api", repo_private: true, action: "comment", number: 5, bot_name: "Shop" };

class Element {
  children = [];
  listeners = {};
  open = false;
  own = "";
  set textContent(text) { this.own = text; this.children = []; }
  get textContent() { return this.own + this.children.map((child) => child.textContent ?? child).join(" "); }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.own = ""; this.children = children; }
  setAttribute() {}
  showModal() { this.open = true; }
  close() { this.open = false; this.listeners.close?.(); }
  addEventListener(name, listener) { this.listeners[name] = listener; }
  find(text) {
    for (const child of this.children) {
      if (!(child instanceof Element)) continue;
      const found = child.onclick && child.own === text ? child : child.find(text);
      if (found) return found;
    }
  }
}

/** The panel, open and with a sign-in under way. `answer(path)` answers the polls. */
async function signingIn(answer) {
  const opener = new Element(), body = new Element(), timers = new Map();
  let ids = 0;
  const app = { authorized: true, token: "fixture" };
  const reply = (status, data) => ({ ok: status < 400, status, json: async () => data });
  const browser = {
    window: {}, app, $: () => opener, document: { body, createElement: () => new Element() }, encodeURIComponent,
    setTimeout: (run) => (timers.set(++ids, run), ids), clearTimeout: (id) => timers.delete(id),
    async fetch(url, { method }) {
      const path = url.replace("/api/integrations/github", "");
      if (path === "/accounts") return reply(200, accounts);
      if (path.startsWith("/drafts")) return reply(200, { drafts: path.endsWith("pending") ? [draft] : [] });
      if (method === "POST" && path === "/device/start") return reply(200, { ...attempt });
      return answer(reply);
    },
  };
  runInNewContext(readFileSync(new URL("../web/github-connect.js", import.meta.url), "utf8"), browser);
  const settle = () => new Promise((done) => setTimeout(done, 0));
  const dialog = body.children[0];
  opener.listeners.click();
  await settle();
  dialog.find("Connect GitHub").onclick();
  await settle();
  assert.match(dialog.textContent, /WXYZ-1234/);
  assert.match(dialog.textContent, /acme\/api/);
  return {
    app, dialog, timers, settle, lock: browser.window.workspaceGitHub.lockIfNeeded,
    async tick() {
      const [[id, run]] = timers;
      timers.delete(id);
      run();
      await settle();
    },
  };
}

test("a sign-in goes on after failed polls and is given up after twelve in a row", async () => {
  let online = false;
  const panel = await signingIn((reply) => {
    if (!online) throw new TypeError("Failed to fetch");
    return reply(200, { ...attempt });
  });
  for (let i = 0; i < 11; i++) await panel.tick();
  assert.equal(panel.timers.size, 1);
  assert.match(panel.dialog.textContent, /Trying again/);
  // One answer starts the count again.
  online = true;
  await panel.tick();
  online = false;
  for (let i = 0; i < 11; i++) await panel.tick();
  assert.equal(panel.timers.size, 1);
  await panel.tick();
  assert.equal(panel.timers.size, 0);
  assert.match(panel.dialog.textContent, /Failed to fetch/);
  assert.doesNotMatch(panel.dialog.textContent, /WXYZ-1234/);
  panel.dialog.find("Start again").onclick();
  await panel.settle();
  assert.ok(panel.dialog.find("Connect GitHub"));
});

test("an attempt the server no longer knows ends at once", async () => {
  const panel = await signingIn((reply) => reply(404, { error: "This saved item is no longer available." }));
  await panel.tick();
  assert.equal(panel.timers.size, 0);
  assert.match(panel.dialog.textContent, /no longer available/);
});

test("locking the workspace closes the panel, stops the polls and clears the drafts", async () => {
  let release;
  const panel = await signingIn((reply) => new Promise((done) => { release = () => done(reply(200, { ...attempt })); }));
  panel.lock();
  assert.ok(panel.dialog.open);
  await panel.tick();
  panel.app.authorized = false;
  panel.lock();
  assert.equal(panel.dialog.open, false);
  // The poll that was under way answers after the lock.
  release();
  await panel.settle();
  assert.equal(panel.timers.size, 0);
  assert.doesNotMatch(panel.dialog.textContent, /WXYZ-1234|acme|Private/);
});
