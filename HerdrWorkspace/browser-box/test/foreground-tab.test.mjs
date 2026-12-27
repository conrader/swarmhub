import test from "node:test";
import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";

import {
  FOREGROUND_ACTION_METHODS,
  WsStreamParser,
  encodeWsFrame,
  startVisualProxy,
} from "../cdp-visual.mjs";

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

function encryptV10(plaintext) {
  const key = crypto.pbkdf2Sync("peanuts", "saltysalt", 1, 16, "sha1");
  const iv = Buffer.alloc(16, " ");
  const cipher = crypto.createCipheriv("aes-128-cbc", key, iv);
  return Buffer.concat([Buffer.from("v10"), cipher.update(plaintext, "utf8"), cipher.final()]);
}

function createTempLoginDb(rows) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-fg-test-"));
  const file = path.join(dir, "Login Data");
  const db = new DatabaseSync(file);
  db.exec(`
    CREATE TABLE logins (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      origin_url TEXT NOT NULL,
      action_url TEXT NOT NULL,
      username_value TEXT,
      password_value BLOB,
      signon_realm TEXT NOT NULL,
      date_last_used INTEGER DEFAULT 0,
      times_used INTEGER DEFAULT 0,
      blacklisted_by_user INTEGER DEFAULT 0
    );
  `);
  const insert = db.prepare(
    `INSERT INTO logins (origin_url, action_url, username_value, password_value, signon_realm, date_last_used, times_used, blacklisted_by_user)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
  );
  for (const r of rows) {
    insert.run(
      r.origin_url || r.signon_realm,
      r.action_url || r.signon_realm,
      r.username || "",
      r.password !== undefined ? encryptV10(r.password) : Buffer.alloc(0),
      r.signon_realm,
      r.date_last_used || 0,
      r.times_used || 0,
      r.blacklisted_by_user || 0,
    );
  }
  db.close();
  return { dir, file };
}

function connectClientWs(port, urlPath) {
  return new Promise((resolve, reject) => {
    const key = crypto.randomBytes(16).toString("base64");
    const socket = net.connect(port, "127.0.0.1", () => {
      socket.write(
        [
          `GET ${urlPath} HTTP/1.1`,
          `Host: 127.0.0.1:${port}`,
          "Upgrade: websocket",
          "Connection: Upgrade",
          `Sec-WebSocket-Key: ${key}`,
          "Sec-WebSocket-Version: 13",
          "",
          "",
        ].join("\r\n"),
      );
    });
    let buf = Buffer.alloc(0);
    const onData = (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      const idx = buf.indexOf("\r\n\r\n");
      if (idx === -1) return;
      socket.off("data", onData);
      const header = buf.subarray(0, idx).toString("latin1");
      if (!header.startsWith("HTTP/1.1 101")) {
        socket.destroy();
        reject(new Error(`WS upgrade failed: ${header.split("\r\n")[0]}`));
        return;
      }
      const leftover = buf.subarray(idx + 4);
      const received = [];
      const waiters = new Map();
      const eventWaiters = [];
      const parser = new WsStreamParser(({ opcode, payload }) => {
        if (opcode !== 0x1) return;
        const msg = JSON.parse(payload.toString("utf8"));
        received.push(msg);
        if (typeof msg.id === "number" && waiters.has(msg.id)) {
          const w = waiters.get(msg.id);
          waiters.delete(msg.id);
          w(msg);
        } else {
          for (let i = eventWaiters.length - 1; i >= 0; i--) {
            if (eventWaiters[i].pred(msg)) {
              const [{ resolve: res }] = eventWaiters.splice(i, 1);
              res(msg);
            }
          }
        }
      });
      socket.on("data", (c) => parser.push(c));
      if (leftover.length > 0) parser.push(leftover);

      const send = (id, method, params = {}, sessionId = undefined) =>
        new Promise((res, rej) => {
          const timer = setTimeout(() => {
            waiters.delete(id);
            rej(new Error(`Timed out waiting for CDP response id=${id} (${method})`));
          }, 2000);
          waiters.set(id, (msg) => {
            clearTimeout(timer);
            res(msg);
          });
          const payload = { id, method, params };
          if (sessionId) payload.sessionId = sessionId;
          socket.write(encodeWsFrame(JSON.stringify(payload), 0x1, true));
        });

      const waitForEvent = (pred, timeoutMs = 2000) =>
        new Promise((res, rej) => {
          const existing = received.find(pred);
          if (existing) return res(existing);
          const timer = setTimeout(() => rej(new Error("Timed out waiting for CDP event")), timeoutMs);
          eventWaiters.push({
            pred,
            resolve: (m) => {
              clearTimeout(timer);
              res(m);
            },
          });
        });

      resolve({
        socket,
        received,
        send,
        waitForEvent,
        close: () => socket.destroy(),
      });
    };
    socket.on("data", onData);
    socket.on("error", reject);
  });
}

async function createMockChromeServer({ pages = [], onEval = null, onCommand = null, noReply = null } = {}) {
  const chromeReceived = [];
  const chromeWaiters = [];
  const socketsByUrl = new Map();
  const allSockets = new Set();

  const server = http.createServer((req, res) => {
    const port = server.address().port;
    if (req.url === "/json/list") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify(
          pages.map((p) => ({
            ...p,
            webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/page/${p.id}`,
          })),
        ),
      );
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/browser/B1` }));
  });

  server.on("upgrade", (req, socket, head) => {
    allSockets.add(socket);
    const urlPath = req.url || "/";
    socketsByUrl.set(urlPath, socket);
    socket.on("close", () => {
      allSockets.delete(socket);
      if (socketsByUrl.get(urlPath) === socket) socketsByUrl.delete(urlPath);
    });
    const accept = crypto.createHash("sha1").update(req.headers["sec-websocket-key"] + WS_GUID).digest("base64");
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    const parser = new WsStreamParser(({ opcode, payload }) => {
      if (opcode !== 0x1) return;
      const msg = JSON.parse(payload.toString("utf8"));
      const entry = { urlPath, msg };
      chromeReceived.push(entry);
      for (let i = chromeWaiters.length - 1; i >= 0; i--) {
        if (chromeWaiters[i].pred(entry)) {
          const [{ resolve: res }] = chromeWaiters.splice(i, 1);
          res(entry);
        }
      }
      if (typeof onCommand === "function") {
        onCommand(msg, urlPath, socket);
      }
      if (noReply?.(msg)) return; // A page whose script blocks.
      let result = {};
      if (msg.method === "Runtime.evaluate" && typeof onEval === "function") {
        result = onEval(msg, urlPath) ?? {};
      }
      const reply = { id: msg.id, result };
      if (msg.sessionId) reply.sessionId = msg.sessionId;
      socket.write(encodeWsFrame(JSON.stringify(reply), 0x1, false));
    });
    socket.on("data", (c) => parser.push(c));
    if (head && head.length > 0) parser.push(head);
  });

  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;

  function emitFromChrome(eventObj, urlPath = "/devtools/browser/B1") {
    const socket = socketsByUrl.get(urlPath);
    assert.ok(socket, `Expected upstream socket for ${urlPath}`);
    socket.write(encodeWsFrame(JSON.stringify(eventObj), 0x1, false));
  }

  function waitForChromeMessage(pred, timeoutMs = 2000) {
    return new Promise((res, rej) => {
      const existing = chromeReceived.find(pred);
      if (existing) return res(existing);
      const timer = setTimeout(() => rej(new Error("Timed out waiting for Chrome message")), timeoutMs);
      chromeWaiters.push({
        pred,
        resolve: (entry) => {
          clearTimeout(timer);
          res(entry);
        },
      });
    });
  }

  async function close() {
    for (const s of allSockets) s.destroy();
    server.closeAllConnections?.();
    await new Promise((r) => server.close(r));
  }

  return { server, port, chromeReceived, emitFromChrome, waitForChromeMessage, close };
}

test("FOREGROUND_ACTION_METHODS includes user-facing bot operations and excludes Runtime probes", () => {
  for (const method of [
    "Page.navigate",
    "Page.reload",
    "Page.bringToFront",
    "Page.captureScreenshot",
    "Page.navigateToHistoryEntry",
    "Input.dispatchMouseEvent",
    "Input.dispatchKeyEvent",
    "Input.insertText",
    "Input.imeSetComposition",
    "DOM.focus",
    "DOM.scrollIntoViewIfNeeded",
    "DOM.setFileInputFiles",
  ]) {
    assert.ok(FOREGROUND_ACTION_METHODS.has(method), `Missing ${method}`);
  }
  assert.equal(
    FOREGROUND_ACTION_METHODS.has("Runtime.evaluate"),
    false,
    "Runtime.evaluate must NOT trigger tab activation (Playwright runs document.title on every tab)",
  );
  assert.equal(
    FOREGROUND_ACTION_METHODS.has("Runtime.callFunctionOn"),
    false,
    "Runtime.callFunctionOn must NOT trigger tab activation",
  );
});

test("bot operations on background tab inject Target.activateTarget + Page.bringToFront BEFORE forwarding, and swallow internal responses", async () => {
  const mockChrome = await createMockChromeServer();
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    glideDelayMs: 0,
    foregroundThrottleMs: 1000,
  });

  const client = await connectClientWs(visual.cdpPort, "/devtools/browser/B1");
  try {
    // Attach Tab 0 (T0 -> S0) and Tab 1 (T1 -> S1).
    // After attaching T1, T1 is the last activated target.
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S0", targetInfo: { targetId: "T0", type: "page", url: "https://stripe.com/login" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S0");

    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S1", targetInfo: { targetId: "T1", type: "page", url: "https://facebook.com" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S1");

    // Clear log before testing bot operations on background Tab 0.
    mockChrome.chromeReceived.length = 0;

    // 1. Page.navigate on background Tab 0 (S0) must inject Target.activateTarget(T0) + Page.bringToFront(S0) BEFORE Page.navigate!
    const navRes = await client.send(101, "Page.navigate", { url: "https://example.com" }, "S0");
    assert.equal(navRes.id, 101);

    const navOrder = mockChrome.chromeReceived.map((e) => ({
      method: e.msg.method,
      targetId: e.msg.params?.targetId,
      sessionId: e.msg.sessionId,
      id: e.msg.id,
    }));
    const idxActivate = navOrder.findIndex((m) => m.method === "Target.activateTarget" && m.targetId === "T0");
    const idxBring = navOrder.findIndex((m) => m.method === "Page.bringToFront" && m.sessionId === "S0");
    const idxNav = navOrder.findIndex((m) => m.method === "Page.navigate" && m.id === 101);
    assert.ok(idxActivate !== -1, "Expected Target.activateTarget for T0");
    assert.ok(idxBring !== -1, "Expected Page.bringToFront for S0");
    assert.ok(idxNav !== -1, "Expected forwarded Page.navigate");
    assert.ok(idxActivate < idxNav, "Target.activateTarget must be sent BEFORE Page.navigate");
    assert.ok(idxBring < idxNav, "Page.bringToFront must be sent BEFORE Page.navigate");
    assert.ok(navOrder[idxActivate].id >= 900_000_000, "Target.activateTarget must use internalId");
    assert.ok(navOrder[idxBring].id >= 900_000_000, "Page.bringToFront must use internalId");

    // 2. Switch to Tab 1 via Input.dispatchMouseEvent -> must activate T1 BEFORE mouse event!
    mockChrome.chromeReceived.length = 0;
    const mouseRes = await client.send(
      102,
      "Input.dispatchMouseEvent",
      { type: "mouseMoved", x: 120, y: 240 },
      "S1",
    );
    assert.equal(mouseRes.id, 102);

    const mouseOrder = mockChrome.chromeReceived.map((e) => e.msg);
    const mActivate = mouseOrder.findIndex((m) => m.method === "Target.activateTarget" && m.params?.targetId === "T1");
    const mBring = mouseOrder.findIndex((m) => m.method === "Page.bringToFront" && m.sessionId === "S1");
    const mMouse = mouseOrder.findIndex((m) => m.method === "Input.dispatchMouseEvent" && m.id === 102);
    assert.ok(mActivate !== -1 && mBring !== -1 && mMouse !== -1);
    assert.ok(mActivate < mMouse, "Target.activateTarget must precede Input.dispatchMouseEvent");
    assert.ok(mBring < mMouse, "Page.bringToFront must precede Input.dispatchMouseEvent");

    // 3. Switch back to Tab 0 via DOM.focus -> must activate T0 BEFORE DOM.focus!
    mockChrome.chromeReceived.length = 0;
    const focusRes = await client.send(103, "DOM.focus", { backendNodeId: 42 }, "S0");
    assert.equal(focusRes.id, 103);

    const focusOrder = mockChrome.chromeReceived.map((e) => e.msg);
    const fActivate = focusOrder.findIndex((m) => m.method === "Target.activateTarget" && m.params?.targetId === "T0");
    const fBring = focusOrder.findIndex((m) => m.method === "Page.bringToFront" && m.sessionId === "S0");
    const fFocus = focusOrder.findIndex((m) => m.method === "DOM.focus" && m.id === 103);
    assert.ok(fActivate !== -1 && fBring !== -1 && fFocus !== -1);
    assert.ok(fActivate < fFocus, "Target.activateTarget must precede DOM.focus");
    assert.ok(fBring < fFocus, "Page.bringToFront must precede DOM.focus");

    // 4. Page.bringToFront from client on Tab 1 injects Target.activateTarget(T1) without duplicating Page.bringToFront!
    mockChrome.chromeReceived.length = 0;
    const btfRes = await client.send(104, "Page.bringToFront", {}, "S1");
    assert.equal(btfRes.id, 104);

    const btfMsgs = mockChrome.chromeReceived.map((e) => e.msg);
    assert.equal(
      btfMsgs.filter((m) => m.method === "Target.activateTarget" && m.params?.targetId === "T1").length,
      1,
    );
    assert.equal(
      btfMsgs.filter((m) => m.method === "Page.bringToFront").length,
      1,
      "Should forward client's Page.bringToFront without injecting a duplicate",
    );
    assert.equal(btfMsgs.find((m) => m.method === "Page.bringToFront").id, 104);

    // 5. Verify ZERO internal command responses (>= 900_000_000) ever leaked back to Playwright!
    const leaked = client.received.filter((m) => typeof m.id === "number" && m.id >= 900_000_000);
    assert.deepEqual(leaked, [], "Internal CDP responses must be swallowed and never leaked to Playwright");
  } finally {
    client.close();
    await mockChrome.close();
    await visual.close();
  }
});

test("tab switch activates immediately, rapid same-tab moves are throttled, and post-throttle action re-activates", async () => {
  const mockChrome = await createMockChromeServer();
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    glideDelayMs: 0,
    foregroundThrottleMs: 120,
  });

  const client = await connectClientWs(visual.cdpPort, "/devtools/browser/B1");
  try {
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S0", targetInfo: { targetId: "T0", type: "page", url: "https://tab0.example" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S0");

    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S1", targetInfo: { targetId: "T1", type: "page", url: "https://tab1.example" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S1");

    // Switching from T1 -> T0 activates T0 immediately.
    mockChrome.chromeReceived.length = 0;
    await client.send(201, "Input.dispatchMouseEvent", { type: "mouseMoved", x: 10, y: 10 }, "S0");
    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Target.activateTarget").length,
      1,
    );

    // 5 rapid consecutive mouse moves on T0 within throttle window must NOT spam Target.activateTarget.
    mockChrome.chromeReceived.length = 0;
    for (let i = 0; i < 5; i++) {
      await client.send(210 + i, "Input.dispatchMouseEvent", { type: "mouseMoved", x: 20 + i, y: 20 + i }, "S0");
    }
    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Target.activateTarget").length,
      0,
      "Rapid same-tab mouse moves must be throttled",
    );

    // Switching to T1 within the throttle window still activates T1 immediately!
    mockChrome.chromeReceived.length = 0;
    await client.send(220, "Input.dispatchMouseEvent", { type: "mouseMoved", x: 50, y: 50 }, "S1");
    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T1",
      ).length,
      1,
      "Switching tabs must bypass throttle and activate immediately",
    );

    // Wait past throttle window (simulating user manually clicking another tab in VNC),
    // then next real action on T1 must re-activate T1, while Runtime.evaluate must NOT!
    await new Promise((r) => setTimeout(r, 150));
    mockChrome.chromeReceived.length = 0;
    await client.send(221, "Runtime.evaluate", { expression: "document.title" }, "S1");
    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Target.activateTarget").length,
      0,
      "Runtime.evaluate must not activate tabs even after throttle window",
    );

    mockChrome.chromeReceived.length = 0;
    await client.send(222, "Input.dispatchKeyEvent", { type: "keyDown", key: "Enter" }, "S1");
    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T1",
      ).length,
      1,
      "Real action after throttle window must re-activate tab",
    );
  } finally {
    client.close();
    await mockChrome.close();
    await visual.close();
  }
});

test("Target.attachedToTarget activates normal pages, skips internal DevTools/extension pages, and Target.detachedFromTarget resets state", async () => {
  const mockChrome = await createMockChromeServer();
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    glideDelayMs: 0,
    foregroundThrottleMs: 1000,
  });

  const client = await connectClientWs(visual.cdpPort, "/devtools/browser/B1");
  try {
    // 1. New normal page (about:blank) activates immediately.
    mockChrome.chromeReceived.length = 0;
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S_NEW", targetInfo: { targetId: "T_NEW", type: "page", url: "about:blank" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S_NEW");
    await mockChrome.waitForChromeMessage(
      (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T_NEW",
    );
    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T_NEW",
      ).length,
      1,
      "New about:blank page must be activated on attach",
    );

    // 2. Internal DevTools and extension pages must NOT be activated on attach.
    mockChrome.chromeReceived.length = 0;
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: {
        sessionId: "S_DEV",
        targetInfo: { targetId: "T_DEV", type: "page", url: "devtools://devtools/bundled/inspector.html" },
      },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S_DEV");

    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: {
        sessionId: "S_EXT",
        targetInfo: { targetId: "T_EXT", type: "page", url: "chrome-extension://abcdef/popup.html" },
      },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S_EXT");
    // Flush round-trip to ensure any async internal commands would have arrived at mockChrome.
    await client.send(301, "Browser.getVersion", {});

    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Target.activateTarget").length,
      0,
      "DevTools and chrome-extension pages must not be auto-activated",
    );

    // 3. Detach T_NEW resets lastActivatedTargetId so a subsequent activation/action on T_NEW activates immediately.
    mockChrome.emitFromChrome({
      method: "Target.detachedFromTarget",
      params: { sessionId: "S_NEW", targetId: "T_NEW" },
    });
    await client.waitForEvent((m) => m.method === "Target.detachedFromTarget" && m.params?.sessionId === "S_NEW");

    mockChrome.chromeReceived.length = 0;
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S_NEW2", targetInfo: { targetId: "T_NEW", type: "page", url: "https://example.com" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S_NEW2");
    await mockChrome.waitForChromeMessage(
      (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T_NEW",
    );
    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T_NEW",
      ).length,
      1,
    );
  } finally {
    client.close();
    await mockChrome.close();
    await visual.close();
  }
});

test("handleFillSavedLogin activates the target tab via Target.activateTarget and Page.bringToFront", async () => {
  const secretPassword = "LoginSecret!42";
  const { dir, file: loginDbFile } = createTempLoginDb([
    {
      signon_realm: "https://accounts.example.com/",
      username: "user@example.com",
      password: secretPassword,
      date_last_used: 100,
    },
  ]);

  let origin = "https://accounts.example.com";
  let originWhenTyping = origin;
  const mockChrome = await createMockChromeServer({
    pages: [
      { id: "TAB0", type: "page", url: "https://other.example.com" },
      { id: "TAB1", type: "page", url: "https://accounts.example.com/login" },
    ],
    onEval: (msg) => {
      const expr = msg.params?.expression || "";
      if (expr.includes("hasPasswordField")) {
        return {
          result: {
            value: {
              origin,
              href: `${origin}/login`,
              hasPasswordField: true,
              pwRect: { x: 200, y: 200 },
              userInputEmpty: false,
              pageHintText: "user@example.com",
            },
          },
        };
      }
      if (expr.includes("hadValue")) {
        return { result: { value: { ok: true, origin: originWhenTyping, hadValue: false, x: 200, y: 200 } } };
      }
      if (expr.includes("document.activeElement")) {
        return { result: { value: true } };
      }
      return {};
    },
  });

  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    loginDataPath: loginDbFile,
    glideDelayMs: 0,
  });

  try {
    const post = (request) => new Promise((resolve, reject) => {
      const body = JSON.stringify(request);
      const req = http.request(
        {
          host: "127.0.0.1",
          port: visual.controlPort,
          method: "POST",
          path: "/fill-saved-login",
          headers: { "content-type": "application/json", "content-length": String(Buffer.byteLength(body)) },
        },
        (res) => {
          const chunks = [];
          res.on("data", (c) => chunks.push(c));
          res.on("end", () => resolve(JSON.parse(Buffer.concat(chunks).toString("utf8"))));
        },
      );
      req.on("error", reject);
      req.end(body);
    });

    const listedTab = { index: 1, url: "https://accounts.example.com/login" };
    const resp = await post({ listedTab });
    assert.equal(resp.ok, true);
    assert.equal(resp.filled, true);

    const activateCall = mockChrome.chromeReceived.find(
      (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "TAB1",
    );
    const bringCall = mockChrome.chromeReceived.find(
      (e) => e.urlPath === "/devtools/page/TAB1" && e.msg.method === "Page.bringToFront",
    );
    assert.ok(activateCall, "fill-saved-login must call Target.activateTarget on the target tab");
    assert.ok(bringCall, "fill-saved-login must call Page.bringToFront on the target tab");

    // Nothing is typed into a guessed tab, nor into a page that moved to another site meanwhile.
    mockChrome.chromeReceived.length = 0;
    for (const guess of [{}, { tab: 1 }, { listedTab: { index: 1, url: "https://gone.example.com/" } }]) {
      assert.equal((await post(guess)).ok, false, JSON.stringify(guess));
    }
    originWhenTyping = "https://other.example.net";
    assert.equal((await post({ listedTab })).reason, "page_changed");
    origin = "https://other.example.net";
    assert.equal((await post({ listedTab })).reason, "page_changed");
    assert.ok(!mockChrome.chromeReceived.some((e) => e.msg.method === "Input.insertText"), "nothing was typed");
  } finally {
    await visual.close();
    await mockChrome.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("a hung background tab does not hold up the title list Playwright reads after every tool call", async () => {
  const title = (id, sid) => [
    id,
    "Runtime.callFunctionOn",
    { functionDeclaration: "(s, ...a) => s.evaluate(...a)", objectId: "u", arguments: [{ value: "() => document.title" }], returnByValue: true },
    sid,
  ];
  let hung = true;
  const mockChrome = await createMockChromeServer({
    noReply: (msg) => hung && msg.sessionId === "S1" && msg.method === "Runtime.callFunctionOn",
  });
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port, listenPort: 0, controlPort: 0, glideDelayMs: 0, titleTimeoutMs: 150,
  });
  const client = await connectClientWs(visual.cdpPort, "/devtools/browser/B1");
  try {
    for (const [sessionId, targetId] of [["S0", "T0"], ["S1", "T1"]]) {
      mockChrome.emitFromChrome({
        method: "Target.attachedToTarget",
        params: { sessionId, targetInfo: { targetId, type: "page", url: `https://${targetId}.example` } },
      });
      await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === sessionId);
    }
    const asked = () => mockChrome.chromeReceived.filter((e) => e.msg.sessionId === "S1" && e.msg.method === "Runtime.callFunctionOn").length;
    const healthy = await client.send(...title(501, "S0"));
    assert.deepEqual(healthy.result, {}, "a page that answers is passed on as it is");
    const first = await client.send(...title(502, "S1"));
    assert.equal(first.result.result.value, "(not responding)");
    const since = Date.now();
    assert.equal((await client.send(...title(503, "S1"))).result.result.value, "(not responding)");
    assert.ok(Date.now() - since < 100, "the next read does not wait again");
    assert.equal(asked(), 1, "a hung page is not asked twice");

    // The page goes on: its late answer is kept for the title and not given to Playwright a second time.
    hung = false;
    mockChrome.emitFromChrome({ id: 502, sessionId: "S1", result: { result: { type: "string", value: "Awake" } } });
    mockChrome.emitFromChrome({ method: "Test.after", params: {} });
    await client.waitForEvent((m) => m.method === "Test.after");
    assert.equal(client.received.filter((m) => m.id === 502).length, 1);
    await client.send(...title(504, "S1"));
    assert.equal(asked(), 2, "a page that is alive is asked again");
  } finally {
    client.close?.();
    await visual.close();
    await mockChrome.close();
  }
});

