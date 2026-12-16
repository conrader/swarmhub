#!/usr/bin/env node
/**
 * SwarmHub WhatsApp Linked-Device Bridge Worker (NDJSON over stdin/stdout).
 *
 * Protocol:
 *   stdout -> Rust supervisor (one JSON object per line):
 *     {"type":"logout_result","remote_unlinked":true}
 *     {"type":"qr","qr":"..."}
 *     {"type":"status","status":"pairing|connected|reconnecting|disconnected|logged_out","jid":null,"phone":null,"error":null}
 *     {"type":"message","id":"...","chat_jid":"...","chat_name":"...","is_group":false,"sender_jid":"...","sender_name":"...","from_me":false,"body":"...","media_type":null,"timestamp_ms":0}
 *     {"type":"send_result","req_id":"...","ok":true,"msg_id":"...","error":null}
 *
 *   stdin <- Rust supervisor (one JSON object per line):
 *     {"cmd":"send","owner_jid":"...","req_id":"...","chat_jid":"...","body":"...","reply_to":"...","reply_to_sender_jid":"...","reply_to_from_me":false,"reply_to_body":"..."}
 *     {"cmd":"logout"}
 *     {"cmd":"stop"}
 */

import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import makeWASocket, {
  Browsers,
  DisconnectReason,
  fetchLatestBaileysVersion,
  useMultiFileAuthState,
} from "@whiskeysockets/baileys";
import pino from "pino";

// Ensure all credential files written by Baileys are owner-only (0600/0700).
try {
  process.umask(0o077);
} catch {
  // Ignore on platforms where umask is unavailable.
}

function parseArgs(argv) {
  const args = { authDir: process.env.WA_AUTH_DIR || "", accountId: process.env.WA_ACCOUNT_ID || "" };
  for (let i = 2; i < argv.length; i += 1) {
    if (argv[i] === "--auth-dir" && argv[i + 1]) {
      args.authDir = argv[++i];
    } else if (argv[i] === "--account-id" && argv[i + 1]) {
      args.accountId = argv[++i];
    }
  }
  return args;
}

function emit(payload) {
  try {
    process.stdout.write(`${JSON.stringify(payload)}\n`);
  } catch (err) {
    process.stderr.write(`whatsapp-bridge emit error: ${err?.message || err}\n`);
  }
}

function emitStatus(status, { jid = null, phone = null, error = null } = {}) {
  emit({ type: "status", status, jid, phone, error });
}

function tightenAuthPermissions(authDir) {
  fs.mkdirSync(authDir, { recursive: true, mode: 0o700 });
  try {
    fs.chmodSync(authDir, 0o700);
    for (const entry of fs.readdirSync(authDir)) {
      const full = path.join(authDir, entry);
      const stat = fs.lstatSync(full);
      if (stat.isFile()) {
        fs.chmodSync(full, 0o600);
      }
    }
  } catch {
    // Best-effort permission hardening.
  }
}

function phoneFromJid(jid) {
  if (!jid || typeof jid !== "string") return null;
  const userPart = jid.split("@")[0] || "";
  const digits = userPart.split(":")[0].replace(/\D/g, "");
  return digits ? `+${digits}` : null;
}

function unwrapMessage(message) {
  let current = message;
  for (let depth = 0; depth < 6 && current; depth += 1) {
    if (current.ephemeralMessage?.message) {
      current = current.ephemeralMessage.message;
    } else if (current.viewOnceMessage?.message) {
      current = current.viewOnceMessage.message;
    } else if (current.viewOnceMessageV2?.message) {
      current = current.viewOnceMessageV2.message;
    } else if (current.documentWithCaptionMessage?.message) {
      current = current.documentWithCaptionMessage.message;
    } else {
      break;
    }
  }
  return current;
}

