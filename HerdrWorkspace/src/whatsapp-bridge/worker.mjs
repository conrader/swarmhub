#!/usr/bin/env node
/**
 * SwarmHub WhatsApp Linked-Device Bridge Worker (NDJSON over stdin/stdout).
 *
 * Protocol:
 *   stdout -> Rust supervisor (one JSON object per line):
 *     {"type":"logout_result","remote_unlinked":true}
 *     {"type":"qr","qr":"..."}
 *     {"type":"pairing_code","code":"ABCD1234","phone":"48123456789","error":null}
 *     {"type":"status","status":"pairing|connected|reconnecting|disconnected|logged_out","jid":null,"phone":null,"error":null}
 *     {"type":"chat_metadata","jid":"...","name":"...","is_group":true}
 *     {"type":"message","id":"...","chat_jid":"...","chat_name":"...","is_group":false,"sender_jid":"...","sender_name":"...","from_me":false,"body":"...","media_type":null,"timestamp_ms":0,"history":false,"sender_alt_jid":null}
 *     {"type":"media","message_id":"...","chat_jid":"...","sender_jid":"...","from_me":false,"timestamp_ms":0,"media":{"kind":"image|video|audio|voice|document|sticker","mimetype":"...","file_name":null,"file_size":0,"is_voice":false,"descriptor":{...}|null}}
 *     {"type":"media_result","req_id":"...","message_id":"...","ok":true,"file_size":0,"descriptor":null,"error":null}
 *     {"type":"send_result","req_id":"...","ok":true,"msg_id":"...","error":null}
 *
 *   stdin <- Rust supervisor (one JSON object per line):
 *     {"cmd":"send","owner_jid":"...","req_id":"...","chat_jid":"...","body":"...","reply_to":"...","reply_to_sender_jid":"...","reply_to_from_me":false,"reply_to_body":"...","file_path":"...","mimetype":"...","file_name":"...","media_kind":"image|video|audio|voice|document"}
 *     {"cmd":"download_media","req_id":"...","chat_jid":"...","message_id":"...","from_me":false,"participant":null,"descriptor":{...},"dest_path":"/abs/path","max_bytes":0,"urgent":false}
 *     {"cmd":"set_config","ingest_groups":true}
 *     {"cmd":"pair","phone_number":"48123456789"}
 *     {"cmd":"logout"}
 *     {"cmd":"stop"}
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { Transform } from "node:stream";
import { pipeline } from "node:stream/promises";
import { fileURLToPath } from "node:url";

const DEFAULT_GROUP_LOOKUP_BACKOFF_MS = 60_000;
const MAX_GROUP_LOOKUP_BACKOFF_MS = 30 * 60_000;
const MAX_CONCURRENT_GROUP_LOOKUPS = 5;
const MAX_GROUP_BACKOFF_ENTRIES = 500;
export const MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024;
export const IMAGE_MIMETYPES = new Set([
  "image/jpeg",
  "image/png",
  "image/webp",
]);
export const VIDEO_MIMETYPES = new Set(["video/mp4", "video/3gpp"]);
export const AUDIO_MIMETYPES = new Set([
  "audio/mpeg",
  "audio/mp4",
  "audio/ogg",
  "audio/aac",
  "audio/amr",
]);
const MEDIA_HOST_PREFIX = "https://mmg.whatsapp.net/";
const MEDIA_DOWNLOAD_TIMEOUT_MS = 90_000;
const MEDIA_REFRESH_TIMEOUT_MS = 30_000;
const MAX_CONCURRENT_DOWNLOADS = 3;
// WhatsApp answers these when the stored link expired; the phone can upload the file again.
const MEDIA_REFRESH_STATUS = new Set([403, 404, 410]);
const MEDIA_MESSAGE_KINDS = {
  imageMessage: "image",
  videoMessage: "video",
  ptvMessage: "video",
  audioMessage: "audio",
  documentMessage: "document",
  stickerMessage: "sticker",
};

export function parseBoolFlag(raw, defaultValue = true) {
  if (raw == null || raw === "") return defaultValue;
  const normalized = String(raw).trim().toLowerCase();
  if (["0", "false", "no", "off"].includes(normalized)) return false;
  if (["1", "true", "yes", "on"].includes(normalized)) return true;
  return defaultValue;
}

export function parseArgs(argv, env = process.env) {
  const args = {
    authDir: env.WA_AUTH_DIR || "",
    accountId: env.WA_ACCOUNT_ID || "",
    ingestGroups: parseBoolFlag(env.WA_INGEST_GROUPS, true),
  };
  for (let i = 2; i < argv.length; i += 1) {
    if (argv[i] === "--auth-dir" && argv[i + 1]) {
      args.authDir = argv[++i];
    } else if (argv[i] === "--account-id" && argv[i + 1]) {
      args.accountId = argv[++i];
    } else if (argv[i] === "--ingest-groups" && argv[i + 1]) {
      args.ingestGroups = parseBoolFlag(argv[++i], true);
    }
  }
  return args;
}

export function normalizeChatName(jid, rawName) {
  if (!jid || typeof jid !== "string" || !rawName || typeof rawName !== "string") {
    return null;
  }
  const trimmedJid = jid.trim();
  const trimmedName = rawName.trim();
  if (!trimmedJid || !trimmedName) return null;
  if (trimmedName.toLowerCase() === trimmedJid.toLowerCase()) return null;
  return trimmedName;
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

export function phoneFromJid(jid) {
  if (!jid || typeof jid !== "string") return null;
  const userPart = jid.split("@")[0] || "";
  const digits = userPart.split(":")[0].replace(/\D/g, "");
  return digits ? `+${digits}` : null;
}

/** Digits of an E.164 number (country code first, no "+"), or null. */
export function pairingDigits(raw) {
  if (typeof raw !== "string") return null;
  const digits = raw.trim().replace(/^\+/, "");
  return /^[1-9]\d{7,14}$/.test(digits) ? digits : null;
}