test("Operator working on Tab 2 is NOT yanked back to Tab 0 by Playwright headerSnapshot Runtime.evaluate/callFunctionOn probes", async () => {
  const mockChrome = await createMockChromeServer();
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    glideDelayMs: 0,
    foregroundThrottleMs: 1000,
  });

  const client = await connectClientWs(visual.cdpPort, "/devtools/browser/B1");
  try {
    // Attach Tab 0 (first tab) and Tab 1 (second tab).
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S0", targetInfo: { targetId: "T0", type: "page", url: "https://first-tab.example" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S0");

    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S1", targetInfo: { targetId: "T1", type: "page", url: "https://second-tab.example" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S1");

    // 1. Operator selects Tab 2 (S1) via browser_tabs(select, 1) -> Page.bringToFront on S1.
    mockChrome.chromeReceived.length = 0;
    await client.send(401, "Page.bringToFront", {}, "S1");

    // Playwright MCP immediately calls Tab.headerSnapshot() -> page.title() -> Runtime.evaluate
    // across ALL tabs (including S1 then S0, or S0 then S1) and Runtime.callFunctionOn.
    await client.send(402, "Runtime.evaluate", { expression: "(() => document.title)()", returnByValue: true }, "S1");
    await client.send(403, "Runtime.evaluate", { expression: "(() => document.title)()", returnByValue: true }, "S0");
    await client.send(
      404,
      "Runtime.callFunctionOn",
      { functionDeclaration: "() => document.title", objectId: "obj-0", returnByValue: true },
      "S0",
    );

    const switchedToT0 = mockChrome.chromeReceived.filter(
      (e) =>
        (e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T0") ||
        (e.msg.method === "Page.bringToFront" && e.msg.sessionId === "S0"),
    );
    assert.deepEqual(switchedToT0, [], "headerSnapshot Runtime probes on Tab 0 must NEVER switch Chrome back to Tab 0");

    // 2. Operator clicks and types on Tab 2 (S1), followed again by headerSnapshot probes on Tab 0.
    mockChrome.chromeReceived.length = 0;
    await client.send(405, "DOM.scrollIntoViewIfNeeded", { backendNodeId: 10 }, "S1");
    await client.send(406, "Input.dispatchMouseEvent", { type: "mousePressed", x: 100, y: 120, button: "left" }, "S1");
    await client.send(407, "Input.insertText", { text: "hello" }, "S1");
    // Simulate S0 title evaluation arriving last after the action completes.
    await client.send(408, "Runtime.evaluate", { expression: "(() => document.title)()", returnByValue: true }, "S1");
    await client.send(409, "Runtime.evaluate", { expression: "(() => document.title)()", returnByValue: true }, "S0");

    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T0",
      ).length,
      0,
      "Chrome must stay on Tab 2 after click/type + headerSnapshot probes on Tab 0",
    );
    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Page.bringToFront" && e.msg.sessionId === "S0").length,
      0,
      "Must not send Page.bringToFront on Tab 0 for Runtime.evaluate",
    );

    // 3. A subsequent action on Tab 2 within the throttle window confirms lastActivatedTargetId
    //    was NOT corrupted to T0 (so it remains throttled instead of treating S1 as a tab switch).
    mockChrome.chromeReceived.length = 0;
    await client.send(410, "Input.dispatchMouseEvent", { type: "mouseMoved", x: 105, y: 125 }, "S1");
    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Target.activateTarget").length,
      0,
      "lastActivatedTargetId must stay T1 so same-tab follow-ups remain throttled",
    );
  } finally {
    client.close();
    await mockChrome.close();
    await visual.close();
  }
});

