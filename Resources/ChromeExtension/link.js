// The one WebSocket to the SwarmHub server: pairing, the paired token in the first message (never in a
// URL), keepalive, reconnect with backoff, and the server's calls dispatched to the tabs.
//
// The message loop (calls answered as {id, result} or {id, error}, events sent as they come) is ported from
// the Playwright MCP Bridge extension, `extension/src/relayConnection.ts` in
// https://github.com/microsoft/playwright-mcp (commit d142f13d8011bb8b11bc90e8d468688a5ee11964).
// Copyright (c) Microsoft Corporation. Licensed under the Apache License, Version 2.0 (see
// LICENSE-playwright-mcp.txt). Changed: the socket goes to a remote server over TLS and authenticates with a
// paired token, it reconnects on its own, and the calls are SwarmHub's (listTabs, attach, detach, detachAll,
// createTab, closeTab, cdp).

export const SOCKET_PATH = "/api/browser-chrome/socket";
export const BAD_SERVER = "Use the server's https:// address (http:// only for localhost or 127.0.0.1).";
export const ALARM = "swarmhub-keepalive";
const BACKOFF_MS = [1000, 2000, 4000, 8000, 16000, 30000, 60000];
const PING_MS = 20000;
/// A socket that has not been welcomed (or told to wait) by then is closed and tried again.
const HANDSHAKE_MS = 15000;
const VERSION = "1";
/// Refusal codes after which the stored token is useless: unknown or revoked (`not_paired`), or paired for a bot
/// that no longer has the browser (`holder_changed`; the person's Allow was for that bot). Any other code keeps it.
export const FORGET_TOKEN = Object.freeze(["not_paired", "holder_changed"]);

/// Where the popup sends the person while the pairing waits for their Allow.
export function waitingText(bot) {
  return typeof bot === "string" && bot
    ? `Allow it in SwarmHub → ${bot} → Details → Desktop.`
    : "Allow it in SwarmHub → Details → Desktop.";
}
/// The server takes messages up to 4 MiB; anything larger would close the socket.
const MAX_BYTES = 3.9 * 1024 * 1024;
const encoder = new TextEncoder();

/// The UTF-8 size of a string, measured only when it could be over the cap.
function bytes(text) {
  return text.length * 3 <= MAX_BYTES ? text.length : encoder.encode(text).length;
}

const mib = (n) => (n / (1024 * 1024)).toFixed(1);

/// The server's origin and its socket URL; throws BAD_SERVER for anything but https (or http on loopback).
export function checkServer(raw) {
  let url;
  try {
    url = new URL(String(raw ?? "").trim());
  } catch {
    throw new Error(BAD_SERVER);
  }
  if (url.username || url.password) throw new Error(BAD_SERVER);
  const loopback = url.hostname === "localhost" || url.hostname === "127.0.0.1";
  let scheme;
  if (url.protocol === "https:") scheme = "wss:";
  else if (url.protocol === "http:" && loopback) scheme = "ws:";
  else throw new Error(BAD_SERVER);
  return { server: url.origin, url: `${scheme}//${url.host}${SOCKET_PATH}` };
}

const INVITATION_PREFIX = "SwarmHub pairing ";

export function readInvitation(text) {
  const pasted = String(text).trim();
  if (!pasted.startsWith(INVITATION_PREFIX)) return null;
  try {
    const { server, code, bot, botName, mac } = JSON.parse(pasted.slice(INVITATION_PREFIX.length));
    if (typeof server !== "string" || typeof code !== "string" || !/^[a-f0-9]{64}$/.test(code)
        || typeof bot !== "string" || !bot || typeof botName !== "string" || !botName
        || typeof mac !== "string") {
      throw new Error();
    }
    return { server: checkServer(server).server, code, bot, botName, mac };
  } catch {
    throw new Error("Copy a new pairing invitation from SwarmHub.");
  }
}

