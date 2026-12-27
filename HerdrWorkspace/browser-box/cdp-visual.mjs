#!/usr/bin/env node
// Local CDP visual & blind-login proxy inside the Browser Box container.
//
// 1. Proxies Chrome DevTools HTTP + WebSocket from CDP_LISTEN_PORT (127.0.0.1:9223) to Chrome's
//    CDP_UPSTREAM_PORT (127.0.0.1:9222), injecting a pointer-events:none, aria-hidden="true",
//    closed-ShadowRoot overlay into every page for:
//      - Visible SVG bot cursor with smooth glide before clicks
//      - Expanding click ripple rings on bot clicks
//      - Atomic narration pill in the bottom-left corner
// 2. Exposes an internal loopback-only control API on CONTROL_PORT (127.0.0.1:9224) used by
//    mcp-proxy.mjs:
//      - POST /narrate          { status, explicit }
//      - POST /fill-saved-login { username? }
//
// Security: Chrome runs with `--proxy-server=http://door:3128 --proxy-bypass-list='<-loopback>'`,
// so web pages cannot reach loopback ports 9222/9223/9224. `fill-saved-login` decrypts Chrome's
// `--password-store=basic` v10 entry strictly inside this process, locks to the active page's
// exact `window.location.origin` and a visible `<input type="password">`, types it via CDP
// `Input.insertText`, and never returns or logs the plaintext password.

import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import {
  buildUploadInterceptorScript,
  executeCdpFileUpload,
  resolveBoxFilePaths,
} from "./file-upload.mjs";

export { buildUploadInterceptorScript };

import { cleanFile, DATA_TOOLS, ProtectedValues, savedFiles, WorldGuard } from "./protected-fields.mjs";

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const V10_KEY = crypto.pbkdf2Sync("peanuts", "saltysalt", 1, 16, "sha1");
const V10_IV = Buffer.alloc(16, " ");

// ---------------------------------------------------------------------------
// Saved-login decryption & exact-origin lookup (exported for unit tests)
// ---------------------------------------------------------------------------

export function decryptChromeBasicPassword(buf) {
  if (!buf || buf.length === 0) return "";
  const raw = Buffer.isBuffer(buf) ? buf : Buffer.from(buf);
  if (raw.length >= 3 && raw[0] === 0x76 && raw[1] === 0x31 && raw[2] === 0x30) {
    // "v10" prefix -> AES-128-CBC with PBKDF2("peanuts", "saltysalt", 1, 16, "sha1") and 16-space IV.
    const decipher = crypto.createDecipheriv("aes-128-cbc", V10_KEY, V10_IV);
    return Buffer.concat([decipher.update(raw.subarray(3)), decipher.final()]).toString("utf8");
  }
  return raw.toString("utf8");
}

export function originOf(urlString) {
  if (typeof urlString !== "string" || !urlString) return null;
  try {
    const parsed = new URL(urlString);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.origin;
  } catch {
    return null;
  }
}

/**
 * Copies Login Data (plus -wal/-shm if present) to a private temp dir so Chrome's write lock
 * never causes SQLITE_BUSY, reads matching entries for `pageOrigin`, and removes the temp dir.
 * Returns [{ username, password, lastUsed, timesUsed }]. Callers must NEVER log/return password.
 */