/**
 * A pairing code that was asked for and never typed on the phone leaves `me` in the credentials without the phone's
 * signature (`account`). WhatsApp refuses a login with those, so they must not be used again.
 */
export function isUnfinishedCodePairing(creds) {
  return Boolean(creds?.me?.id && creds?.pairingCode && !creds?.account);
}

/**
 * Asks for pairing codes. WhatsApp takes the request only once the pairing connection is open, which the first QR
 * shows; a request that comes earlier waits for it.
 */
export function createPairing({ emit, getSock, prepare = () => {} }) {
  let ready = false;
  let waiting = null;

  async function ask(phone) {
    try {
      const sock = getSock();
      if (!sock || typeof sock.requestPairingCode !== "function") {
        throw new Error("WhatsApp pairing is not running.");
      }
      if (sock.authState?.creds?.account) {
        throw new Error("This account is already linked.");
      }
      prepare();
      const code = await sock.requestPairingCode(phone);
      if (!code) throw new Error("WhatsApp gave no pairing code.");
      emit({ type: "pairing_code", code: String(code), phone, error: null });
    } catch (err) {
      emit({ type: "pairing_code", code: null, phone, error: err?.message || String(err) });
    }
  }

  return {
    request(rawPhone) {
      const phone = pairingDigits(rawPhone);
      if (!phone) {
        emit({
          type: "pairing_code",
          code: null,
          phone: null,
          error: "Enter the phone number with its country code, digits only.",
        });
        return Promise.resolve();
      }
      if (!ready) {
        waiting = phone;
        return Promise.resolve();
      }
      return ask(phone);
    },
    onQr() {
      ready = true;
      const phone = waiting;
      waiting = null;
      return phone ? ask(phone) : Promise.resolve();
    },
  };
}

function unwrapMessage(message) {
  let current = message;
  let viewOnce = false;
  for (let depth = 0; depth < 6 && current; depth += 1) {
    const once =
      current.viewOnceMessage?.message ||
      current.viewOnceMessageV2?.message ||
      current.viewOnceMessageV2Extension?.message;
    if (current.ephemeralMessage?.message) {
      current = current.ephemeralMessage.message;
    } else if (once) {
      viewOnce = true;
      current = once;
    } else if (current.documentWithCaptionMessage?.message) {
      current = current.documentWithCaptionMessage.message;
    } else {
      break;
    }
  }
  return { msg: current, viewOnce };
}

