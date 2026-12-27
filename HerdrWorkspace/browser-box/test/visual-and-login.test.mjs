import test from "node:test";
import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import { DatabaseSync } from "node:sqlite";

import {
  WsStreamParser,
  decryptChromeBasicPassword,
  encodeWsFrame,
  querySavedLoginsForOrigin,
  resolveActivePageTarget,
  selectSavedAccount,
  startVisualProxy,
} from "../cdp-visual.mjs";
import {
  describeToolCall,
  formatFillSavedLoginResult,
  startMcpProxy,
} from "../mcp-proxy.mjs";

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

function encryptV10(plaintext) {
  const key = crypto.pbkdf2Sync("peanuts", "saltysalt", 1, 16, "sha1");
  const iv = Buffer.alloc(16, " ");
  const cipher = crypto.createCipheriv("aes-128-cbc", key, iv);
  return Buffer.concat([Buffer.from("v10"), cipher.update(plaintext, "utf8"), cipher.final()]);
}

function createTempLoginDb(rows) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-login-test-"));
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

test("v10 decrypt round-trip matches Chrome --password-store=basic", () => {
  const secret = "S3cr3t!P@ssw0rd#2026";
  const enc = encryptV10(secret);
  assert.equal(enc.subarray(0, 3).toString("utf8"), "v10");
  assert.equal(decryptChromeBasicPassword(enc), secret);
});