export function querySavedLoginsForOrigin(loginDataPath, pageOrigin) {
  const targetOrigin = originOf(pageOrigin);
  if (!targetOrigin) return [];
  if (!fs.existsSync(loginDataPath)) return [];

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-login-"));
  const tmpDb = path.join(tmpDir, "Login Data");
  try {
    fs.copyFileSync(loginDataPath, tmpDb);
    for (const suffix of ["-wal", "-shm"]) {
      const src = loginDataPath + suffix;
      if (fs.existsSync(src)) {
        try {
          fs.copyFileSync(src, tmpDb + suffix);
        } catch {
          // Ignore racing WAL/SHM disappearance.
        }
      }
    }
    const db = new DatabaseSync(tmpDb, { readOnly: true, readBigInts: true });
    try {
      const rows = db
        .prepare(
          `SELECT origin_url, action_url, signon_realm, username_value, password_value,
                  COALESCE(date_last_used, 0) AS date_last_used,
                  COALESCE(times_used, 0) AS times_used
             FROM logins
            WHERE blacklisted_by_user = 0 AND length(password_value) > 0
            ORDER BY date_last_used DESC, times_used DESC, id DESC`,
        )
        .all();

      const byUser = new Map();
      for (const row of rows) {
        const matchesOrigin =
          originOf(row.signon_realm) === targetOrigin ||
          originOf(row.origin_url) === targetOrigin ||
          originOf(row.action_url) === targetOrigin;
        if (!matchesOrigin) continue;

        let password = "";
        try {
          password = decryptChromeBasicPassword(row.password_value);
        } catch {
          continue;
        }
        if (!password) continue;

        const username = typeof row.username_value === "string" ? row.username_value : "";
        const key = username.toLowerCase();
        if (!byUser.has(key)) {
          byUser.set(key, {
            username,
            password,
            lastUsed: Number(row.date_last_used || 0),
            timesUsed: Number(row.times_used || 0),
          });
        }
      }
      return [...byUser.values()];
    } finally {
      db.close();
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

export function selectSavedAccount(matches, requestedUsername, pageHintText = "") {
  if (!matches || matches.length === 0) {
    return { status: "no_saved_login", usernames: [] };
  }
  const usernames = matches.map((m) => m.username).filter(Boolean);
  if (typeof requestedUsername === "string" && requestedUsername.trim() !== "") {
    const wanted = requestedUsername.trim().toLowerCase();
    const found = matches.find((m) => m.username.toLowerCase() === wanted);
    if (!found) {
      return { status: "username_not_found", usernames };
    }
    return { status: "selected", match: found, usernames };
  }
  if (matches.length === 1) {
    return { status: "selected", match: matches[0], usernames };
  }
  // On 2-step login screens (e.g. Google/Microsoft password step), the chosen email is shown on page.
  if (typeof pageHintText === "string" && pageHintText.length > 0) {
    const hay = pageHintText.toLowerCase();
    const hinted = matches.filter((m) => m.username && hay.includes(m.username.toLowerCase()));
    if (hinted.length === 1) {
      return { status: "selected", match: hinted[0], usernames };
    }
  }
  return { status: "multiple_accounts", usernames };
}

// ---------------------------------------------------------------------------
// Minimal RFC 6455 WebSocket frame codec (handles fragmented + large frames)
// ---------------------------------------------------------------------------

export function encodeWsFrame(payload, opcode = 0x1, mask = false) {
  const data = Buffer.isBuffer(payload) ? payload : Buffer.from(payload, "utf8");
  const len = data.length;
  let headerLen = 2;
  if (len >= 126 && len < 65536) headerLen += 2;
  else if (len >= 65536) headerLen += 8;
  if (mask) headerLen += 4;

  const out = Buffer.allocUnsafe(headerLen + len);
  out[0] = 0x80 | (opcode & 0x0f);
  const maskBit = mask ? 0x80 : 0x00;
  let offset = 2;
  if (len < 126) {
    out[1] = maskBit | len;
  } else if (len < 65536) {
    out[1] = maskBit | 126;
    out.writeUInt16BE(len, 2);
    offset = 4;
  } else {
    out[1] = maskBit | 127;
    out.writeBigUInt64BE(BigInt(len), 2);
    offset = 10;
  }

  if (mask) {
    const key = crypto.randomBytes(4);
    key.copy(out, offset);
    offset += 4;
    for (let i = 0; i < len; i++) {
      out[offset + i] = data[i] ^ key[i & 3];
    }
  } else {
    data.copy(out, offset);
  }
  return out;
}

export class WsStreamParser {
  constructor(onMessage) {
    this.onMessage = onMessage;
    this.chunks = [];
    this.total = 0;
    this.fragOpcode = null;
    this.fragParts = [];
  }

  push(chunk) {
    if (!chunk || chunk.length === 0) return;
    this.chunks.push(chunk);
    this.total += chunk.length;
    this._drain();
  }

  _peek(n) {
    if (this.chunks.length === 1) return this.chunks[0];
    const buf = Buffer.concat(this.chunks, this.total);
    this.chunks = [buf];
    return buf;
  }

  _consume(n) {
    const buf = this._peek(n);
    const rest = buf.subarray(n);
    this.chunks = rest.length > 0 ? [rest] : [];
    this.total = rest.length;
  }

  _drain() {
    while (this.total >= 2) {
      const buf = this._peek(this.total);
      const b0 = buf[0];
      const b1 = buf[1];
      const fin = (b0 & 0x80) !== 0;
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let payloadLen = b1 & 0x7f;
      let pos = 2;

      if (payloadLen === 126) {
        if (this.total < 4) return;
        payloadLen = buf.readUInt16BE(2);
        pos = 4;
      } else if (payloadLen === 127) {
        if (this.total < 10) return;
        const bigLen = buf.readBigUInt64BE(2);
        if (bigLen > BigInt(64 * 1024 * 1024)) {
          this.onMessage({ opcode: 0x8, payload: Buffer.alloc(0), error: "frame too large" });
          return;
        }
        payloadLen = Number(bigLen);
        pos = 10;
      }

      const maskLen = masked ? 4 : 0;
      const frameSize = pos + maskLen + payloadLen;
      if (this.total < frameSize) return;

      let payload;
      if (masked) {
        const maskKey = buf.subarray(pos, pos + 4);
        payload = Buffer.allocUnsafe(payloadLen);
        const start = pos + 4;
        for (let i = 0; i < payloadLen; i++) {
          payload[i] = buf[start + i] ^ maskKey[i & 3];
        }
      } else {
        payload = Buffer.from(buf.subarray(pos, pos + payloadLen));
      }
      this._consume(frameSize);

      // Control frames (close, ping, pong) can interleave fragmented data frames.
      if (opcode >= 0x8) {
        this.onMessage({ opcode, payload });
        continue;
      }

      if (opcode !== 0x0) {
        if (fin) {
          this.onMessage({ opcode, payload });
        } else {
          this.fragOpcode = opcode;
          this.fragParts = [payload];
        }
      } else if (this.fragOpcode !== null) {
        this.fragParts.push(payload);
        if (fin) {
          const full = Buffer.concat(this.fragParts);
          const op = this.fragOpcode;
          this.fragOpcode = null;
          this.fragParts = [];
          this.onMessage({ opcode: op, payload: full });
        }
      }
    }
  }
}

// ---------------------------------------------------------------------------
// In-page visual overlay script (closed ShadowRoot, aria-hidden, pointer-events:none)
// ---------------------------------------------------------------------------

export function buildOverlayBootstrapScript(initialState = {}) {
  const initJson = JSON.stringify({
    x: typeof initialState.x === "number" ? initialState.x : -100,
    y: typeof initialState.y === "number" ? initialState.y : -100,
    status: typeof initialState.status === "string" ? initialState.status : "",
    statusUntil: typeof initialState.statusUntil === "number" ? initialState.statusUntil : 0,
  });

  return `(() => {
    if (window.__swarmhubVisual) return;
    const INIT = ${initJson};
    const STYLE = \`
      :host { all: initial; }
      .root {
        position: fixed;
        inset: 0;
        z-index: 2147483647;
        pointer-events: none;
        overflow: hidden;
        user-select: none;
      }
      .cursor {
        position: fixed;
        top: 0;
        left: 0;
        width: 24px;
        height: 24px;
        margin: -2px 0 0 -2px;
        opacity: 0;
        will-change: transform, opacity;
        transition: opacity 220ms ease;
        filter: drop-shadow(0 2px 5px rgba(15, 23, 42, 0.45));
      }
      .cursor.visible { opacity: 1; }
      .cursor.idle { opacity: 0.35; }
      .cursor.pressing svg { transform: scale(0.86); }
      .cursor svg { display: block; width: 24px; height: 24px; transition: transform 90ms ease; }
      .ripple {
        position: fixed;
        top: 0;
        left: 0;
        width: 14px;
        height: 14px;
        margin: -7px 0 0 -7px;
        border-radius: 9999px;
        border: 2.5px solid #38bdf8;
        background: rgba(56, 189, 248, 0.22);
        box-shadow: 0 0 0 1px rgba(37, 99, 235, 0.35);
        opacity: 0.95;
        will-change: transform, opacity;
        animation: swarm-ripple 480ms cubic-bezier(0.16, 1, 0.3, 1) forwards;
      }
      .ripple.right {
        border-color: #f59e0b;
        background: rgba(245, 158, 11, 0.22);
      }
      @keyframes swarm-ripple {
        0%   { transform: translate3d(var(--x), var(--y), 0) scale(0.6); opacity: 0.98; }
        100% { transform: translate3d(var(--x), var(--y), 0) scale(3.4); opacity: 0; }
      }
      .pill {
        position: fixed;
        left: 14px;
        bottom: 14px;
        max-width: min(520px, calc(100vw - 28px));
        display: inline-flex;
        align-items: center;
        gap: 9px;
        padding: 7px 14px 7px 11px;
        border-radius: 9999px;
        background: rgba(15, 23, 42, 0.88);
        color: #f8fafc;
        border: 1px solid rgba(255, 255, 255, 0.14);
        box-shadow: 0 8px 24px rgba(0, 0, 0, 0.34);
        backdrop-filter: blur(8px);
        -webkit-backdrop-filter: blur(8px);
        font: 500 13px/1.3 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
        letter-spacing: -0.01em;
        opacity: 0;
        transform: translateY(6px);
        transition: opacity 200ms ease, transform 200ms ease;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
      }
      .pill.shown { opacity: 1; transform: translateY(0); }
      .pill.dim { opacity: 0.22; }
      .dot {
        flex: none;
        width: 8px;
        height: 8px;
        border-radius: 9999px;
        background: #38bdf8;
        box-shadow: 0 0 8px rgba(56, 189, 248, 0.85);
        animation: swarm-pulse 1.6s ease-in-out infinite;
      }
      .text {
        overflow: hidden;
        text-overflow: ellipsis;
      }
      @keyframes swarm-pulse {
        0%, 100% { opacity: 1; transform: scale(1); }
        50% { opacity: 0.5; transform: scale(0.82); }
      }
    \`;

    let host = null;
    let root = null;
    let cursorEl = null;
    let pillEl = null;
    let pillTextEl = null;
    let curX = INIT.x;
    let curY = INIT.y;
    let animId = 0;
    let idleTimer = 0;
    let pillTimer = 0;

    function ensureMounted() {
      const parent = document.documentElement || document.body;
      if (!parent) return false;
      if (host && host.isConnected) return true;
      host = document.createElement("div");
      host.setAttribute("data-swarmhub-overlay", "1");
      host.setAttribute("aria-hidden", "true");
      host.setAttribute("role", "presentation");
      try { host.inert = true; } catch {}
      host.style.cssText = "position:fixed;inset:0;z-index:2147483647;pointer-events:none;";
      const shadow = host.attachShadow({ mode: "closed" });
      const style = document.createElement("style");
      style.textContent = STYLE;
      root = document.createElement("div");
      root.className = "root";

      cursorEl = document.createElement("div");
      cursorEl.className = "cursor";
      cursorEl.innerHTML = '<svg viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg"><path d="M4.5 2.5L19.5 11.2L12.6 13.1L9.7 19.8L4.5 2.5Z" fill="#2563EB" stroke="#FFFFFF" stroke-width="1.8" stroke-linejoin="round"/></svg>';

      pillEl = document.createElement("div");
      pillEl.className = "pill";
      const dot = document.createElement("span");
      dot.className = "dot";
      pillTextEl = document.createElement("span");
      pillTextEl.className = "text";
      pillEl.append(dot, pillTextEl);

      root.append(cursorEl, pillEl);
      shadow.append(style, root);
      parent.appendChild(host);

      if (curX >= 0 && curY >= 0) {
        cursorEl.style.transform = \`translate3d(\${curX}px, \${curY}px, 0)\`;
        cursorEl.classList.add("visible", "idle");
      }
      if (INIT.status && (!INIT.statusUntil || Date.now() < INIT.statusUntil)) {
        setStatus(INIT.status, INIT.statusUntil ? Math.max(1500, INIT.statusUntil - Date.now()) : 25000);
      }
      return true;
    }

    function bumpIdle() {
      if (!cursorEl) return;
      cursorEl.classList.add("visible");
      cursorEl.classList.remove("idle");
      clearTimeout(idleTimer);
      idleTimer = setTimeout(() => {
        if (cursorEl) cursorEl.classList.add("idle");
      }, 8000);
    }

    function moveImmediate(x, y) {
      if (!ensureMounted()) return;
      if (animId) { cancelAnimationFrame(animId); animId = 0; }
      curX = x;
      curY = y;
      cursorEl.style.transform = \`translate3d(\${x}px, \${y}px, 0)\`;
      bumpIdle();
    }

    function glideTo(x, y, durationMs = 150) {
      if (!ensureMounted()) return;
      if (animId) { cancelAnimationFrame(animId); animId = 0; }
      const startX = curX >= 0 ? curX : Math.max(24, x - 90);
      const startY = curY >= 0 ? curY : Math.max(24, y - 60);
      const dx = x - startX;
      const dy = y - startY;
      if (durationMs <= 16 || Math.hypot(dx, dy) < 6) {
        moveImmediate(x, y);
        return;
      }
      bumpIdle();
      const t0 = performance.now();
      const step = (now) => {
        const p = Math.min(1, (now - t0) / durationMs);
        const ease = 1 - Math.pow(1 - p, 3);
        curX = startX + dx * ease;
        curY = startY + dy * ease;
        if (cursorEl) cursorEl.style.transform = \`translate3d(\${curX.toFixed(1)}px, \${curY.toFixed(1)}px, 0)\`;
        if (p < 1) {
          animId = requestAnimationFrame(step);
        } else {
          animId = 0;
          curX = x;
          curY = y;
        }
      };
      animId = requestAnimationFrame(step);
    }

    function clickAt(x, y, button = "left") {
      if (!ensureMounted()) return;
      moveImmediate(x, y);
      cursorEl.classList.add("pressing");
      setTimeout(() => cursorEl && cursorEl.classList.remove("pressing"), 140);
      const ring = document.createElement("div");
      ring.className = button === "right" ? "ripple right" : "ripple";
      ring.style.setProperty("--x", \`\${x}px\`);
      ring.style.setProperty("--y", \`\${y}px\`);
      root.appendChild(ring);
      setTimeout(() => ring.remove(), 520);
    }

    function setStatus(text, ttlMs = 25000) {
      INIT.status = text || "";
      INIT.statusUntil = text ? Date.now() + ttlMs : 0;
      if (!ensureMounted()) return;
      clearTimeout(pillTimer);
      if (!text) {
        pillEl.classList.remove("shown");
        return;
      }
      pillTextEl.textContent = text;
      pillEl.classList.add("shown");
      pillTimer = setTimeout(() => {
        if (pillEl) pillEl.classList.remove("shown");
      }, ttlMs);
    }

    // Dim pill slightly if a human hovers directly over the bottom-left corner while taking over.
    window.addEventListener("pointermove", (e) => {
      if (!pillEl || !e.isTrusted) return;
      const near = e.clientX < 540 && e.clientY > window.innerHeight - 68;
      pillEl.classList.toggle("dim", near);
    }, { passive: true });

    if (document.documentElement) {
      ensureMounted();
    } else {
      document.addEventListener("DOMContentLoaded", ensureMounted, { once: true });
    }

    window.__swarmhubVisual = { move: moveImmediate, glide: glideTo, click: clickAt, setStatus };
  })();`;
}

// ---------------------------------------------------------------------------
// Direct short-lived CDP client for control operations (narrate / fill-saved-login)
// ---------------------------------------------------------------------------

function httpRequestJson(port, urlPath, method = "GET") {
  return new Promise((resolve, reject) => {
    const req = http.request(
      { host: "127.0.0.1", port, path: urlPath, method, headers: { Host: `127.0.0.1:${port}` } },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          const text = Buffer.concat(chunks).toString("utf8");
          if (res.statusCode && res.statusCode >= 400) {
            return reject(new Error(`HTTP ${res.statusCode}: ${text.slice(0, 200)}`));
          }
          try {
            resolve(JSON.parse(text));
          } catch (e) {
            reject(e);
          }
        });
      },
    );
    req.on("error", reject);
    req.setTimeout(5000, () => req.destroy(new Error("CDP HTTP timeout")));
    req.end();
  });
}