export function extractBodyAndMedia(rawMessage) {
  const { msg } = unwrapMessage(rawMessage);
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
  if (msg.ptvMessage) {
    return { body: msg.ptvMessage.caption || "", mediaType: "video" };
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

function toBase64(value) {
  if (value == null) return null;
  if (typeof value === "string") {
    const text = value.replace(/^data:;base64,/, "");
    return /^[A-Za-z0-9+/]+={0,2}$/.test(text) ? text : null;
  }
  if (value instanceof Uint8Array) {
    return value.length > 0 ? Buffer.from(value).toString("base64") : null;
  }
  if (Array.isArray(value?.data)) {
    return value.data.length > 0 ? Buffer.from(value.data).toString("base64") : null;
  }
  return null;
}

function toByteCount(value) {
  if (value == null) return null;
  const numeric = typeof value === "object" && typeof value.toNumber === "function"
    ? value.toNumber()
    : Number(value);
  return Number.isSafeInteger(numeric) && numeric >= 0 ? numeric : null;
}

function cleanText(value, maxChars) {
  if (typeof value !== "string") return null;
  // eslint-disable-next-line no-control-regex
  const text = value.replace(/[\u0000-\u001f\u007f]/g, "").trim().slice(0, maxChars);
  return text || null;
}

function isSafeMediaUrl(url) {
  if (typeof url !== "string" || !url.startsWith(MEDIA_HOST_PREFIX)) return false;
  try {
    return new URL(url).origin === "https://mmg.whatsapp.net";
  } catch {
    return false;
  }
}

function isSafeDirectPath(directPath) {
  return (
    typeof directPath === "string" &&
    directPath.startsWith("/") &&
    !directPath.startsWith("//") &&
    !directPath.startsWith("/\\")
  );
}

/**
 * The least that is needed to download the file later. The sender chooses `url` and `directPath`,
 * so only WhatsApp's own media host is kept.
 */
export function buildMediaDescriptor(messageType, media) {
  const mediaKey = toBase64(media?.mediaKey);
  const url = isSafeMediaUrl(media?.url) ? media.url : null;
  const directPath = isSafeDirectPath(media?.directPath) ? media.directPath : null;
  if (!mediaKey || (!url && !directPath)) return null;
  return {
    message_type: messageType === "ptvMessage" ? "videoMessage" : messageType,
    url,
    direct_path: directPath,
    media_key: mediaKey,
    file_sha256: toBase64(media.fileSha256),
    file_enc_sha256: toBase64(media.fileEncSha256),
    file_length: toByteCount(media.fileLength),
    mimetype: cleanText(media.mimetype, 120),
  };
}

export function extractMediaInfo(rawMessage) {
  const { msg, viewOnce } = unwrapMessage(rawMessage);
  if (!msg) return null;
  for (const [messageType, kind] of Object.entries(MEDIA_MESSAGE_KINDS)) {
    const media = msg[messageType];
    if (!media || typeof media !== "object") continue;
    const isVoice = messageType === "audioMessage" && Boolean(media.ptt);
    return {
      kind: isVoice ? "voice" : kind,
      mimetype: cleanText(media.mimetype, 120),
      file_name: cleanText(media.fileName, 255),
      file_size: toByteCount(media.fileLength),
      is_voice: isVoice,
      // The sender asked that a view-once file is not kept.
      descriptor: viewOnce || media.viewOnce ? null : buildMediaDescriptor(messageType, media),
    };
  }
  return null;
}

function buildDownloadMessage(cmd) {
  const descriptor = cmd?.descriptor;
  const messageType = descriptor?.message_type;
  if (!Object.hasOwn(MEDIA_MESSAGE_KINDS, String(messageType))) {
    throw new Error("Unsupported WhatsApp media type.");
  }
  const clean = buildMediaDescriptor(messageType, {
    url: descriptor.url,
    directPath: descriptor.direct_path,
    mediaKey: descriptor.media_key,
    fileSha256: descriptor.file_sha256,
    fileEncSha256: descriptor.file_enc_sha256,
    fileLength: descriptor.file_length,
    mimetype: descriptor.mimetype,
  });
  if (!clean) throw new Error("Incomplete WhatsApp media details.");
  const bytes = (text) => (text ? Buffer.from(text, "base64") : undefined);
  const key = {
    remoteJid: String(cmd.chat_jid || ""),
    id: String(cmd.message_id || ""),
    fromMe: Boolean(cmd.from_me),
  };
  if (typeof cmd.participant === "string" && cmd.participant.trim()) {
    key.participant = cmd.participant.trim();
  }
  const finalUrl = clean.url || `${MEDIA_HOST_PREFIX.slice(0, -1)}${clean.direct_path}`;
  if (!isSafeMediaUrl(finalUrl)) {
    throw new Error("Refused non-WhatsApp media host.");
  }
  return {
    key,
    message: {
      [clean.message_type]: {
        url: finalUrl,
        directPath: clean.direct_path || undefined,
        mediaKey: bytes(clean.media_key),
        fileSha256: bytes(clean.file_sha256),
        fileEncSha256: bytes(clean.file_enc_sha256),
        fileLength: clean.file_length ?? undefined,
        mimetype: clean.mimetype || undefined,
      },
    },
  };
}

function mediaErrorStatus(err) {
  return Number(
    err?.response?.status ?? err?.output?.statusCode ?? err?.statusCode ?? err?.status ?? 0,
  );
}

function withTimeout(promise, timeoutMs, message) {
  let timer;
  const deadline = new Promise((_resolve, reject) => {
    timer = setTimeout(() => reject(new Error(message)), timeoutMs);
  });
  return Promise.race([promise, deadline]).finally(() => clearTimeout(timer));
}

async function streamMediaToFile(message, { downloadMediaMessage, tmpPath, maxBytes, timeoutMs }) {
  const media = Object.values(message.message)[0];
  const abort = new AbortController();
  const timedOut = new Error("WhatsApp media download timed out.");
  const timer = setTimeout(() => abort.abort(timedOut), timeoutMs);
  const hash = crypto.createHash("sha256");
  let size = 0;
  try {
    const stream = await downloadMediaMessage(message, "stream", {
      options: { signal: abort.signal },
    });
    const meter = new Transform({
      transform(chunk, _encoding, callback) {
        size += chunk.length;
        if (size > maxBytes) {
          callback(new Error(`WhatsApp media exceeds the ${maxBytes} byte limit.`));
          return;
        }
        hash.update(chunk);
        callback(null, chunk);
      },
    });
    await pipeline(
      stream,
      meter,
      fs.createWriteStream(tmpPath, { flags: "wx", mode: 0o600 }),
      { signal: abort.signal },
    );
  } catch (err) {
    throw abort.signal.aborted ? timedOut : err;
  } finally {
    clearTimeout(timer);
    // Closes the connection of a download that stopped early.
    abort.abort();
  }
  if (size === 0) throw new Error("WhatsApp media is empty.");
  if (media.fileSha256 && !hash.digest().equals(Buffer.from(media.fileSha256))) {
    throw new Error("WhatsApp media checksum does not match.");
  }
  return size;
}

/** Downloads one media file to `dest_path`; asks the phone for a fresh link when the old one expired. */
export async function executeDownloadCommand(
  cmd,
  {
    sock,
    emit,
    downloadMediaMessage,
    timeoutMs = MEDIA_DOWNLOAD_TIMEOUT_MS,
    refreshTimeoutMs = MEDIA_REFRESH_TIMEOUT_MS,
  },
) {
  const result = {
    type: "media_result",
    req_id: String(cmd?.req_id || ""),
    message_id: String(cmd?.message_id || ""),
  };
  let tmpPath = null;
  try {
    if (!sock || typeof downloadMediaMessage !== "function") {
      throw new Error("WhatsApp socket is not connected.");
    }
    const destPath = cmd.dest_path;
    if (typeof destPath !== "string" || destPath.includes("\0") || !path.isAbsolute(destPath)) {
      throw new Error("Invalid media dest_path.");
    }
    const requested = Number(cmd.max_bytes);
    const maxBytes = requested > 0 ? Math.min(requested, MAX_ATTACHMENT_BYTES) : MAX_ATTACHMENT_BYTES;
    let message = buildDownloadMessage(cmd);
    const [originalMessageType, originalMedia] = Object.entries(message.message)[0];
    let refreshedDescriptor = null;
    const partPath = `${destPath}.${crypto.randomBytes(6).toString("hex")}.part`;
    tmpPath = partPath;
    const download = () =>
      streamMediaToFile(message, { downloadMediaMessage, tmpPath: partPath, maxBytes, timeoutMs });
    let size;
    try {
      size = await download();
    } catch (err) {
      if (!MEDIA_REFRESH_STATUS.has(mediaErrorStatus(err)) || typeof sock.updateMediaMessage !== "function") {
        throw err;
      }
      const updated = await withTimeout(
        sock.updateMediaMessage(message),
        refreshTimeoutMs,
        "The WhatsApp link expired and the phone did not upload the file again.",
      );
      const updatedMedia = updated?.message?.[originalMessageType];
      if (!updatedMedia || typeof updatedMedia !== "object") {
        throw new Error("Refreshed WhatsApp media message was malformed.");
      }
      refreshedDescriptor = buildMediaDescriptor(originalMessageType, {
        ...updatedMedia,
        fileSha256: originalMedia.fileSha256 ?? updatedMedia.fileSha256,
      });
      if (!refreshedDescriptor) {
        throw new Error("Refreshed WhatsApp media link failed host validation.");
      }
      message = buildDownloadMessage({ ...cmd, descriptor: refreshedDescriptor });
      fs.rmSync(partPath, { force: true });
      size = await download();
    }
    fs.renameSync(partPath, destPath);
    tmpPath = null;
    emit({
      ...result,
      ok: true,
      file_size: size,
      descriptor: refreshedDescriptor,
      error: null,
    });
  } catch (err) {
    if (tmpPath) fs.rmSync(tmpPath, { force: true });
    emit({
      ...result,
      ok: false,
      file_size: null,
      descriptor: null,
      error: (err?.message || String(err)).slice(0, 240),
    });
  }
}

/** Runs at most `limit` tasks at once. An urgent task goes to the front of the queue. */
export function createTaskQueue(limit = MAX_CONCURRENT_DOWNLOADS) {
  const waiting = [];
  let active = 0;
  const next = () => {
    while (active < limit && waiting.length > 0) {
      const { task, done } = waiting.shift();
      active += 1;
      Promise.resolve()
        .then(task)
        .catch(() => {})
        .finally(() => {
          active -= 1;
          done();
          next();
        });
    }
  };
  return (task, { urgent = false } = {}) =>
    new Promise((done) => {
      waiting[urgent ? "unshift" : "push"]({ task, done });
      next();
    });
}

function normalizeTimestampMs(rawTs) {
  if (rawTs == null) return Date.now();
  const numeric = typeof rawTs === "object" && typeof rawTs.toNumber === "function"
    ? rawTs.toNumber()
    : Number(rawTs);
  if (!Number.isFinite(numeric) || numeric <= 0) return Date.now();
  return numeric < 1e12 ? Math.trunc(numeric * 1000) : Math.trunc(numeric);
}

export function buildSendMessageContent(cmd) {
  const hasFilePath = typeof cmd?.file_path === "string" && cmd.file_path.trim().length > 0;
  if (!hasFilePath) {
    const body = typeof cmd?.body === "string" ? cmd.body : "";
    if (!body.trim()) {
      throw new Error("Message body or file_path is required.");
    }
    return { text: body };
  }

  const filePath = cmd.file_path;
  if (filePath.includes("\0")) {
    throw new Error("Invalid attachment file_path.");
  }
  let stat;
  try {
    stat = fs.lstatSync(filePath);
  } catch (err) {
    throw new Error(`Attachment file not accessible: ${err?.message || err}`);
  }
  if (stat.isSymbolicLink() || !stat.isFile()) {
    throw new Error("Attachment file_path must point to a regular file.");
  }
  if (stat.size <= 0) {
    throw new Error("Attachment file is empty (0 bytes).");
  }
  if (stat.size > MAX_ATTACHMENT_BYTES) {
    throw new Error("Attachment file exceeds the 25 MiB limit.");
  }

  const mimetype =
    typeof cmd.mimetype === "string" && cmd.mimetype.trim()
      ? cmd.mimetype.trim().toLowerCase()
      : "application/octet-stream";
  const fileName =
    typeof cmd.file_name === "string" && cmd.file_name.trim()
      ? cmd.file_name.trim()
      : path.basename(filePath);
  const caption =
    typeof cmd.body === "string" && cmd.body.trim().length > 0
      ? cmd.body
      : undefined;
  const baseMimetype = mimetype.split(";")[0].trim();
  if (cmd.media_kind === "voice" || cmd.media_kind === "audio") {
    if (caption !== undefined) {
      throw new Error("WhatsApp audio cannot carry a caption.");
    }
    if (cmd.media_kind === "voice") {
      if (baseMimetype !== "audio/ogg") {
        throw new Error("A WhatsApp voice note must be an OGG/Opus file.");
      }
      return { audio: { url: filePath }, mimetype: "audio/ogg; codecs=opus", ptt: true };
    }
    if (AUDIO_MIMETYPES.has(baseMimetype)) {
      return { audio: { url: filePath }, mimetype };
    }
  }
  if (cmd.media_kind === "video" && VIDEO_MIMETYPES.has(baseMimetype)) {
    const content = { video: { url: filePath }, mimetype };
    if (caption !== undefined) {
      content.caption = caption;
    }
    return content;
  }
  const sendAsDocument =
    cmd.media_kind === "document" ||
    cmd.send_as_document === true ||
    !IMAGE_MIMETYPES.has(mimetype);

  // Pass `{ url: filePath }` so Baileys streams straight from disk without double-encoding.
  if (!sendAsDocument) {
    const content = {
      image: { url: filePath },
      mimetype,
    };
    if (caption !== undefined) {
      content.caption = caption;
    }
    return content;
  }

  const content = {
    document: { url: filePath },
    mimetype,
    fileName,
  };
  if (caption !== undefined) {
    content.caption = caption;
  }
  return content;
}

export function buildSendOptions(cmd, ownerJid) {
  const chatJid = String(cmd?.chat_jid || "");
  const options = {};
  if (typeof cmd?.reply_to === "string" && cmd.reply_to.trim()) {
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
            ? ownerJid || ""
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
  return options;
}

export async function executeSendCommand(cmd, { sock, emit }) {
  const reqId = String(cmd?.req_id || "");
  try {
    if (!sock) throw new Error("WhatsApp socket is not connected.");
    if (!cmd.owner_jid || sock.user?.id !== cmd.owner_jid) {
      throw new Error("WhatsApp sender identity changed.");
    }
    const chatJid = String(cmd.chat_jid || "").trim();
    if (!chatJid) {
      throw new Error("Missing destination chat_jid.");
    }
    const content = buildSendMessageContent(cmd);
    const options = buildSendOptions(cmd, sock.user?.id || "");
    const sent = await sock.sendMessage(chatJid, content, options);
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
}

export function createBridgeController({
  emit,
  getSock,
  ingestGroups = true,
  logError = (line) => process.stderr.write(`${line}\n`),
  now = () => Date.now(),
  baseBackoffMs = DEFAULT_GROUP_LOOKUP_BACKOFF_MS,
  maxBackoffMs = MAX_GROUP_LOOKUP_BACKOFF_MS,
  maxConcurrentLookups = MAX_CONCURRENT_GROUP_LOOKUPS,
  maxBackoffEntries = MAX_GROUP_BACKOFF_ENTRIES,
}) {
  let ingestGroupsEnabled = Boolean(ingestGroups);
  let connected = false;
  let stopping = false;
  let participatingSyncPromise = null;

  const chatNames = new Map();
  const emittableChats = new Map();
  const emittedChatNames = new Map();
  const groupLookupInFlight = new Map();
  const groupLookupBackoff = new Map();

  function rememberChat(jid, rawName) {
    const name = normalizeChatName(jid, rawName);
    if (!name) return false;
    const trimmedJid = jid.trim();
    if (chatNames.get(trimmedJid) === name) return false;
    chatNames.set(trimmedJid, name);
    return true;
  }

  function emitChatMetadata(jid, rawName, isGroupHint = false) {
    if (!jid || typeof jid !== "string") return false;
    const trimmedJid = jid.trim();
    if (!trimmedJid || trimmedJid === "status@broadcast") return false;
    const isGroup = Boolean(isGroupHint) || trimmedJid.endsWith("@g.us");
    const name = normalizeChatName(trimmedJid, rawName);
    if (!name) return false;
    if (isGroup && !ingestGroupsEnabled) return false;
    chatNames.set(trimmedJid, name);
    emittableChats.set(trimmedJid, { name, isGroup });
    if (!connected || stopping) return false;
    if (emittedChatNames.get(trimmedJid) === name) return false;
    emittedChatNames.set(trimmedJid, name);
    emit({
      type: "chat_metadata",
      jid: trimmedJid,
      name,
      is_group: isGroup,
    });
    return true;
  }

  function flushCachedChatMetadata() {
    for (const [jid, entry] of emittableChats.entries()) {
      emitChatMetadata(jid, entry.name, entry.isGroup);
    }
  }

  function recordLookupFailure(jid) {
    const prev = groupLookupBackoff.get(jid);
    const failures = (prev?.failures || 0) + 1;
    const delayMs = Math.min(maxBackoffMs, baseBackoffMs * 2 ** (failures - 1));
    groupLookupBackoff.set(jid, { untilMs: now() + delayMs, failures });
    if (groupLookupBackoff.size > maxBackoffEntries) {
      const oldestKey = groupLookupBackoff.keys().next().value;
      if (oldestKey !== undefined) {
        groupLookupBackoff.delete(oldestKey);
      }
    }
  }

  function syncParticipatingGroups() {
    if (!ingestGroupsEnabled || !connected || stopping) return Promise.resolve();
    const sock = getSock();
    if (!sock || typeof sock.groupFetchAllParticipating !== "function") {
      return Promise.resolve();
    }
    if (participatingSyncPromise) return participatingSyncPromise;
    participatingSyncPromise = (async () => {
      try {
        const groups = await sock.groupFetchAllParticipating();
        if (stopping || !ingestGroupsEnabled) return;
        const entries = groups instanceof Map
          ? Array.from(groups.entries())
          : Array.isArray(groups)
            ? groups.map((g) => [g?.id, g])
            : Object.entries(groups || {});
        for (const [key, meta] of entries) {
          const jid = typeof meta?.id === "string" && meta.id.trim()
            ? meta.id.trim()
            : typeof key === "string"
              ? key.trim()
              : "";
          const rawSubject = meta?.subject || meta?.name;
          const subject = normalizeChatName(jid, rawSubject);
          if (jid && jid.endsWith("@g.us") && subject) {
            groupLookupBackoff.delete(jid);
            emitChatMetadata(jid, subject, true);
          }
        }
      } catch (err) {
        logError(`whatsapp-bridge groupFetchAllParticipating error: ${err?.message || err}`);
      } finally {
        participatingSyncPromise = null;
      }
    })();
    return participatingSyncPromise;
  }

  function maybeResolveGroupSubject(chatJid) {
    if (!ingestGroupsEnabled || !connected || stopping) return null;
    if (!chatJid || !chatJid.endsWith("@g.us")) return null;
    if (chatNames.has(chatJid)) return null;
    if (groupLookupInFlight.has(chatJid)) return groupLookupInFlight.get(chatJid);
    if (groupLookupInFlight.size >= maxConcurrentLookups) return null;
    const backoff = groupLookupBackoff.get(chatJid);
    if (backoff && now() < backoff.untilMs) return null;
    const sock = getSock();
    if (!sock || typeof sock.groupMetadata !== "function") return null;

    const task = (async () => {
      try {
        const meta = await sock.groupMetadata(chatJid);
        if (stopping || !ingestGroupsEnabled) return;
        const subject = normalizeChatName(chatJid, meta?.subject || meta?.name);
        if (subject) {
          groupLookupBackoff.delete(chatJid);
          emitChatMetadata(chatJid, subject, true);
        } else {
          recordLookupFailure(chatJid);
        }
      } catch (err) {
        recordLookupFailure(chatJid);
        logError(`whatsapp-bridge groupMetadata(${chatJid}) error: ${err?.message || err}`);
      } finally {
        groupLookupInFlight.delete(chatJid);
      }
    })();
    groupLookupInFlight.set(chatJid, task);
    return task;
  }

  function handleChatsEvent(chats) {
    for (const chat of chats || []) {
      const jid = typeof chat?.id === "string" ? chat.id.trim() : "";
      const rawName = chat?.subject || chat?.name;
      if (!jid || !rawName) continue;
      const name = normalizeChatName(jid, rawName);
      if (!name) continue;
      const isGroup = jid.endsWith("@g.us");
      if (isGroup) {
        groupLookupBackoff.delete(jid);
      }
      emitChatMetadata(jid, name, isGroup);
    }
  }

  function handleGroupsEvent(groups) {
    for (const group of groups || []) {
      const jid = typeof group?.id === "string" ? group.id.trim() : "";
      const rawSubject = group?.subject || group?.name;
      if (!jid || !rawSubject) continue;
      const subject = normalizeChatName(jid, rawSubject);
      if (!subject) continue;
      groupLookupBackoff.delete(jid);
      emitChatMetadata(jid, subject, true);
    }
  }

  function handleContactsEvent(contacts) {
    for (const contact of contacts || []) {
      rememberChat(contact?.id, contact?.name || contact?.notify);
    }
  }

  function emitMessageRecord(record, { resolveGroupSubject = false, history = false } = {}) {
    const key = record?.key;
    if (!key?.remoteJid || !key?.id) return;
    if (key.remoteJid === "status@broadcast") return;

    const { body, mediaType } = extractBodyAndMedia(record.message);
    if (!body && !mediaType) return;

    const sock = getSock();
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
    // Newer Baileys releases name the phone number beside an "@lid" sender, and the other way round.
    const altJid = isGroup
      ? key.participantAlt || key.participantPn
      : key.remoteJidAlt || key.senderPn;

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
      history,
      sender_alt_jid: !fromMe && typeof altJid === "string" && altJid ? altJid : null,
    });
    // After the message, so that the server already knows which message the file belongs to.
    const media = extractMediaInfo(record.message);
    if (media) {
      emit({
        type: "media",
        message_id: String(key.id),
        chat_jid: chatJid,
        sender_jid: senderJid,
        from_me: fromMe,
        timestamp_ms: timestampMs,
        media,
      });
    }

    if (resolveGroupSubject && isGroup && !chatNames.has(chatJid)) {
      maybeResolveGroupSubject(chatJid);
    }
  }

  function handleMessagingHistorySet({ chats, contacts, messages } = {}) {
    handleContactsEvent(contacts);
    handleChatsEvent(chats);
    for (const message of messages || []) {
      emitMessageRecord(message, { resolveGroupSubject: false, history: true });
    }
  }

  function handleMessagesUpsert({ messages } = {}) {
    for (const message of messages || []) {
      emitMessageRecord(message, { resolveGroupSubject: true });
    }
  }

  function onConnectionOpen({ jid, phone }) {
    emit({ type: "status", status: "connected", jid, phone, error: null });
    connected = true;
    flushCachedChatMetadata();
    return syncParticipatingGroups();
  }

  function onConnectionClose() {
    connected = false;
  }

  function setIngestGroups(enabled) {
    const next = Boolean(enabled);
    const wasEnabled = ingestGroupsEnabled;
    ingestGroupsEnabled = next;
    if (next && !wasEnabled && connected && !stopping) {
      flushCachedChatMetadata();
      return syncParticipatingGroups();
    }
    return Promise.resolve();
  }

  function setStopping(value) {
    stopping = Boolean(value);
  }

  function attachSocketEvents(sock) {
    sock.ev.on("chats.upsert", handleChatsEvent);
    sock.ev.on("chats.update", handleChatsEvent);
    sock.ev.on("groups.upsert", handleGroupsEvent);
    sock.ev.on("groups.update", handleGroupsEvent);
    sock.ev.on("contacts.upsert", handleContactsEvent);
    sock.ev.on("messaging-history.set", handleMessagingHistorySet);
    sock.ev.on("messages.upsert", handleMessagesUpsert);
  }

  async function waitForPending() {
    const pending = [];
    if (participatingSyncPromise) pending.push(participatingSyncPromise);
    for (const task of groupLookupInFlight.values()) pending.push(task);
    await Promise.allSettled(pending);
  }

  return {
    chatNames,
    rememberChat,
    emitChatMetadata,
    syncParticipatingGroups,
    maybeResolveGroupSubject,
    handleChatsEvent,
    handleGroupsEvent,
    handleContactsEvent,
    handleMessagingHistorySet,
    handleMessagesUpsert,
    emitMessageRecord,
    onConnectionOpen,
    onConnectionClose,
    setIngestGroups,
    setStopping,
    attachSocketEvents,
    waitForPending,
  };
}

function runCli() {
  // Ensure all credential files written by Baileys are owner-only (0600/0700).
  try {
    process.umask(0o077);
  } catch {
    // Ignore on platforms where umask is unavailable.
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

  const { authDir, ingestGroups } = parseArgs(process.argv);
  if (!authDir) {
    emitStatus("disconnected", { error: "Missing --auth-dir argument for WhatsApp worker." });
    process.exit(2);
  }

  tightenAuthPermissions(authDir);

  let sock = null;
  let stopping = false;
  let downloadMediaMessage = null;
  const queueDownload = createTaskQueue();
  const controller = createBridgeController({
    emit,
    getSock: () => sock,
    ingestGroups,
  });

  // WhatsApp shows the code only for a browser it knows. Baileys reads this same array when a code is asked for, so
  // the QR keeps "SwarmHub" and only a code request goes out as Chrome.
  let browser = null;
  const pairing = createPairing({
    emit,
    getSock: () => sock,
    prepare: () => {
      if (browser) browser[1] = "Chrome";
    },
  });

  async function main() {
    const [baileysModule, pinoModule] = await Promise.all([
      import("@whiskeysockets/baileys"),
      import("pino"),
    ]);
    const makeWASocket = baileysModule.default;
    downloadMediaMessage = baileysModule.downloadMediaMessage;
    const {
      Browsers,
      DisconnectReason,
      fetchLatestBaileysVersion,
      useMultiFileAuthState,
    } = baileysModule;
    const pino = pinoModule.default;

    let { state, saveCreds } = await useMultiFileAuthState(authDir);
    if (isUnfinishedCodePairing(state.creds)) {
      for (const entry of fs.readdirSync(authDir, { withFileTypes: true })) {
        if (entry.isFile()) fs.unlinkSync(path.join(authDir, entry.name));
      }
      ({ state, saveCreds } = await useMultiFileAuthState(authDir));
    }
    let version;
    try {
      const latest = await fetchLatestBaileysVersion();
      version = latest?.version;
    } catch (err) {
      process.stderr.write(`whatsapp-bridge version lookup failed, using bundled default: ${err?.message || err}\n`);
    }

    const logger = pino({ level: "silent" });
    browser = [...Browsers.macOS("SwarmHub")];
    sock = makeWASocket({
      version,
      auth: state,
      logger,
      browser,
      printQRInTerminal: false,
      syncFullHistory: false,
      markOnlineOnConnect: false,
    });

    sock.ev.on("creds.update", async () => {
      if (stopping) return;
      await saveCreds();
      tightenAuthPermissions(authDir);
    });

    controller.attachSocketEvents(sock);

    sock.ev.on("connection.update", (update) => {
      const { connection, lastDisconnect, qr } = update;
      if (qr) {
        emit({ type: "qr", qr });
        emitStatus("pairing");
        void pairing.onQr();
      }
      if (connection === "open") {
        const jid = sock?.user?.id || null;
        const phone = phoneFromJid(jid);
        controller.onConnectionOpen({ jid, phone });
      } else if (connection === "close") {
        controller.onConnectionClose();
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
      await executeSendCommand(cmd, { sock, emit });
    } else if (cmd.cmd === "download_media") {
      await queueDownload(() => executeDownloadCommand(cmd, { sock, emit, downloadMediaMessage }), {
        urgent: cmd.urgent === true,
      });
    } else if (cmd.cmd === "set_config") {
      if (typeof cmd.ingest_groups === "boolean") {
        controller.setIngestGroups(cmd.ingest_groups);
      }
    } else if (cmd.cmd === "pair") {
      await pairing.request(cmd.phone_number);
    } else if (cmd.cmd === "logout") {
      stopping = true;
      controller.setStopping(true);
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
      controller.setStopping(true);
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
    controller.setStopping(true);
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
      controller.setStopping(true);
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
}

function isMainModule() {
  if (!process.argv[1]) return false;
  try {
    return fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
  }
}

if (isMainModule()) {
  runCli();
}