function extractBodyAndMedia(rawMessage) {
  const msg = unwrapMessage(rawMessage);
  if (!msg) return { body: "", mediaType: null };

  if (typeof msg.conversation === "string") {
    return { body: msg.conversation, mediaType: null };
  }
  if (msg.extendedTextMessage?.text) {
    return { body: msg.extendedTextMessage.text, mediaType: null };
  }
  if (msg.imageMessage) {
    return { body: msg.imageMessage.caption || "", mediaType: "image" };
  }
  if (msg.videoMessage) {
    return { body: msg.videoMessage.caption || "", mediaType: "video" };
  }
  if (msg.audioMessage) {
    return { body: "", mediaType: msg.audioMessage.ptt ? "voice" : "audio" };
  }
  if (msg.documentMessage) {
    return {
      body: msg.documentMessage.caption || msg.documentMessage.fileName || "",
      mediaType: "document",
    };
  }
  if (msg.stickerMessage) {
    return { body: "", mediaType: "sticker" };
  }
  if (msg.locationMessage) {
    const loc = msg.locationMessage;
    return {
      body: loc.name || loc.address || `${loc.degreesLatitude},${loc.degreesLongitude}`,
      mediaType: "location",
    };
  }
  if (msg.contactMessage) {
    return { body: msg.contactMessage.displayName || "", mediaType: "contact" };
  }
  return { body: "", mediaType: null };
}

function normalizeTimestampMs(rawTs) {
  if (rawTs == null) return Date.now();
  const numeric = typeof rawTs === "object" && typeof rawTs.toNumber === "function"
    ? rawTs.toNumber()
    : Number(rawTs);
  if (!Number.isFinite(numeric) || numeric <= 0) return Date.now();
  return numeric < 1e12 ? Math.trunc(numeric * 1000) : Math.trunc(numeric);
}

const { authDir } = parseArgs(process.argv);
if (!authDir) {
  emitStatus("disconnected", { error: "Missing --auth-dir argument for WhatsApp worker." });
  process.exit(2);
}

tightenAuthPermissions(authDir);

let sock = null;
let stopping = false;
const chatNames = new Map();

function rememberChat(jid, name) {
  if (jid && name && typeof name === "string" && name.trim()) {
    chatNames.set(jid, name.trim());
  }
}

function emitMessageRecord(record) {
  const key = record?.key;
  if (!key?.remoteJid || !key?.id) return;
  if (key.remoteJid === "status@broadcast") return;

  const { body, mediaType } = extractBodyAndMedia(record.message);
  if (!body && !mediaType) return;

  const chatJid = key.remoteJid;
  const isGroup = chatJid.endsWith("@g.us");
  const fromMe = Boolean(key.fromMe);
  const senderJid = isGroup ? (key.participant || "") : (fromMe ? (sock?.user?.id || "") : chatJid);
  const pushName = typeof record.pushName === "string" ? record.pushName.trim() : "";
  if (!isGroup && !fromMe && pushName) {
    rememberChat(chatJid, pushName);
  }
  const chatName = chatNames.get(chatJid) || (!isGroup ? pushName : "") || chatJid;
  const senderName = fromMe ? "Me" : (pushName || chatNames.get(senderJid) || senderJid);
  const timestampMs = normalizeTimestampMs(record.messageTimestamp);

  emit({
    type: "message",
    id: String(key.id),
    chat_jid: chatJid,
    chat_name: chatName,
    is_group: isGroup,
    sender_jid: senderJid,
    sender_name: senderName,
    from_me: fromMe,
    body,
    media_type: mediaType,
    timestamp_ms: timestampMs,
  });
}

