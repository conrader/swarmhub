import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";

const chromium = process.env.SWARMHUB_E2E_CHROMIUM;
const source = await readFile(new URL("../../src/browser_box/cookie-dismiss.js", import.meta.url), "utf8");
const polish = `
  <div class="ui-dialog" role="dialog">
    <div class="ui-dialog-titlebar">
      <span class="ui-dialog-title">Polityka plików cookie</span>
      <button id="close" class="ui-dialog-titlebar-close" aria-label="Zamknij">×</button>
    </div>
    <p>Szanowni Państwo, w ramach naszego serwisu stosujemy pliki cookies.</p>
    <button id="accept">Akceptuję</button>
  </div>`;
const english = `<aside style="position:fixed;bottom:0">
  We use cookies to improve your experience.
  <button id="reject">Reject all</button><button id="accept">Accept all</button>
</aside>`;

async function connect(browser) {
  let output = "";
  const endpoint = await new Promise((resolve, reject) => {
    browser.stderr.on("data", chunk => {
      output += chunk;
      const match = output.match(/DevTools listening on (ws:\/\/\S+)/);
      if (match) resolve(match[1]);
    });
    browser.once("error", reject);
    browser.once("exit", () => reject(new Error(output)));
  });
  const socket = new WebSocket(endpoint);
  await once(socket, "open");
  const pending = new Map();
  const events = new Map();
  let nextId = 0;
  socket.addEventListener("message", event => {
    const message = JSON.parse(event.data);
    if (pending.has(message.id)) {
      pending.get(message.id)(message);
      pending.delete(message.id);
    }
    events.get(message.method)?.(message);
  });
  return {
    close: () => socket.close(),
    on: (method, callback) => events.set(method, callback),
    send(method, params = {}, sessionId) {
      return new Promise((resolve, reject) => {
        const id = ++nextId;
        pending.set(id, response => {
          if (response.error) reject(new Error(`${method}: ${response.error.message}`));
          else resolve(response.result);
        });
        socket.send(JSON.stringify({ id, method, params, sessionId }));
      });
    },
  };
}