test("querySavedLoginsForOrigin enforces strict exact-origin match and skips blacklisted", () => {
  const { dir, file } = createTempLoginDb([
    {
      signon_realm: "https://accounts.google.com/",
      username: "alex@example.com",
      password: "google-secret-1",
      date_last_used: 200,
    },
    {
      signon_realm: "https://accounts.google.com/",
      username: "work@example.com",
      password: "google-secret-2",
      date_last_used: 100,
    },
    {
      signon_realm: "https://accounts.google.com/",
      username: "blocked@example.com",
      password: "blocked-secret",
      blacklisted_by_user: 1,
    },
    {
      signon_realm: "http://accounts.google.com/",
      username: "http-only@example.com",
      password: "http-secret",
    },
    {
      signon_realm: "https://evil-accounts.google.com/",
      username: "evil@example.com",
      password: "evil-secret",
    },
    {
      signon_realm: "https://google.com/",
      username: "root@example.com",
      password: "root-secret",
    },
  ]);

  try {
    const matches = querySavedLoginsForOrigin(file, "https://accounts.google.com/v3/signin");
    assert.deepEqual(
      matches.map((m) => m.username),
      ["alex@example.com", "work@example.com"],
    );
    assert.equal(matches[0].password, "google-secret-1");

    // Different subdomain or scheme must get zero matches.
    assert.deepEqual(querySavedLoginsForOrigin(file, "https://mail.google.com"), []);
    assert.deepEqual(querySavedLoginsForOrigin(file, "https://evil.com"), []);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("querySavedLoginsForOrigin handles 64-bit Chrome WebKit microsecond timestamps (> MAX_SAFE_INTEGER)", () => {
  const { dir, file } = createTempLoginDb([
    {
      signon_realm: "https://www.facebook.com/",
      username: "fb-user@example.com",
      password: "fb-secret-password",
      date_last_used: 13441093394257701n,
      times_used: 4n,
    },
  ]);
  try {
    const matches = querySavedLoginsForOrigin(file, "https://www.facebook.com/");
    assert.equal(matches.length, 1);
    assert.equal(matches[0].username, "fb-user@example.com");
    assert.equal(matches[0].password, "fb-secret-password");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("selectSavedAccount auto-picks on 2-step page hint or asks when ambiguous", () => {
  const matches = [
    { username: "personal@example.com", password: "p1" },
    { username: "work@example.com", password: "p2" },
  ];
  assert.equal(selectSavedAccount(matches, "").status, "multiple_accounts");
  const hinted = selectSavedAccount(matches, "", "Welcome\nwork@example.com\nEnter your password");
  assert.equal(hinted.status, "selected");
  assert.equal(hinted.match.username, "work@example.com");

  const explicit = selectSavedAccount(matches, "PERSONAL@EXAMPLE.COM");
  assert.equal(explicit.status, "selected");
  assert.equal(explicit.match.username, "personal@example.com");

  const missing = selectSavedAccount(matches, "nobody@example.com");
  assert.equal(missing.status, "username_not_found");
});

test("WsStreamParser handles masked, medium (>126B), and fragmented frames", () => {
  const received = [];
  const parser = new WsStreamParser((m) => received.push(m));
  const largeText = "x".repeat(400);
  const f1 = encodeWsFrame(largeText, 0x1, true);
  // Fragmented message: fin=0 opcode=1 ("hel") + fin=1 opcode=0 ("lo")
  const fragA = Buffer.from([0x01, 0x03, 0x68, 0x65, 0x6c]);
  const fragB = Buffer.from([0x80, 0x02, 0x6c, 0x6f]);
  parser.push(Buffer.concat([f1.subarray(0, 10)]));
  parser.push(Buffer.concat([f1.subarray(10), fragA, fragB]));
  assert.equal(received.length, 2);
  assert.equal(received[0].payload.toString("utf8"), largeText);
  assert.equal(received[1].payload.toString("utf8"), "hello");
});

test("describeToolCall and formatFillSavedLoginResult produce clean atomic messages", () => {
  assert.equal(describeToolCall("browser_navigate", { url: "https://www.github.com/login" }), "Opening github.com");
  assert.equal(describeToolCall("browser_fill_form", { fields: [{}, {}] }), "Filling form (2 fields)");
  assert.equal(describeToolCall("browser_click", { element: "Sign in button" }), "Clicking Sign in button");
  const res = formatFillSavedLoginResult({
    ok: true,
    filled: false,
    reason: "no_password_field",
    origin: "https://accounts.google.com",
    usernames: ["alex@example.com"],
  });
  assert.equal(res.isError, false);
  assert.match(res.text, /No visible password field/);
  assert.match(res.text, /alex@example\.com/);
});

test("end-to-end visual proxy + mcp-proxy: blind login, narration priority, and cursor injection", async () => {
  const secretPassword = "SuperSecretValue!98765";
  const { dir, file: loginDbFile } = createTempLoginDb([
    {
      signon_realm: "https://accounts.google.com/",
      username: "alex@example.com",
      password: secretPassword,
      date_last_used: 500,
    },
  ]);

  // Mock Chrome DevTools server
  const pageState = {
    origin: "https://accounts.google.com",
    hasPasswordField: false,
    insertedTexts: [],
    evaluated: [],
  };
  const mockChrome = http.createServer((req, res) => {
    const port = mockChrome.address().port;
    if (req.url === "/json/list") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify([
          {
            id: "PAGE1",
            type: "page",
            url: pageState.origin + "/signin",
            webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/page/PAGE1`,
          },
        ]),
      );
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/browser/B1` }));
  });

  const mockSockets = new Set();
  mockChrome.on("upgrade", (req, socket, head) => {
    mockSockets.add(socket);
    socket.on("close", () => mockSockets.delete(socket));
    const accept = crypto.createHash("sha1").update(req.headers["sec-websocket-key"] + WS_GUID).digest("base64");
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    const parser = new WsStreamParser(({ opcode, payload }) => {
      if (opcode !== 0x1) return;
      const msg = JSON.parse(payload.toString("utf8"));
      let result = {};
      if (msg.method === "Runtime.evaluate") {
        const expr = msg.params?.expression || "";
        pageState.evaluated.push(expr);
        if (expr.includes("hasPasswordField")) {
          result = {
            result: {
              value: {
                origin: pageState.origin,
                href: pageState.origin + "/signin",
                hasPasswordField: pageState.hasPasswordField,
                pwRect: pageState.hasPasswordField ? { x: 400, y: 300 } : null,
                userInputEmpty: false,
                pageHintText: "alex@example.com",
              },
            },
          };
        } else if (expr.includes("hadValue")) {
          result = {
            result: {
              value: pageState.hasPasswordField ? { ok: true, origin: pageState.origin, hadValue: false, x: 400, y: 300 } : { ok: false },
            },
          };
        } else if (expr.includes("document.activeElement")) {
          result = { result: { value: pageState.insertedTexts.includes(secretPassword) } };
        }
      } else if (msg.method === "Input.insertText") {
        pageState.insertedTexts.push(msg.params?.text);
      }
      socket.write(encodeWsFrame(JSON.stringify({ id: msg.id, result }), 0x1, false));
    });
    socket.on("data", (c) => parser.push(c));
    if (head && head.length > 0) parser.push(head);
  });

  await new Promise((r) => mockChrome.listen(0, "127.0.0.1", r));
  const chromePort = mockChrome.address().port;

  const visual = await startVisualProxy({
    upstreamPort: chromePort,
    listenPort: 0,
    controlPort: 0,
    loginDataPath: loginDbFile,
    glideDelayMs: 10,
  });

  // Mock Playwright MCP child script (echoes tools/list and tools/call)
  const fakePlaywright = path.join(dir, "fake-pw.mjs");
  fs.writeFileSync(
    fakePlaywright,
    `
    let buf = "";
    process.stdin.setEncoding("utf8");
    process.stdin.on("data", (c) => {
      buf += c;
      let i;
      while ((i = buf.indexOf("\\n")) !== -1) {
        const line = buf.slice(0, i).trim();
        buf = buf.slice(i + 1);
        if (!line) continue;
        const msg = JSON.parse(line);
        if (msg.method === "tools/list") {
          process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { tools: [{ name: "browser_click" }] } }) + "\\n");
        } else if (msg.params?.name === "browser_tabs") {
          fetch("http://127.0.0.1:" + process.argv[2] + "/json/list").then((r) => r.json()).then(([page]) => {
            const text = "- 0: (current) [Sign in](" + page.url + ")";
            process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text }] } }) + "\\n");
          });
        } else {
          process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text: "pw-ok:" + msg.params?.name }] } }) + "\\n");
        }
      }
    });
    `,
  );

  const clientIn = new PassThrough();
  const clientOut = new PassThrough();
  const responses = [];
  const waiters = new Map();
  let outBuf = "";
  clientOut.setEncoding("utf8");
  clientOut.on("data", (c) => {
    outBuf += c;
    let i;
    while ((i = outBuf.indexOf("\n")) !== -1) {
      const line = outBuf.slice(0, i).trim();
      outBuf = outBuf.slice(i + 1);
      if (!line) continue;
      const obj = JSON.parse(line);
      responses.push(obj);
      const w = waiters.get(obj.id);
      if (w) {
        waiters.delete(obj.id);
        w(obj);
      }
    }
  });

  const child = startMcpProxy({
    command: process.execPath,
    args: [fakePlaywright, String(chromePort)],
    controlPort: visual.controlPort,
    stdin: clientIn,
    stdout: clientOut,
  });

  const rpc = (id, method, params) =>
    new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error(`RPC timeout for ${id} (${method})`)), 2000);
      waiters.set(id, (msg) => {
        clearTimeout(t);
        resolve(msg);
      });
      clientIn.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });

  try {
    // 1. tools/list injects browser_fill_saved_login & browser_narrate
    const listRes = await rpc(1, "tools/list", {});
    const names = listRes.result.tools.map((t) => t.name);
    assert.ok(names.includes("browser_click"));
    assert.ok(names.includes("browser_fill_saved_login"));
    assert.ok(names.includes("browser_narrate"));

    // 2. browser_narrate updates overlay
    const narrateRes = await rpc(2, "tools/call", {
      name: "browser_narrate",
      arguments: { status: "Signing into Google Cloud Console" },
    });
    assert.match(narrateRes.result.content[0].text, /Signing into Google Cloud Console/);
    assert.ok(pageState.evaluated.some((e) => e.includes("Signing into Google Cloud Console")));

    // 3. browser_fill_saved_login refuses when no password input is visible (step 1 of 2-step login)
    const step1 = await rpc(3, "tools/call", { name: "browser_fill_saved_login", arguments: {} });
    const step1Text = step1.result.content[0].text;
    assert.match(step1Text, /No visible password field/);
    assert.match(step1Text, /alex@example\.com/);
    assert.ok(!step1Text.includes(secretPassword), "password must NEVER appear in MCP output");
    assert.equal(pageState.insertedTexts.length, 0);

    // 4. browser_fill_saved_login fills when password field is visible on exact origin, never leaking plaintext
    pageState.hasPasswordField = true;
    const step2 = await rpc(4, "tools/call", { name: "browser_fill_saved_login", arguments: {} });
    const step2Text = step2.result.content[0].text;
    assert.match(step2Text, /Filled the saved password for alex@example\.com/);
    assert.ok(!step2Text.includes(secretPassword), "password must NEVER appear in MCP output");
    assert.deepEqual(pageState.insertedTexts, [secretPassword]);

    // 5. Cross-origin page gets refused
    pageState.origin = "https://phishing.example.net";
    pageState.insertedTexts.length = 0;
    const cross = await rpc(5, "tools/call", { name: "browser_fill_saved_login", arguments: {} });
    assert.match(cross.result.content[0].text, /No saved login found/);
    assert.equal(pageState.insertedTexts.length, 0);

    // 6. CDP HTTP proxy rewrites webSocketDebuggerUrl to proxy port
    const listJson = await new Promise((resolve, reject) => {
      http.get(`http://127.0.0.1:${visual.cdpPort}/json/list`, (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => resolve(JSON.parse(Buffer.concat(chunks).toString("utf8"))));
      }).on("error", reject);
    });
    assert.ok(listJson[0].webSocketDebuggerUrl.includes(`127.0.0.1:${visual.cdpPort}/devtools/page/PAGE1`));
  } finally {
    clientIn.end();
    child.kill("SIGTERM");
    for (const s of mockSockets) s.destroy();
    await visual.close();
    mockChrome.closeAllConnections?.();
    await new Promise((r) => mockChrome.close(r));
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("resolveActivePageTarget picks currently active tab (tab 0) over last tab (tab 5)", async () => {
  const pages = [
    { id: "TAB0", type: "page", url: "https://www.npmjs.com/login", webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/TAB0" },
    { id: "TAB1", type: "page", url: "https://example.com/1", webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/TAB1" },
    { id: "TAB2", type: "page", url: "https://example.com/2", webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/TAB2" },
    { id: "TAB3", type: "page", url: "https://example.com/3", webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/TAB3" },
    { id: "TAB4", type: "page", url: "https://example.com/4", webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/TAB4" },
    { id: "TAB5", type: "page", url: "https://blog.aftermarket.pl/post", webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/TAB5" },
  ];

  // Even when a stale hint points to TAB5, the visible/focused active tab (TAB0) wins.
  const active = await resolveActivePageTarget(pages, {
    targetIdHint: "TAB5",
    probeVisibility: async (page) => ({
      visible: page.id === "TAB0",
      focused: page.id === "TAB0",
    }),
  });
  assert.equal(active.id, "TAB0");
  assert.equal(new URL(active.url).origin, "https://www.npmjs.com");

  // Explicit tab index overrides visibility probe.
  const explicit = await resolveActivePageTarget(pages, {
    tabIndex: 5,
    probeVisibility: async (page) => ({
      visible: page.id === "TAB0",
      focused: page.id === "TAB0",
    }),
  });
  assert.equal(explicit.id, "TAB5");

  // Out-of-range explicit tab index throws a clear error.
  await assert.rejects(
    () => resolveActivePageTarget(pages, { tabIndex: 9 }),
    /Tab index 9 is out of range/,
  );

  // When visibility probing is unavailable, falls back to explicit hint, then first http(s) tab.
  const hinted = await resolveActivePageTarget(pages, {
    targetIdHint: "TAB0",
    probeVisibility: async () => null,
  });
  assert.equal(hinted.id, "TAB0");
});