async function main() {
  const { state, saveCreds } = await useMultiFileAuthState(authDir);
  let version;
  try {
    const latest = await fetchLatestBaileysVersion();
    version = latest?.version;
  } catch (err) {
    process.stderr.write(`whatsapp-bridge version lookup failed, using bundled default: ${err?.message || err}\n`);
  }

  const logger = pino({ level: "silent" });
  sock = makeWASocket({
    version,
    auth: state,
    logger,
    browser: Browsers.macOS("SwarmHub"),
    printQRInTerminal: false,
    syncFullHistory: false,
    markOnlineOnConnect: false,
  });

  sock.ev.on("creds.update", async () => {
    if (stopping) return;
    await saveCreds();
    tightenAuthPermissions(authDir);
  });

  sock.ev.on("chats.upsert", (chats) => {
    for (const chat of chats || []) {
      rememberChat(chat?.id, chat?.name || chat?.subject);
    }
  });

  sock.ev.on("contacts.upsert", (contacts) => {
    for (const contact of contacts || []) {
      rememberChat(contact?.id, contact?.name || contact?.notify);
    }
  });

  sock.ev.on("messaging-history.set", ({ chats, contacts, messages }) => {
    for (const contact of contacts || []) {
      rememberChat(contact?.id, contact?.name || contact?.notify);
    }
    for (const chat of chats || []) {
      rememberChat(chat?.id, chat?.name || chat?.subject);
    }
    for (const message of messages || []) {
      emitMessageRecord(message);
    }
  });

  sock.ev.on("messages.upsert", ({ messages }) => {
    for (const message of messages || []) {
      emitMessageRecord(message);
    }
  });

  sock.ev.on("connection.update", (update) => {
    const { connection, lastDisconnect, qr } = update;
    if (qr) {
      emit({ type: "qr", qr });
      emitStatus("pairing");
    }
    if (connection === "open") {
      const jid = sock?.user?.id || null;
      const phone = phoneFromJid(jid);
      emitStatus("connected", { jid, phone });
    } else if (connection === "close") {
      // logout() may close the socket before its promise resolves.
      if (stopping) return;
      const statusCode = lastDisconnect?.error?.output?.statusCode;
      const reason = lastDisconnect?.error?.message || `Disconnected (code ${statusCode ?? "unknown"})`;
      if (statusCode === DisconnectReason.loggedOut) {
        // Rust owns local cleanup after durable revocation.
        emitStatus("logged_out", { error: "Device was unlinked from WhatsApp." });
        process.exit(0);
      } else {
        // Exit non-zero so the Rust supervisor drives backoff reconnects cleanly.
        emitStatus("reconnecting", { error: reason });
        process.exit(1);
      }
    }
  });
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", async (rawLine) => {
  const line = rawLine.trim();
  if (!line) return;
  let cmd;
  try {
    cmd = JSON.parse(line);
  } catch (err) {
    process.stderr.write(`whatsapp-bridge invalid command JSON: ${err?.message || err}\n`);
    return;
  }

  if (cmd.cmd === "send") {
    const reqId = String(cmd.req_id || "");
    try {
      if (!sock) throw new Error("WhatsApp socket is not connected.");
      if (!cmd.owner_jid || sock.user?.id !== cmd.owner_jid) {
        throw new Error("WhatsApp sender identity changed.");
      }
      const chatJid = String(cmd.chat_jid || "");
      const options = {};
      if (typeof cmd.reply_to === "string" && cmd.reply_to.trim()) {
        const quotedKey = {
          remoteJid: chatJid,
          id: cmd.reply_to.trim(),
          fromMe: Boolean(cmd.reply_to_from_me),
        };
        if (chatJid.endsWith("@g.us")) {
          const participant =
            typeof cmd.reply_to_sender_jid === "string" && cmd.reply_to_sender_jid.trim()
              ? cmd.reply_to_sender_jid.trim()
              : quotedKey.fromMe
                ? sock.user?.id || ""
                : "";
          if (participant) {
            quotedKey.participant = participant;
          }
        }
        options.quoted = {
          key: quotedKey,
          message: {
            conversation: typeof cmd.reply_to_body === "string" ? cmd.reply_to_body : "",
          },
        };
      }
      const sent = await sock.sendMessage(chatJid, { text: String(cmd.body || "") }, options);
      emit({
        type: "send_result",
        req_id: reqId,
        ok: true,
        msg_id: sent?.key?.id || null,
        error: null,
      });
    } catch (err) {
      emit({
        type: "send_result",
        req_id: reqId,
        ok: false,
        msg_id: null,
        error: err?.message || String(err),
      });
    }
  } else if (cmd.cmd === "logout") {
    stopping = true;
    let remote_unlinked = false;
    try {
      if (sock) {
        await sock.logout();
        remote_unlinked = true;
      }
    } catch (err) {
      process.stderr.write(`whatsapp-bridge logout error: ${err?.message || err}\n`);
    }
    // Rust owns local cleanup after durable revocation.
    process.stdout.write(JSON.stringify({ type: "logout_result", remote_unlinked }) + "\n",
      () => process.exit(0));
  } else if (cmd.cmd === "stop") {
    stopping = true;
    try {
      sock?.end?.(new Error("Stopped by SwarmHub"));
    } catch {
      // Ignore close error.
    }
    emitStatus("disconnected");
    process.exit(0);
  }
});

rl.on("close", () => {
  // The supervisor also closes stdin when the remote logout deadline expires.
  stopping = true;
  try {
    sock?.end?.(new Error("Supervisor closed stdin"));
  } catch {
    // Ignore close error.
  }
  process.exit(0);
});

for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, () => {
    stopping = true;
    try {
      sock?.end?.(new Error(`Received ${signal}`));
    } catch {
      // Ignore close error.
    }
    process.exit(0);
  });
}

main().catch((err) => {
  emitStatus("disconnected", { error: err?.message || String(err) });
  process.exit(1);
});