function connectRawWs(host, port, urlPath) {
  return new Promise((resolve, reject) => {
    const key = crypto.randomBytes(16).toString("base64");
    const socket = net.connect({ host, port }, () => {
      const req = [
        `GET ${urlPath} HTTP/1.1`,
        `Host: ${host}:${port}`,
        "Upgrade: websocket",
        "Connection: Upgrade",
        `Sec-WebSocket-Key: ${key}`,
        "Sec-WebSocket-Version: 13",
        "",
        "",
      ].join("\r\n");
      socket.write(req);
    });

    let headerBuf = Buffer.alloc(0);
    const onData = (chunk) => {
      headerBuf = Buffer.concat([headerBuf, chunk]);
      const idx = headerBuf.indexOf("\r\n\r\n");
      if (idx === -1) return;
      socket.off("data", onData);
      const head = headerBuf.subarray(0, idx).toString("utf8");
      const firstLine = head.split("\r\n")[0] || "";
      if (!firstLine.includes(" 101 ")) {
        socket.destroy();
        return reject(new Error(`WebSocket upgrade failed: ${firstLine}`));
      }
      const leftover = headerBuf.subarray(idx + 4);
      resolve({ socket, leftover });
    };
    socket.on("data", onData);
    socket.on("error", reject);
  });
}

class SimpleCdpClient {
  constructor(socket, leftover) {
    this.socket = socket;
    this.nextId = 1;
    this.pending = new Map();
    this.parser = new WsStreamParser(({ opcode, payload }) => {
      if (opcode === 0x9) {
        this.socket.write(encodeWsFrame(payload, 0xa, true));
        return;
      }
      if (opcode === 0x8) {
        this.close();
        return;
      }
      if (opcode !== 0x1) return;
      let msg;
      try {
        msg = JSON.parse(payload.toString("utf8"));
      } catch {
        return;
      }
      if (msg && typeof msg.id === "number" && this.pending.has(msg.id)) {
        const { resolve, reject, timer } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        clearTimeout(timer);
        if (msg.error) reject(new Error(msg.error.message || "CDP error"));
        else resolve(msg.result || {});
      }
    });
    socket.on("data", (chunk) => this.parser.push(chunk));
    socket.on("close", () => {
      for (const { reject, timer } of this.pending.values()) {
        clearTimeout(timer);
        reject(new Error("CDP closed"));
      }
      this.pending.clear();
    });
    if (leftover && leftover.length > 0) this.parser.push(leftover);
  }