test("Target.setAutoAttach initial attach burst does NOT yank active tab to Tab 0, while newly opened tabs still activate", async () => {
  const mockChrome = await createMockChromeServer({
    onCommand: (msg, _urlPath, socket) => {
      if (!msg.sessionId && msg.method === "Target.setAutoAttach") {
        // Simulate Chrome emitting pre-existing targets in reverse order (Tab 1 then Tab 0)
        // BEFORE sending the Target.setAutoAttach response.
        socket.write(
          encodeWsFrame(
            JSON.stringify({
              method: "Target.attachedToTarget",
              params: {
                sessionId: "S1",
                targetInfo: { targetId: "T1", type: "page", url: "https://second-tab.example" },
              },
            }),
            0x1,
            false,
          ),
        );
        socket.write(
          encodeWsFrame(
            JSON.stringify({
              method: "Target.attachedToTarget",
              params: {
                sessionId: "S0",
                targetInfo: { targetId: "T0", type: "page", url: "https://first-tab.example" },
              },
            }),
            0x1,
            false,
          ),
        );
      }
    },
  });

  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    glideDelayMs: 0,
    foregroundThrottleMs: 1000,
  });

  const client = await connectClientWs(visual.cdpPort, "/devtools/browser/B1");
  try {
    // 1. Initial Target.setAutoAttach attaches pre-existing T1 and T0.
    const autoAttachRes = await client.send(501, "Target.setAutoAttach", {
      autoAttach: true,
      waitForDebuggerOnStart: true,
      flatten: true,
    });
    assert.equal(autoAttachRes.id, 501);
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S0");
    // Flush round-trip to make sure any async internal messages would have reached Chrome.
    await client.send(502, "Browser.getVersion", {});

    // Overlays MUST still be installed on both pre-existing tabs.
    const overlayInstalls = mockChrome.chromeReceived.filter(
      (e) => e.msg.method === "Page.addScriptToEvaluateOnNewDocument",
    );
    assert.ok(overlayInstalls.some((e) => e.msg.sessionId === "S1"), "Overlay must be installed on S1");
    assert.ok(overlayInstalls.some((e) => e.msg.sessionId === "S0"), "Overlay must be installed on S0");

    // ZERO Target.activateTarget calls during Target.setAutoAttach!
    assert.equal(
      mockChrome.chromeReceived.filter((e) => e.msg.method === "Target.activateTarget").length,
      0,
      "Pre-existing tabs attached during Target.setAutoAttach must NOT trigger Target.activateTarget",
    );

    // 2. After Target.setAutoAttach completes, a genuinely NEW tab (e.g. browser_tabs(new) or target=_blank)
    //    MUST still be activated on attach!
    mockChrome.chromeReceived.length = 0;
    mockChrome.emitFromChrome({
      method: "Target.attachedToTarget",
      params: { sessionId: "S2", targetInfo: { targetId: "T2", type: "page", url: "https://new-tab.example" } },
    });
    await client.waitForEvent((m) => m.method === "Target.attachedToTarget" && m.params?.sessionId === "S2");
    await mockChrome.waitForChromeMessage(
      (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T2",
    );
    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T2",
      ).length,
      1,
      "Newly created tab after Target.setAutoAttach must still activate immediately",
    );

    // 3. And subsequent UI actions on pre-existing S1 DO activate T1!
    mockChrome.chromeReceived.length = 0;
    await client.send(503, "Input.dispatchMouseEvent", { type: "mouseMoved", x: 50, y: 60 }, "S1");
    assert.equal(
      mockChrome.chromeReceived.filter(
        (e) => e.msg.method === "Target.activateTarget" && e.msg.params?.targetId === "T1",
      ).length,
      1,
      "Foreground action on pre-existing tab S1 must activate T1",
    );
  } finally {
    client.close();
    await mockChrome.close();
    await visual.close();
  }
});