test("Browser Box cookie dismissal in Chromium", {
  skip: chromium ? false : "set SWARMHUB_E2E_CHROMIUM to a Chromium executable",
  timeout: 30000,
}, async t => {
  const fixtures = new Map([
    ["/polish", polish],
    ["/english", english],
    ["/german", '<aside style="position:sticky"><h2>Cookie-Einstellungen</h2><button id="accept">Alle akzeptieren</button></aside>'],
    ["/french", '<div role="dialog"><h2>Politique de cookies</h2><button id="accept">Tout accepter</button></div>'],
    ["/spanish", '<dialog open><h2>Política de galletas</h2><button id="accept">Aceptar todo</button></dialog>'],
    ["/hidden", '<div id="onetrust-banner-sdk" hidden><button id="onetrust-accept-btn-handler">Allow</button></div>'],
    ["/close", polish.replace('<button id="accept">Akceptuję</button>', "")],
    ["/onetrust", '<div id="onetrust-banner-sdk"><button id="onetrust-accept-btn-handler">Allow</button></div>'],
    ["/cookiebot", '<div id="CybotCookiebotDialog"><button id="CybotCookiebotDialogBodyButtonAccept">Allow</button></div>'],
    ["/quantcast", '<div class="qc-cmp2-container"><button class="qc-cmp2-summary-buttons" id="settings">Settings</button><button mode="primary" id="accept">Accept all</button></div>'],
    ["/shadow", '<div id="usercentrics-root"></div>'],
    ["/invoice-modal", '<dialog open class="cookies"><h2>Payment confirmation</h2>We use cookies.<button id="pay">OK</button></dialog>'],
    ["/terms", '<dialog open><h2>Terms and Conditions</h2>We use cookies.<button id="terms">I agree</button></dialog>'],
    ["/delete", '<dialog open><h2>Delete account</h2>Your cookies will be removed.<button id="delete">Accept</button></dialog>'],
    ["/unrelated", '<dialog open><h2>Newsletter</h2>We use cookies.<button id="newsletter">OK</button></dialog>'],
    ["/checkout", polish],
    ["/form-action", '<div role="dialog"><h2>Cookies</h2><form action="/checkout"><button id="submit">Accept</button></form></div>'],
    ["/oauth-query", polish],
    ["/login/oauth/authorize", polish],
    ["/dynamic", ""],
    ["/blocked-by-csp", english],
  ]);
  const server = createServer((request, response) => {
    const url = new URL(request.url, "http://localhost");
    if (url.pathname === "/blocked-by-csp") response.setHeader("Content-Security-Policy", "script-src 'none'");
    response.setHeader("Content-Type", "text/html; charset=utf-8");
    response.end(`<!doctype html><meta charset="utf-8">${fixtures.get(url.pathname) ?? ""}`);
  });
  server.listen(0, "0.0.0.0");
  await once(server, "listening");
  const port = server.address().port;
  const origin = `http://127.0.0.1:${port}`;
  t.after(() => server.close());
  const profile = await mkdtemp(join(tmpdir(), "swarmhub-cookie-test-"));
  const browser = spawn(chromium, [
    "--headless", "--no-sandbox", "--site-per-process", "--remote-debugging-port=0",
    `--user-data-dir=${profile}`, "about:blank",
  ], { stdio: ["ignore", "ignore", "pipe"] });
  const exited = new Promise(resolve => browser.once("close", resolve));
  t.after(async () => {
    browser.kill();
    await exited;
    await rm(profile, { recursive: true, force: true });
  });
  const cdp = await connect(browser);
  t.after(() => cdp.close());

  const install = sessionId => cdp.send("Page.addScriptToEvaluateOnNewDocument",
    { source, worldName: "swarmhub-cookie-dismiss", runImmediately: true }, sessionId);
  const autoAttach = (type, sessionId) => cdp.send("Target.setAutoAttach", {
    autoAttach: true, waitForDebuggerOnStart: false, flatten: true,
    filter: [{ type }, { exclude: true }],
  }, sessionId);
  const sessions = new Map();
  let installOnAttach = true;
  cdp.on("Target.attachedToTarget", ({ params: { sessionId, targetInfo } }) => {
    sessions.set(targetInfo.targetId, { sessionId, ready: Promise.all([
      autoAttach("iframe", sessionId), cdp.send("Runtime.enable", {}, sessionId),
      ...(installOnAttach ? [install(sessionId)] : []),
    ]), targetInfo });
  });
  await autoAttach("page");
  const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId, ready } = sessions.get(targetId);
  await ready;
  // A test-world capture listener is registered after the feature but before its first scan.
  const recorder = `globalThis.clicks = [];
    document.addEventListener("click", event => clicks.push(event.composedPath()[0].id), true);`;
  await cdp.send("Page.addScriptToEvaluateOnNewDocument", { source: recorder }, sessionId);

  async function evaluate(expression, sid = sessionId) {
    const result = await cdp.send("Runtime.evaluate", { expression, returnByValue: true }, sid);
    assert.equal(result.exceptionDetails, undefined, JSON.stringify(result.exceptionDetails));
    return result.result.value;
  }

  async function navigate(path, sid = sessionId) {
    const loaded = new Promise(resolve => cdp.on("Page.loadEventFired", event => {
      if (event.sessionId === sid) resolve();
    }));
    await cdp.send("Page.enable", {}, sid);
    await cdp.send("Page.navigate", { url: origin + path }, sid);
    await loaded;
  }

  for (const [path, clicked] of [
    ...["/polish", "/english", "/german", "/french", "/spanish"].map(path => [path, ["accept"]]),
    ["/close", ["close"]],
    ["/onetrust", ["onetrust-accept-btn-handler"]],
    ["/cookiebot", ["CybotCookiebotDialogBodyButtonAccept"]],
    ["/quantcast", ["accept"]], ["/blocked-by-csp", ["accept"]],
    ...["/hidden", "/invoice-modal", "/terms", "/delete", "/unrelated", "/form-action", "/checkout",
      "/login/oauth/authorize", "/oauth-query?client_id=client&response_type=code"]
      .map(path => [path, []]),
  ]) {
    await t.test(path, async () => {
      await navigate(path);
      await delay(500);
      assert.deepEqual(await evaluate("clicks"), clicked);
    });
  }

  await t.test("late overlay and duplicate injection click only once", async () => {
    await navigate("/dynamic");
    await delay(200);
    await evaluate(`document.body.innerHTML = ${JSON.stringify(polish)}`);
    await install(sessionId);
    await delay(200);
    await evaluate(`document.querySelector(".ui-dialog").classList.add("rerendered")`);
    await delay(200);
    assert.deepEqual(await evaluate("clicks"), ["accept"]);
  });

  await t.test("Usercentrics shadow DOM", async () => {
    await navigate("/shadow");
    await evaluate(`document.querySelector("#usercentrics-root").attachShadow({ mode: "open" })
      .innerHTML = '<button data-testid="uc-accept-all-button" id="accept">Accept all</button>'`);
    await delay(350);
    assert.deepEqual(await evaluate("clicks"), ["accept"]);
  });

  await t.test("registration also runs in a document already open in another tab", async () => {
    installOnAttach = false;
    const { targetId: existingId } = await cdp.send("Target.createTarget", { url: "about:blank" });
    const { sessionId: existing, ready: existingReady } = sessions.get(existingId);
    await existingReady;
    installOnAttach = true;

    await navigate("/polish", existing);
    await evaluate(recorder, existing);
    await install(existing);
    await delay(350);
    assert.deepEqual(await evaluate("clicks", existing), ["accept"]);
    await cdp.send("Target.closeTarget", { targetId: existingId });
  });

  await t.test("same-process iframe and cross-site iframe", async () => {
    const frame = '<div role="dialog"><h2>Cookies</h2><button id="accept" onclick="this.textContent=\'Clicked\'">Accept</button></div>';
    fixtures.set("/frame", frame);
    fixtures.set("/frames", `<iframe src="/frame"></iframe><iframe src="http://localhost:${port}/frame"></iframe>`);
    await navigate("/frames");
    const remote = Array.from(sessions.values()).find(({ targetInfo }) => targetInfo.type === "iframe");
    assert.ok(remote, "cross-site iframe has an independent CDP session");
    await remote.ready;
    await delay(800);
    assert.equal(await evaluate('document.querySelector("iframe").contentDocument.querySelector("button").textContent'), "Clicked");
    assert.equal(await evaluate('document.querySelector("button").textContent', remote.sessionId), "Clicked");
  });
});