export function createLink({ chrome, WebSocket, now, setTimer, tabs, userAgent = globalThis.navigator?.userAgent ?? "" }) {
  let ws = null;
  let credentials = Promise.resolve();
  /// "hello" or "pair", then "accepting" during local setup, then "session".
  let mode = null;
  let openedAt = 0;
  let status = "Not paired";
  let server = null;
  let bot = null;
  let reason = null;
  let ask = null;
  let attempt = 0;
  let forget = false;
  let pairing = null;
  let cancelRetry = null;
  let cancelPing = null;
  let cancelHandshake = null;
  let connecting = null;
  let alarmSet = false;

  const stop = (cancel) => {
    if (cancel) cancel();
    return null;
  };

  /// Sends an event; one too large for the link is dropped.
  function send(message) {
    if (!ws || mode !== "session" || ws.readyState !== 1) return;
    const text = JSON.stringify(message);
    if (bytes(text) > MAX_BYTES) return;
    ws.send(text);
  }

  function ping() {
    cancelPing = setTimer(() => {
      cancelPing = null;
      if (!ws || mode !== "session") return;
      send({ event: "ping" });
      ping();
    }, PING_MS);
  }

  function badge(text) {
    chrome.action.setBadgeText({ text }).catch?.(() => {});
  }

  async function ensureAlarm() {
    if (alarmSet) return;
    alarmSet = true;
    await chrome.alarms.create(ALARM, { periodInMinutes: 0.5 });
  }

  function writeCredentials(change) {
    const written = credentials.then(change);
    credentials = written.catch(() => {});
    return written;
  }

  function open(target, first, kind) {
    const socket = new WebSocket(target.url);
    let accepting;
    ws = socket;
    mode = kind;
    forget = false;
    openedAt = now();
    cancelHandshake = stop(cancelHandshake);
    cancelHandshake = setTimer(() => {
      cancelHandshake = null;
      if (ws === socket && mode !== "session") socket.close();
    }, HANDSHAKE_MS);
    socket.onopen = () => {
      if (ws === socket) socket.send(JSON.stringify(first));
    };
    // Hold calls arriving immediately after the welcome until tab ownership is ready.
    socket.onmessage = (e) => {
      const handle = () => {
        if (ws !== socket) return;
        const received = receive(socket, e.data, target.server, first.token).catch(() => {
          if (ws === socket && mode === "accepting") socket.close();
        });
        if (mode === "accepting" && !accepting) {
          accepting = received.finally(() => { accepting = null; });
        }
        return received;
      };
      return accepting ? accepting.then(handle) : handle();
    };
    socket.onerror = () => {};
    socket.onclose = () => closed(socket);
  }

  /// Closes the current socket without a reconnect.
  function dropSocket() {
    cancelRetry = stop(cancelRetry);
    cancelPing = stop(cancelPing);
    cancelHandshake = stop(cancelHandshake);
    const old = ws;
    ws = null;
    mode = null;
    const detached = tabs.setSession(null);
    if (old) {
      try {
        old.close();
      } catch {}
    }
    if (pairing) {
      pairing.reject(new Error("The pairing was replaced."));
      pairing = null;
    }
    return detached;
  }

  async function receive(socket, data, origin, helloToken) {
    let message;
    try {
      message = JSON.parse(data);
    } catch {
      return;
    }
    if (!message || typeof message !== "object") return;
    switch (message.type) {
      case "waiting":
        if (mode !== "pair") return;
        cancelHandshake = stop(cancelHandshake);
        status = "Waiting";
        if (typeof message.bot === "string") bot = message.bot;
        return;
      case "paired":
      case "welcome": {
        const paired = message.type === "paired";
        if (mode !== (paired ? "pair" : "hello")) return;
        const token = paired ? message.token : helloToken;
        if (typeof token !== "string" || !token) return;
        mode = "accepting";
        // The server issues a new token per approved pairing and verifies its holder on hello.
        // Derive a separate storage identifier to avoid duplicating the credential in the pin.
        const hash = await crypto.subtle.digest("SHA-256", encoder.encode(JSON.stringify([
          "SwarmHub tab group", origin, token,
        ])));
        const pairingId = Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
        if (ws !== socket) return;
        if (paired) {
          await writeCredentials(() => {
            if (ws === socket) return chrome.storage.local.set({ server: origin, token });
          });
        }
        if (ws !== socket) return;
        bot = typeof message.bot === "string" ? message.bot : null;
        await tabs.setSession(pairingId, bot);
        if (ws !== socket) return;
        cancelHandshake = stop(cancelHandshake);
        mode = "session";
        attempt = 0;
        status = "Connected";
        reason = null;
        ping();
        tabs.sendState();
        if (pairing) {
          pairing.resolve(state());
          pairing = null;
        }
        return;
      }
      case "refused":
        // Refusals come only before the welcome.
        if (mode === "session") return;
        reason = typeof message.reason === "string" ? message.reason : "The server refused this Chrome.";
        if (mode === "hello") {
          // Only an unknown or revoked token, or one paired for a bot that no longer has the browser, is
          // forgotten (FORGET_TOKEN); on any other refusal (no bot has the browser, the server's store is
          // unavailable, an older server without a code) the token is kept and the link backs off.
          if (FORGET_TOKEN.includes(message.code)) {
            forget = true;
            status = "Not paired";
            await writeCredentials(() => chrome.storage.local.remove(["token"]));
          }
        } else if (pairing) {
          status = "Not paired";
          pairing.reject(new Error(reason));
          pairing = null;
        }
        return;
    }
    if (mode !== "session") return;
    if (typeof message.method !== "string") return;
    if (message.id !== undefined) {
      await answer(socket, message);
    } else if (message.method === "askUnpause") {
      const who = typeof message.params?.bot === "string" ? message.params.bot : bot ?? "The bot";
      ask = `${who} asks you to switch Pause off.`;
      badge("!");
    }
  }

  async function dispatch(method, p) {
    switch (method) {
      case "listTabs":
        return tabs.listTabs();
      case "attach":
        return tabs.attach(p.tabId);
      case "detach":
        return tabs.detach(p.tabId);
      case "detachAll":
        return tabs.detachAll();
      case "createTab":
        return tabs.createTab(p.url);
      case "closeTab":
        return tabs.closeTab(p.tabId);
      case "cdp":
        return tabs.cdp(p.tabId, p.sessionId, p.method, p.params);
      default:
        throw new Error(`The extension does not know the call ${method}.`);
    }
  }

  async function answer(socket, { id, method, params }) {
    let reply;
    try {
      const result = await dispatch(method, params && typeof params === "object" ? params : {});
      reply = { id, result: result ?? {} };
    } catch (e) {
      reply = { id, error: String(e?.message ?? e) };
    }
    let text = JSON.stringify(reply);
    const size = bytes(text);
    if (size > MAX_BYTES) {
      text = JSON.stringify({
        id,
        error: `The answer is too large for the link (${mib(size)} MiB). Try a smaller screenshot or element.`,
      });
    }
    if (ws === socket && socket.readyState === 1) socket.send(text);
  }

  function closed(socket) {
    if (ws !== socket) return;
    ws = null;
    mode = null;
    cancelPing = stop(cancelPing);
    cancelHandshake = stop(cancelHandshake);
    tabs.setSession(null).catch(() => {});
    if (pairing) {
      pairing.reject(new Error(reason ?? "The connection closed before the pairing finished."));
      pairing = null;
    }
    if (forget) {
      status = "Not paired";
      return;
    }
    retry().catch(() => {});
  }

  async function retry() {
    await credentials;
    const { token } = await chrome.storage.local.get(["token"]);
    if (ws || cancelRetry) return;
    if (!token) {
      status = "Not paired";
      return;
    }
    status = "Connecting";
    const delay = BACKOFF_MS[Math.min(attempt, BACKOFF_MS.length - 1)];
    attempt += 1;
    cancelRetry = setTimer(() => {
      cancelRetry = null;
      connect().catch(() => {});
    }, delay);
  }

  async function doConnect() {
    await ensureAlarm();
    if (ws) return;
    cancelRetry = stop(cancelRetry);
    await credentials;
    const stored = await chrome.storage.local.get(["server", "token"]);
    if (ws) return;
    if (!stored.token || !stored.server) {
      status = "Not paired";
      server = stored.server ?? server;
      return;
    }
    let target;
    try {
      target = checkServer(stored.server);
    } catch (e) {
      status = "Not paired";
      reason = e.message;
      return;
    }
    server = target.server;
    status = "Connecting";
    open(target, { type: "hello", token: stored.token, version: VERSION, userAgent }, "hello");
  }

  function connect() {
    connecting ??= doConnect().finally(() => {
      connecting = null;
    });
    return connecting;
  }

  async function pair(rawServer, rawCode, rawMac, holder) {
    const target = checkServer(rawServer);
    const code = String(rawCode ?? "").trim();
    if (!code) throw new Error("Enter the code shown in SwarmHub → Details → Desktop.");
    const mac = String(rawMac ?? "").trim() || "Mac";
    await ensureAlarm();
    dropSocket().catch(() => {});
    server = target.server;
    bot = null;
    reason = null;
    status = "Connecting";
    return new Promise((resolve, reject) => {
      pairing = { resolve, reject };
      open(target, { type: "pair", code, mac, userAgent, holder }, "pair");
    });
  }

  async function unpair() {
    const detached = dropSocket();
    await writeCredentials(() => chrome.storage.local.remove(["token"]));
    await detached;
    status = "Not paired";
    bot = null;
    reason = null;
    ask = null;
    attempt = 0;
    badge("");
  }

  async function setPaused(value) {
    await tabs.setPaused(value);
    if (!value) {
      ask = null;
      badge("");
    }
  }

  function state() {
    return { status, server, bot, reason, ask };
  }

  // The worker may have slept and lost its timers: the alarm reconnects a dropped socket, and closes one
  // that never finished its handshake.
  chrome.alarms.onAlarm.addListener((alarm) => {
    if (alarm.name !== ALARM) return;
    if (ws && mode === "hello" && now() - openedAt > HANDSHAKE_MS) {
      const stale = ws;
      stale.close();
    }
    if (!ws) {
      connect().catch(() => {});
    }
  });

  return { connect, pair, unpair, state, send, setPaused };
}