  send(method, params = {}, timeoutMs = 8000) {
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP timeout: ${method}`));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      const body = JSON.stringify({ id, method, params });
      this.socket.write(encodeWsFrame(body, 0x1, true));
    });
  }

  close() {
    try {
      this.socket.destroy();
    } catch {}
  }
}

// Only real foreground user-facing actions should switch Chrome's active tab.
// Read-only/background JS evaluations (`Runtime.evaluate`, `Runtime.callFunctionOn`) are
// intentionally excluded: Playwright MCP's `headerSnapshot()` evaluates `document.title`
// across EVERY open tab after every tool call, which would otherwise yank Chrome back to
// Tab 0 immediately after every Operator action on Tab 2+.
export const FOREGROUND_ACTION_METHODS = new Set([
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
]);

/** How Playwright reads a tab's title: for every open tab, after every tool call, and with no time limit. */
const TITLE_READ = "() => document.title";
const NOT_RESPONDING = "(not responding)";

export function isTitleRead(msg) {
  return (
    msg?.method === "Runtime.callFunctionOn" &&
    Array.isArray(msg.params?.arguments) &&
    msg.params.arguments.some((arg) => arg?.value === TITLE_READ)
  );
}

function isInternalPageUrl(url) {
  if (typeof url !== "string") return false;
  const lower = url.trim().toLowerCase();
  return (
    lower.startsWith("devtools://") ||
    lower.startsWith("chrome-extension://") ||
    lower.startsWith("chrome-untrusted://")
  );
}

async function activateTargetViaBrowserCdp(upstreamPort, targetId) {
  if (!targetId) return;
  let browserClient = null;
  try {
    const version = await httpRequestJson(upstreamPort, "/json/version");
    if (!version || typeof version.webSocketDebuggerUrl !== "string") return;
    const parsed = new URL(version.webSocketDebuggerUrl);
    const { socket, leftover } = await connectRawWs(
      parsed.hostname,
      Number(parsed.port || upstreamPort),
      parsed.pathname + parsed.search,
    );
    browserClient = new SimpleCdpClient(socket, leftover);
    await browserClient.send("Target.activateTarget", { targetId }, 1500);
  } catch {
    // Best-effort activation; Page.bringToFront is also sent on the page client.
  } finally {
    browserClient?.close();
  }
}

const PROBE_VISIBILITY_EXPR =
  "({ visible: document.visibilityState === 'visible', focused: typeof document.hasFocus === 'function' ? document.hasFocus() : false })";

async function probePageVisibility(upstreamPort, page) {
  let client = null;
  try {
    const parsed = new URL(page.webSocketDebuggerUrl);
    const { socket, leftover } = await connectRawWs(
      parsed.hostname,
      Number(parsed.port || upstreamPort),
      parsed.pathname + parsed.search,
    );
    client = new SimpleCdpClient(socket, leftover);
    const res = await client.send(
      "Runtime.evaluate",
      { expression: PROBE_VISIBILITY_EXPR, returnByValue: true },
      1500,
    );
    const val = res?.result?.value;
    if (val && typeof val === "object") {
      return { visible: Boolean(val.visible), focused: Boolean(val.focused) };
    }
    return null;
  } catch {
    return null;
  } finally {
    client?.close();
  }
}

export async function resolveActivePageTarget(
  pages,
  { targetIdHint = null, tabIndex = null, probeVisibility = null } = {},
) {
  if (!Array.isArray(pages) || pages.length === 0) {
    throw new Error("No open browser tab found.");
  }
  if (tabIndex !== null && tabIndex !== undefined) {
    if (typeof tabIndex !== "number" || !Number.isInteger(tabIndex) || tabIndex < 0) {
      throw new Error("Tab index must be a non-negative integer.");
    }
    if (tabIndex >= pages.length) {
      throw new Error(
        `Tab index ${tabIndex} is out of range (${pages.length} open ${pages.length === 1 ? "tab" : "tabs"}).`,
      );
    }
    return pages[tabIndex];
  }
  if (pages.length === 1) {
    return pages[0];
  }
  if (typeof probeVisibility === "function") {
    const probes = await Promise.all(
      pages.map(async (page) => ({ page, state: await probeVisibility(page) })),
    );
    const visible = probes.filter((entry) => entry.state && entry.state.visible);
    if (visible.length > 0) {
      const focused = visible.filter((entry) => entry.state.focused);
      const pool = focused.length > 0 ? focused : visible;
      if (targetIdHint) {
        const hinted = pool.find((entry) => entry.page.id === targetIdHint);
        if (hinted) return hinted.page;
      }
      return (pool.find((entry) => originOf(entry.page.url) !== null) || pool[0]).page;
    }
  }
  if (targetIdHint) {
    const hinted = pages.find((p) => p.id === targetIdHint);
    if (hinted) return hinted;
  }
  return pages.find((p) => originOf(p.url) !== null) || pages[0];
}

/**
 * The target of a tab as Playwright lists it. Chrome's own list has another order, and with Playwright
 * attached every tab says it is visible and focused, so neither can tell which tab is meant.
 */
export function targetOfTab(pages, tab, orders) {
  for (const order of orders) {
    const page = pages.find((p) => p.id === order[tab.index]);
    if (page && page.url === tab.url) return page;
  }
  const same = pages.filter((p) => p.url === tab.url);
  if (same.length === 1) return same[0];
  throw new Error(`Could not tell which open tab is tab ${tab.index}. Select the tab with browser_tabs and try again.`);
}

async function withPageCdp(upstreamPort, targetIdHint, fn, { tabIndex = null, pick = null } = {}) {
  const targets = await httpRequestJson(upstreamPort, "/json/list");
  const pages = Array.isArray(targets)
    ? targets.filter((t) => t && t.type === "page" && t.webSocketDebuggerUrl)
    : [];
  const target = pick
    ? pick(pages)
    : await resolveActivePageTarget(pages, {
        targetIdHint,
        tabIndex,
        probeVisibility: (page) => probePageVisibility(upstreamPort, page),
      });
  const parsed = new URL(target.webSocketDebuggerUrl);
  const { socket, leftover } = await connectRawWs(
    parsed.hostname,
    Number(parsed.port || upstreamPort),
    parsed.pathname + parsed.search,
  );
  const client = new SimpleCdpClient(socket, leftover);
  try {
    return await fn(client, target);
  } finally {
    client.close();
  }
}

// ---------------------------------------------------------------------------
// Blind saved-login DOM inspection + fill helper
// ---------------------------------------------------------------------------

const INSPECT_LOGIN_DOM_EXPR = `(() => {
  function isVisible(el) {
    if (!el || el.disabled || el.readOnly) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || parseFloat(style.opacity || "1") === 0) {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 4 && rect.height > 4;
  }
  function collectInputs(root, out) {
    if (!root) return;
    const all = root.querySelectorAll ? root.querySelectorAll("*") : [];
    for (const el of all) {
      if (el.tagName === "INPUT") out.push(el);
      if (el.shadowRoot) collectInputs(el.shadowRoot, out);
    }
  }
  const inputs = [];
  collectInputs(document, inputs);
  const pwInputs = inputs.filter((el) => (el.type || "").toLowerCase() === "password" && isVisible(el));
  const pw = pwInputs[0] || null;
  let pwRect = null;
  if (pw) {
    const r = pw.getBoundingClientRect();
    pwRect = { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) };
  }
  let userInputEmpty = false;
  let userInputValue = "";
  if (pw) {
    const scope = pw.form || document;
    const scopeInputs = [];
    collectInputs(scope, scopeInputs);
    const candidates = scopeInputs.filter((el) => {
      if (el === pw || !isVisible(el)) return false;
      const t = (el.type || "text").toLowerCase();
      if (!["email", "text", "tel"].includes(t)) return false;
      const hint = ((el.name || "") + " " + (el.id || "") + " " + (el.autocomplete || "") + " " + (el.placeholder || "")).toLowerCase();
      return t === "email" || /user|email|login|account|identifier|phone/.test(hint);
    });
    const u = candidates[0] || null;
    if (u) {
      userInputValue = (u.value || "").trim();
      userInputEmpty = userInputValue === "";
    }
  }
  const pageText = ((document.body && document.body.innerText) || "").slice(0, 6000);
  return {
    origin: window.location.origin,
    href: window.location.href,
    hasPasswordField: Boolean(pw),
    pwRect,
    userInputEmpty,
    pageHintText: userInputValue ? (userInputValue + "\\n" + pageText) : pageText,
  };
})()`;

const FOCUS_USERNAME_EXPR = `(() => {
  function isVisible(el) {
    if (!el || el.disabled || el.readOnly) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || parseFloat(style.opacity || "1") === 0) return false;
    const rect = el.getBoundingClientRect();
    return rect.width > 4 && rect.height > 4;
  }
  function collectInputs(root, out) {
    if (!root) return;
    for (const el of (root.querySelectorAll ? root.querySelectorAll("*") : [])) {
      if (el.tagName === "INPUT") out.push(el);
      if (el.shadowRoot) collectInputs(el.shadowRoot, out);
    }
  }
  const inputs = [];
  collectInputs(document, inputs);
  const pw = inputs.find((el) => (el.type || "").toLowerCase() === "password" && isVisible(el));
  if (!pw) return false;
  const scopeInputs = [];
  collectInputs(pw.form || document, scopeInputs);
  const u = scopeInputs.find((el) => {
    if (el === pw || !isVisible(el)) return false;
    const t = (el.type || "text").toLowerCase();
    if (!["email", "text", "tel"].includes(t)) return false;
    if ((el.value || "").trim() !== "") return false;
    const hint = ((el.name || "") + " " + (el.id || "") + " " + (el.autocomplete || "") + " " + (el.placeholder || "")).toLowerCase();
    return t === "email" || /user|email|login|account|identifier|phone/.test(hint);
  });
  if (!u) return false;
  u.focus();
  try { u.select(); } catch {}
  return window.location.origin;
})()`;

const FOCUS_PASSWORD_EXPR = `(() => {
  function isVisible(el) {
    if (!el || el.disabled || el.readOnly) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || parseFloat(style.opacity || "1") === 0) return false;
    const rect = el.getBoundingClientRect();
    return rect.width > 4 && rect.height > 4;
  }
  function collectInputs(root, out) {
    if (!root) return;
    for (const el of (root.querySelectorAll ? root.querySelectorAll("*") : [])) {
      if (el.tagName === "INPUT") out.push(el);
      if (el.shadowRoot) collectInputs(el.shadowRoot, out);
    }
  }
  const inputs = [];
  collectInputs(document, inputs);
  const pw = inputs.find((el) => (el.type || "").toLowerCase() === "password" && isVisible(el));
  if (!pw) return { ok: false };
  pw.focus();
  const hadValue = (pw.value || "").length > 0;
  if (hadValue) {
    try { pw.select(); } catch {}
  }
  const r = pw.getBoundingClientRect();
  return {
    ok: true,
    origin: window.location.origin,
    hadValue,
    x: Math.round(r.left + r.width / 2),
    y: Math.round(r.top + r.height / 2),
  };
})()`;

const VERIFY_PASSWORD_FILLED_EXPR = `(() => {
  const el = document.activeElement;
  if (!el || el.tagName !== "INPUT" || (el.type || "").toLowerCase() !== "password") return false;
  return (el.value || "").length > 0;
})()`;

// ---------------------------------------------------------------------------
// Main Proxy Server (CDP :9223 + Control API :9224)
// ---------------------------------------------------------------------------

export function startVisualProxy(options = {}) {
  const upstreamPort = Number(options.upstreamPort ?? process.env.CDP_UPSTREAM_PORT ?? 9222);
  const listenPort = Number(options.listenPort ?? process.env.CDP_LISTEN_PORT ?? 9223);
  const controlPort = Number(options.controlPort ?? process.env.CONTROL_PORT ?? 9224);
  const loginDataPath = options.loginDataPath ?? process.env.LOGIN_DATA_PATH ?? "/profile/Default/Login Data";
  const filesDir = options.filesDir ?? process.env.SWARMHUB_FILES_DIR ?? "/files";
  const glideDelayMs = Number(options.glideDelayMs ?? process.env.GLIDE_DELAY_MS ?? 150);
  // Chrome mode (the person's own Chrome): only the protected-field guard, nothing drawn or activated there.
  const protectOnly = Boolean(options.protectOnly);
  const titleTimeoutMs = Number(options.titleTimeoutMs ?? 2000);
  const foregroundThrottleMs = Number(options.foregroundThrottleMs ?? process.env.FOREGROUND_THROTTLE_MS ?? 1000);

  const state = {
    x: -100,
    y: -100,
    lastClickTs: 0,
    lastActiveTargetId: null,
    lastActivatedTargetId: null,
    lastActivatedAt: 0,
    lastFileChooser: null,
    narration: "",
    narrationTs: 0,
    narrationExplicit: false,
    narrationUntil: 0,
  };

  // Track active proxy connections so control API can broadcast overlay updates immediately.
  const activeProxies = new Set();
  const protectedValues = new ProtectedValues();

  /** Takes protected values out of a tool's texts and saved files, or says why it cannot be sure. */
  async function handleProtect(body) {
    const tool = typeof body?.tool === "string" ? body.tool : "";
    const texts = Array.isArray(body?.texts) ? body.texts.map(String) : [];
    const since = Number(body?.since) || 0;
    const data = DATA_TOOLS.has(tool);
    // A tab list holds titles and addresses only: a page that hangs right now must not delay it for long.
    const waitMs = tool === "browser_tabs" ? 2000 : 8000;
    const seen = await Promise.all([...activeProxies].map((proxy) => proxy.guard.collect(since, waitMs)));
    let reason = "";
    if (seen.some((s) => s.unmasked > 0)) reason = "a page did not take the field protection";
    else if (data && seen.some((s) => s.unchecked > 0)) reason = "a page did not answer";
    else if (data && seen.some((s) => s.dialog)) reason = "a dialog is open in the page";
    for (const file of savedFiles(filesDir, texts, body?.filename, since)) {
      try {
        cleanFile(file, protectedValues, { data, reason });
      } catch {
        reason ||= "a saved file could not be read";
      }
    }
    if (reason) return { ok: false, reason };
    return { ok: true, texts: texts.map((text) => protectedValues.redact(text, { data })) };
  }

  function currentOverlayInit() {
    const fresh = state.narration && Date.now() < state.narrationUntil;
    return {
      x: state.x,
      y: state.y,
      status: fresh ? state.narration : "",
      statusUntil: fresh ? state.narrationUntil : 0,
    };
  }

  function broadcastOverlayEval(expression) {
    for (const proxy of activeProxies) {
      proxy.evalOnActivePages(expression);
    }
  }

  async function pushNarrationToChrome(text, ttlMs = 25000) {
    const expr = `window.__swarmhubVisual && window.__swarmhubVisual.setStatus(${JSON.stringify(text)}, ${ttlMs})`;
    if (activeProxies.size > 0) {
      broadcastOverlayEval(expr);
      return;
    }
    // Even if Playwright has no active WS session right now, try updating the open Chrome tab.
    try {
      await withPageCdp(upstreamPort, state.lastActiveTargetId, async (client) => {
        await client.send("Runtime.evaluate", {
          expression: `${buildOverlayBootstrapScript(currentOverlayInit())}; ${expr}`,
          silent: true,
        });
      });
    } catch {
      // No open tab yet; overlay init will apply it on next page.
    }
  }

  async function handleFillSavedLogin(body) {
    const requestedUsername = typeof body?.username === "string" ? body.username.trim() : "";
    const listed = body?.listedTab;
    // A password never goes to a guessed tab: Chrome cannot say which one the bot means (see `targetOfTab`).
    if (!listed || !Number.isInteger(listed.index) || typeof listed.url !== "string") {
      throw new Error("it is not known which tab is meant, so nothing was filled");
    }
    const pick = (pages) => targetOfTab(pages, listed, [...activeProxies].reverse().map((proxy) => proxy.pageTargets()));
    return withPageCdp(
      upstreamPort,
      state.lastActiveTargetId,
      async (client, target) => {
      if (target?.id) {
        state.lastActiveTargetId = target.id;
        state.lastActivatedTargetId = target.id;
        state.lastActivatedAt = Date.now();
        await activateTargetViaBrowserCdp(upstreamPort, target.id);
        await client.send("Page.bringToFront", {}, 1500).catch(() => {});
      }
      const evalRes = await client.send("Runtime.evaluate", {
        expression: INSPECT_LOGIN_DOM_EXPR,
        returnByValue: true,
      });
      const info = evalRes?.result?.value;
      if (!info || !originOf(info.origin)) {
        return { ok: true, filled: false, reason: "unsupported_origin", origin: info?.origin || "", usernames: [] };
      }
      // The page can move on by itself between the tab list, this look and the typing.
      const pageChanged = (origin) => ({ ok: true, filled: false, reason: "page_changed", origin, usernames: [] });
      if (info.origin !== originOf(listed.url)) return pageChanged(info.origin);
      const matches = querySavedLoginsForOrigin(loginDataPath, info.origin);
      if (matches.length === 0) {
        return { ok: true, filled: false, reason: "no_saved_login", origin: info.origin, usernames: [] };
      }
      if (!info.hasPasswordField) {
        return {
          ok: true,
          filled: false,
          reason: "no_password_field",
          origin: info.origin,
          usernames: matches.map((m) => m.username).filter(Boolean),
        };
      }
      const picked = selectSavedAccount(matches, requestedUsername, info.pageHintText || "");
      if (picked.status !== "selected") {
        return {
          ok: true,
          filled: false,
          reason: picked.status,
          origin: info.origin,
          usernames: picked.usernames,
        };
      }

      const account = picked.match;
      // Show atomic status & glide cursor to the password field (never including the password!).
      const label = account.username
        ? `Filling saved password for ${account.username}`
        : `Filling saved password for ${new URL(info.origin).hostname}`;
      state.narration = label;
      state.narrationTs = Date.now();
      state.narrationExplicit = true;
      state.narrationUntil = Date.now() + 20000;
      await client
        .send("Runtime.evaluate", {
          expression: `${buildOverlayBootstrapScript(currentOverlayInit())}; window.__swarmhubVisual?.setStatus(${JSON.stringify(label)}, 20000);${
            info.pwRect ? ` window.__swarmhubVisual?.glide(${info.pwRect.x}, ${info.pwRect.y}, ${glideDelayMs});` : ""
          }`,
          silent: true,
        })
        .catch(() => {});
      if (info.pwRect && glideDelayMs > 0) {
        state.x = info.pwRect.x;
        state.y = info.pwRect.y;
        await new Promise((r) => setTimeout(r, Math.min(glideDelayMs, 200)));
      }

      // Optionally fill empty username input on 1-step login forms.
      let filledUsername = false;
      if (account.username && info.userInputEmpty) {
        const focusUser = await client.send("Runtime.evaluate", {
          expression: FOCUS_USERNAME_EXPR,
          returnByValue: true,
        });
        if (focusUser?.result?.value === info.origin) {
          await client.send("Input.insertText", { text: account.username });
          filledUsername = true;
        }
      }

      // Focus the visible password input and type via trusted CDP Input.insertText.
      const focusPw = await client.send("Runtime.evaluate", {
        expression: FOCUS_PASSWORD_EXPR,
        returnByValue: true,
      });
      const pwState = focusPw?.result?.value;
      if (!pwState || !pwState.ok) {
        return {
          ok: true,
          filled: false,
          reason: "no_password_field",
          origin: info.origin,
          usernames: picked.usernames,
        };
      }
      if (pwState.origin !== info.origin) return pageChanged(pwState.origin);
      if (pwState.hadValue) {
        await client.send("Input.dispatchKeyEvent", { type: "keyDown", key: "Backspace", code: "Backspace" });
        await client.send("Input.dispatchKeyEvent", { type: "keyUp", key: "Backspace", code: "Backspace" });
      }
      await client.send("Input.insertText", { text: account.password });
      await client
        .send("Runtime.evaluate", {
          expression: `window.__swarmhubVisual?.click(${pwState.x}, ${pwState.y}, "left")`,
          silent: true,
        })
        .catch(() => {});

      const verified = await client.send("Runtime.evaluate", {
        expression: VERIFY_PASSWORD_FILLED_EXPR,
        returnByValue: true,
      });
      return {
        ok: true,
        filled: verified?.result?.value === true,
        reason: verified?.result?.value === true ? "filled" : "input_rejected",
        origin: info.origin,
        username: account.username,
        filledUsername,
      };
    }, { pick });
  }

  async function handleFileUpload(body) {
    const cancel = Boolean(body?.cancel);
    const rawPaths = body?.paths;
    const isCancel =
      cancel ||
      rawPaths === undefined ||
      rawPaths === null ||
      (Array.isArray(rawPaths) && rawPaths.length === 0);

    // Enforce /files boundary before opening any CDP session (defense in depth).
    let validatedPaths = rawPaths;
    if (!isCancel) {
      const checked = resolveBoxFilePaths(filesDir, rawPaths);
      if (!checked.ok) {
        return { ok: false, statusCode: 400, reason: "invalid_paths", error: checked.error };
      }
      validatedPaths = checked.paths;
    }

    const tabIndex = body?.tab !== undefined && body?.tab !== null ? body.tab : null;
    const chooserHint =
      state.lastFileChooser && Date.now() - state.lastFileChooser.ts < 15_000
        ? state.lastFileChooser.targetId
        : null;

    return withPageCdp(
      upstreamPort,
      chooserHint || state.lastActiveTargetId,
      async (client, target) => {
        if (target?.id) {
          state.lastActiveTargetId = target.id;
          state.lastActivatedTargetId = target.id;
          state.lastActivatedAt = Date.now();
          await activateTargetViaBrowserCdp(upstreamPort, target.id);
          await client.send("Page.bringToFront", {}, 1500).catch(() => {});
        }
        return executeCdpFileUpload(client, target, {
          filesDir,
          paths: validatedPaths,
          cancel: isCancel,
          lastFileChooser: state.lastFileChooser,
          clearLastFileChooser: () => {
            state.lastFileChooser = null;
          },
        });
      },
      { tabIndex },
    );
  }

  // ---- CDP HTTP + WebSocket Proxy Server ----
  const cdpServer = http.createServer((req, res) => {
    const upReq = http.request(
      {
        host: "127.0.0.1",
        port: upstreamPort,
        method: req.method,
        path: req.url,
        headers: { ...req.headers, host: `127.0.0.1:${upstreamPort}` },
      },
      (upRes) => {
        const chunks = [];
        upRes.on("data", (c) => chunks.push(c));
        upRes.on("end", () => {
          let body = Buffer.concat(chunks);
          const ct = String(upRes.headers["content-type"] || "");
          if (ct.includes("json") || (req.url || "").startsWith("/json")) {
            const actualPort = cdpServer.address()?.port || listenPort;
            const rewritten = body
              .toString("utf8")
              .replaceAll(`127.0.0.1:${upstreamPort}`, `127.0.0.1:${actualPort}`)
              .replaceAll(`localhost:${upstreamPort}`, `127.0.0.1:${actualPort}`);
            body = Buffer.from(rewritten, "utf8");
          }
          const headers = { ...upRes.headers };
          headers["content-length"] = String(body.length);
          delete headers["transfer-encoding"];
          res.writeHead(upRes.statusCode || 200, headers);
          res.end(body);
        });
      },
    );
    upReq.on("error", (err) => {
      res.writeHead(502, { "content-type": "text/plain" });
      res.end(`CDP upstream error: ${err.message}`);
    });
    req.pipe(upReq);
  });

  cdpServer.on("upgrade", async (req, clientSocket, clientHead) => {
    const wsKey = req.headers["sec-websocket-key"];
    if (!wsKey) {
      clientSocket.destroy();
      return;
    }
    let upstream;
    try {
      upstream = await connectRawWs("127.0.0.1", upstreamPort, req.url || "/");
    } catch {
      clientSocket.write("HTTP/1.1 502 Bad Gateway\r\n\r\n");
      clientSocket.destroy();
      return;
    }

    const accept = crypto.createHash("sha1").update(wsKey + WS_GUID).digest("base64");
    clientSocket.write(
      [
        "HTTP/1.1 101 Switching Protocols",
        "Upgrade: websocket",
        "Connection: Upgrade",
        `Sec-WebSocket-Accept: ${accept}`,
        "",
        "",
      ].join("\r\n"),
    );

    const upSocket = upstream.socket;
    const isDirectPage = (req.url || "").startsWith("/devtools/page/");
    const pageSessions = new Set(isDirectPage ? [""] : []);
    const sessionTargetIds = new Map();
    const pendingSetAutoAttachIds = new Set();
    const INTERNAL_FIRST = 900_000_000;
    let internalSeq = INTERNAL_FIRST;
    const internalReplies = new Map();

    function sendInternal(method, params, sessionId) {
      if (upSocket.destroyed) return 0;
      const id = ++internalSeq;
      const msg = { id, method, params };
      if (sessionId) msg.sessionId = sessionId;
      try {
        upSocket.write(encodeWsFrame(JSON.stringify(msg), 0x1, true));
      } catch {
        return 0;
      }
      return id;
    }

    /** Like `sendInternal`, with Chrome's answer; `timeoutMs` 0 waits as long as the connection lives. */
    function callInternal(method, params, sessionId, timeoutMs) {
      return new Promise((resolve) => {
        const id = sendInternal(method, params, sessionId);
        if (!id) return resolve(null);
        internalReplies.set(id, resolve);
        if (timeoutMs > 0) {
          setTimeout(() => {
            if (internalReplies.delete(id)) resolve(null);
          }, timeoutMs).unref?.();
        }
      });
    }
    const guard = new WorldGuard(callInternal, protectedValues);

    // One page whose script blocks would hold up every tool call, `browser_tabs` select included, for as long as
    // it blocks. So a title Chrome does not give in time is answered here, and that page is not asked again
    // until it is alive.
    const titles = new Map(); // By session: the last title read.
    const titleReads = new Map(); // By session: the reads Chrome still owes. `late`: answered here; `stuck`: and still hung.

    function answerTitle(id, sid) {
      const title = `${titles.get(sid) || ""} ${NOT_RESPONDING}`.trim();
      const reply = { id, result: { result: { type: "string", value: title } }, ...(sid ? { sessionId: sid } : {}) };
      if (!clientSocket.destroyed) clientSocket.write(encodeWsFrame(JSON.stringify(reply), 0x1, false));
    }

    /** True: answered here, not to be sent to Chrome. */
    function startTitleRead(id, sid) {
      const reads = titleReads.get(sid) || new Map();
      titleReads.set(sid, reads);
      if ([...reads.values()].some((read) => read.stuck)) {
        answerTitle(id, sid);
        return true;
      }
      const read = { late: false, stuck: false };
      read.timer = setTimeout(() => {
        read.late = read.stuck = true;
        answerTitle(id, sid);
      }, titleTimeoutMs);
      read.timer.unref?.();
      reads.set(id, read);
      return false;
    }

    /** True: Chrome's answer comes after the one given here, and Playwright must not get a second one. */
    function endTitleRead(msg, sid) {
      const read = titleReads.get(sid)?.get(msg.id);
      if (!read) return false;
      clearTimeout(read.timer);
      titleReads.get(sid).delete(msg.id);
      const title = msg.result?.result?.value;
      if (typeof title === "string") titles.set(sid, title);
      if (!read.late) guard.used(sid); // This page did answer, so it must also answer the check.
      return read.late;
    }

    /** A page with a new document runs scripts again, also when it never answered the earlier reads. */
    function pageAlive(sid) {
      for (const read of titleReads.get(sid)?.values() || []) read.stuck = false;
    }

    function installOverlay(sessionId) {
      if (protectOnly) return;
      const script = `${buildOverlayBootstrapScript(currentOverlayInit())};\n${buildUploadInterceptorScript()}`;
      sendInternal("Page.addScriptToEvaluateOnNewDocument", { source: script }, sessionId);
      sendInternal("Runtime.evaluate", { expression: script, silent: true }, sessionId);
    }

    function ensureTabForeground(sid, targetId, { skipBringToFront = false, force = false } = {}) {
      if (!targetId || protectOnly) return;
      state.lastActiveTargetId = targetId;
      const now = Date.now();
      const changed = targetId !== state.lastActivatedTargetId;
      const expired = now - state.lastActivatedAt >= foregroundThrottleMs;
      if (!force && !changed && !expired) {
        return;
      }
      state.lastActivatedTargetId = targetId;
      state.lastActivatedAt = now;
      if (!isDirectPage) {
        sendInternal("Target.activateTarget", { targetId }, null);
      }
      if (!skipBringToFront && sid) {
        sendInternal("Page.bringToFront", {}, sid);
      }
    }

    const proxyHandle = {
      guard,
      /** The open pages in the order Playwright met them: its tab order. */
      pageTargets: () => [...pageSessions].map((sid) => sessionTargetIds.get(sid)).filter(Boolean),
      evalOnActivePages(expr) {
        for (const sid of pageSessions) {
          sendInternal("Runtime.evaluate", { expression: expr, silent: true }, sid);
        }
      },
      close() {
        cleanup();
      },
    };
    activeProxies.add(proxyHandle);

    if (isDirectPage) {
      installOverlay("");
    }

    // Queue client -> upstream messages serially so a short glide delay before mousePressed
    // preserves exact CDP command ordering.
    let clientChain = Promise.resolve();

    async function forwardClientMessage(rawPayload) {
      let msg;
      try {
        msg = JSON.parse(rawPayload.toString("utf8"));
      } catch {
        upSocket.write(encodeWsFrame(rawPayload, 0x1, true));
        return;
      }

      const sid = typeof msg.sessionId === "string" ? msg.sessionId : "";
      if (isTitleRead(msg)) {
        if (startTitleRead(msg.id, sid)) return;
      } else guard.used(sid);
      if (!sid && msg.method === "Target.setAutoAttach" && msg.id !== undefined && msg.id !== null) {
        pendingSetAutoAttachIds.add(msg.id);
      }
      if (sid && pageSessions.has(sid) && sessionTargetIds.has(sid) && FOREGROUND_ACTION_METHODS.has(msg.method)) {
        ensureTabForeground(sid, sessionTargetIds.get(sid), {
          skipBringToFront: msg.method === "Page.bringToFront",
        });
      }
      if (msg.method === "Target.activateTarget" && msg.params?.targetId) {
        state.lastActiveTargetId = msg.params.targetId;
        state.lastActivatedTargetId = msg.params.targetId;
        state.lastActivatedAt = Date.now();
      }
      if (msg.method === "DOM.setFileInputFiles" && state.lastFileChooser) {
        const msgTargetId = sid ? sessionTargetIds.get(sid) : null;
        const sameSession =
          !state.lastFileChooser.sessionId ||
          !sid ||
          state.lastFileChooser.sessionId === sid;
        const sameTarget =
          !state.lastFileChooser.targetId ||
          !msgTargetId ||
          state.lastFileChooser.targetId === msgTargetId;
        if (sameSession || sameTarget) {
          state.lastFileChooser = null;
        }
      }

      if (msg.method === "Input.dispatchMouseEvent" && msg.params && !protectOnly) {
        const { type, x, y, button } = msg.params;
        if (typeof x === "number" && typeof y === "number") {
          if (type === "mouseMoved") {
            state.x = x;
            state.y = y;
            sendInternal(
              "Runtime.evaluate",
              { expression: `window.__swarmhubVisual?.move(${x}, ${y})`, silent: true },
              sid,
            );
          } else if (type === "mousePressed") {
            const dist = state.x >= 0 && state.y >= 0 ? Math.hypot(x - state.x, y - state.y) : 100;
            const now = Date.now();
            const shouldGlide = glideDelayMs > 0 && dist > 10 && now - state.lastClickTs > 220;
            if (shouldGlide) {
              sendInternal(
                "Runtime.evaluate",
                { expression: `window.__swarmhubVisual?.glide(${x}, ${y}, ${glideDelayMs})`, silent: true },
                sid,
              );
              await new Promise((r) => setTimeout(r, Math.min(glideDelayMs, 200)));
            }
            state.x = x;
            state.y = y;
            state.lastClickTs = Date.now();
            sendInternal(
              "Runtime.evaluate",
              {
                expression: `window.__swarmhubVisual?.click(${x}, ${y}, ${JSON.stringify(button || "left")})`,
                silent: true,
              },
              sid,
            );
          }
        }
      }

      if (!upSocket.destroyed) {
        upSocket.write(encodeWsFrame(rawPayload, 0x1, true));
      }
    }

    const clientParser = new WsStreamParser(({ opcode, payload }) => {
      if (opcode === 0x8) {
        if (!upSocket.destroyed) upSocket.write(encodeWsFrame(payload, 0x8, true));
        cleanup();
        return;
      }
      if (opcode === 0x9) {
        clientSocket.write(encodeWsFrame(payload, 0xa, false));
        return;
      }
      if (opcode === 0xa) return;
      if (opcode === 0x1) {
        clientChain = clientChain.then(() => forwardClientMessage(payload)).catch(() => {});
      } else {
        upSocket.write(encodeWsFrame(payload, opcode, true));
      }
    });

    const upParser = new WsStreamParser(({ opcode, payload }) => {
      if (opcode === 0x8) {
        if (!clientSocket.destroyed) clientSocket.write(encodeWsFrame(payload, 0x8, false));
        cleanup();
        return;
      }
      if (opcode === 0x9) {
        upSocket.write(encodeWsFrame(payload, 0xa, true));
        return;
      }
      if (opcode === 0xa) return;
      if (opcode === 0x1) {
        let msg = null;
        try {
          msg = JSON.parse(payload.toString("utf8"));
        } catch {}
        if (msg && typeof msg.id === "number" && msg.id > INTERNAL_FIRST && msg.id <= internalSeq) {
          internalReplies.get(msg.id)?.(msg);
          internalReplies.delete(msg.id);
          return; // Swallow responses to our own commands.
        }
        const from = typeof msg?.sessionId === "string" ? msg.sessionId : "";
        if (msg && msg.id !== undefined && endTitleRead(msg, from)) return;
        if (msg?.method === "Runtime.executionContextCreated") pageAlive(from);
        // Before Playwright hears of a new world, so the field protection runs there first.
        if (msg && guard.see(msg)) return;
        if (msg && !msg.sessionId && msg.id !== undefined && msg.id !== null && pendingSetAutoAttachIds.has(msg.id)) {
          pendingSetAutoAttachIds.delete(msg.id);
        }
        if (msg && msg.method === "Target.attachedToTarget") {
          const info = msg.params?.targetInfo;
          const sid = msg.params?.sessionId;
          if (sid && info && info.type === "page") {
            pageSessions.add(sid);
            if (info.targetId) {
              sessionTargetIds.set(sid, info.targetId);
            }
            installOverlay(sid);
            // Only auto-activate genuinely new tabs, not pre-existing tabs enumerated during
            // Playwright's initial `Target.setAutoAttach` handshake (which Chrome often emits
            // in reverse order, ending on Tab 0).
            if (info.targetId && !isInternalPageUrl(info.url) && pendingSetAutoAttachIds.size === 0) {
              ensureTabForeground(sid, info.targetId, { skipBringToFront: true, force: true });
            }
          }
        } else if (msg && msg.method === "Target.detachedFromTarget") {
          const sid = msg.params?.sessionId;
          const detachedTargetId = (sid ? sessionTargetIds.get(sid) : null) || msg.params?.targetId || null;
          if (detachedTargetId && state.lastActiveTargetId === detachedTargetId) {
            state.lastActiveTargetId = null;
          }
          if (detachedTargetId && state.lastActivatedTargetId === detachedTargetId) {
            state.lastActivatedTargetId = null;
            state.lastActivatedAt = 0;
          }
          if (detachedTargetId && state.lastFileChooser?.targetId === detachedTargetId) {
            state.lastFileChooser = null;
          }
          if (sid) {
            pageSessions.delete(sid);
            sessionTargetIds.delete(sid);
            titles.delete(sid);
            for (const read of titleReads.get(sid)?.values() || []) clearTimeout(read.timer);
            titleReads.delete(sid);
          }
        } else if (msg && msg.method === "Page.fileChooserOpened") {
          const sid = typeof msg.sessionId === "string" ? msg.sessionId : "";
          const targetId = (sid ? sessionTargetIds.get(sid) : null) || state.lastActiveTargetId || null;
          state.lastFileChooser = {
            targetId,
            sessionId: sid,
            frameId: msg.params?.frameId || null,
            mode: msg.params?.mode || "selectSingle",
            backendNodeId: typeof msg.params?.backendNodeId === "number" ? msg.params.backendNodeId : null,
            ts: Date.now(),
          };
        }
      }
      if (!clientSocket.destroyed) {
        clientSocket.write(encodeWsFrame(payload, opcode, false));
      }
    });

    let closed = false;
    function cleanup() {
      if (closed) return;
      closed = true;
      activeProxies.delete(proxyHandle);
      for (const resolve of internalReplies.values()) resolve(null);
      internalReplies.clear();
      clientSocket.destroy();
      upSocket.destroy();
    }

    clientSocket.on("data", (chunk) => clientParser.push(chunk));
    upSocket.on("data", (chunk) => upParser.push(chunk));
    clientSocket.on("close", cleanup);
    clientSocket.on("error", cleanup);
    upSocket.on("close", cleanup);
    upSocket.on("error", cleanup);

    if (clientHead && clientHead.length > 0) clientParser.push(clientHead);
    if (upstream.leftover && upstream.leftover.length > 0) upParser.push(upstream.leftover);
  });

  // ---- Internal Control API (:9224) ----
  const controlServer = http.createServer(async (req, res) => {
    const sendJson = (code, obj) => {
      const buf = Buffer.from(JSON.stringify(obj), "utf8");
      res.writeHead(code, { "content-type": "application/json", "content-length": String(buf.length) });
      res.end(buf);
    };

    if (req.method === "GET" && req.url === "/health") {
      return sendJson(200, { ok: true });
    }
    if (req.method !== "POST") {
      return sendJson(405, { ok: false, error: "Method not allowed" });
    }

    const chunks = [];
    let size = 0;
    for await (const chunk of req) {
      size += chunk.length;
      if (size > (req.url === "/protect" ? 64 * 1024 * 1024 : 64 * 1024)) {
        return sendJson(413, { ok: false, error: "Payload too large" });
      }
      chunks.push(chunk);
    }
    let body = {};
    if (chunks.length > 0) {
      try {
        body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      } catch {
        return sendJson(400, { ok: false, error: "Invalid JSON" });
      }
    }

    if (req.url === "/protect") {
      try {
        return sendJson(200, await handleProtect(body));
      } catch {
        return sendJson(500, { ok: false, reason: "the check failed" });
      }
    }
    if (protectOnly) return sendJson(404, { ok: false, error: "Not found" });

    if (req.url === "/narrate") {
      const explicit = body?.explicit !== false;
      const rawStatus = typeof body?.status === "string" ? body.status : "";
      const clean = rawStatus.replace(/\s+/g, " ").trim().slice(0, 120);
      const now = Date.now();
      // Automatic fallback narrations do not clobber a recent explicit bot narration.
      if (!explicit && state.narrationExplicit && state.narration && now - state.narrationTs < 12000) {
        return sendJson(200, { ok: true, skipped: true });
      }
      state.narration = clean;
      state.narrationTs = now;
      state.narrationExplicit = explicit && clean.length > 0;
      const ttl = explicit ? 30000 : 18000;
      state.narrationUntil = clean ? now + ttl : 0;
      await pushNarrationToChrome(clean, ttl);
      return sendJson(200, { ok: true, status: clean });
    }

    if (req.url === "/fill-saved-login") {
      try {
        const result = await handleFillSavedLogin(body);
        return sendJson(200, result);
      } catch (err) {
        return sendJson(500, { ok: false, error: err instanceof Error ? err.message : String(err) });
      }
    }

    if (req.url === "/file-upload") {
      try {
        const result = await handleFileUpload(body);
        const code = typeof result?.statusCode === "number" ? result.statusCode : 200;
        return sendJson(code, result);
      } catch (err) {
        return sendJson(500, { ok: false, error: err instanceof Error ? err.message : String(err) });
      }
    }

    return sendJson(404, { ok: false, error: "Not found" });
  });

  return new Promise((resolve, reject) => {
    let listening = 0;
    const onListen = () => {
      listening += 1;
      if (listening === 2) {
        resolve({
          cdpServer,
          controlServer,
          cdpPort: cdpServer.address().port,
          controlPort: controlServer.address().port,
          close: () => {
            for (const proxy of [...activeProxies]) {
              proxy.close?.();
            }
            cdpServer.closeAllConnections?.();
            controlServer.closeAllConnections?.();
            return Promise.all([
              new Promise((r) => cdpServer.close(r)),
              new Promise((r) => controlServer.close(r)),
            ]);
          },
        });
      }
    };
    cdpServer.on("error", reject);
    controlServer.on("error", reject);
    cdpServer.listen(listenPort, "127.0.0.1", onListen);
    controlServer.listen(controlPort, "127.0.0.1", onListen);
  });
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  startVisualProxy()
    .then(({ cdpPort, controlPort }) => {
      process.stderr.write(`cdp-visual: proxy 127.0.0.1:${cdpPort}, control 127.0.0.1:${controlPort}\n`);
    })
    .catch((err) => {
      process.stderr.write(`cdp-visual: failed to start: ${err.message}\n`);
      process.exit(1);
    });
}
