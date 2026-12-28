import test from "node:test";
import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { Readable } from "node:stream";
import {
  buildMediaDescriptor,
  buildSendMessageContent,
  createBridgeController,
  createPairing,
  createTaskQueue,
  executeDownloadCommand,
  executeSendCommand,
  extractMediaInfo,
  isUnfinishedCodePairing,
  normalizeChatName,
  parseArgs,
} from "./worker.mjs";

function makeFakeSock({ participating = {}, metadataByJid = {} } = {}) {
  const handlers = new Map();
  let fetchAllCalls = 0;
  const metadataCalls = [];
  const sock = {
    user: { id: "48111222333:1@s.whatsapp.net" },
    ev: {
      on(event, fn) {
        if (!handlers.has(event)) handlers.set(event, []);
        handlers.get(event).push(fn);
      },
      emit(event, payload) {
        for (const fn of handlers.get(event) || []) {
          fn(payload);
        }
      },
    },
    async groupFetchAllParticipating() {
      fetchAllCalls += 1;
      if (typeof participating === "function") return participating();
      return participating;
    },
    async groupMetadata(jid) {
      metadataCalls.push(jid);
      if (typeof metadataByJid === "function") return metadataByJid(jid);
      if (metadataByJid[jid] instanceof Error) throw metadataByJid[jid];
      return metadataByJid[jid];
    },
  };
  return {
    sock,
    getFetchAllCalls: () => fetchAllCalls,
    metadataCalls,
  };
}

test("parseArgs and normalizeChatName handle ingest-groups and raw JIDs", () => {
  assert.deepEqual(
    parseArgs(["node", "worker.mjs", "--auth-dir", "/tmp/a", "--account-id", "acc1", "--ingest-groups", "0"], {}),
    { authDir: "/tmp/a", accountId: "acc1", ingestGroups: false },
  );
  assert.equal(
    parseArgs(["node", "worker.mjs"], { WA_INGEST_GROUPS: "false" }).ingestGroups,
    false,
  );
  assert.equal(
    parseArgs(["node", "worker.mjs"], {}).ingestGroups,
    true,
  );
  assert.equal(normalizeChatName("120363000000000105@g.us", "120363000000000105@g.us"), null);
  assert.equal(normalizeChatName("120363000000000105@g.us", "  studio.example  "), "studio.example");
});

test("connection open fetches participating groups and emits chat_metadata after connected", async () => {
  const events = [];
  const { sock, getFetchAllCalls } = makeFakeSock({
    participating: {
      "120363000000000105@g.us": {
        id: "120363000000000105@g.us",
        subject: "studio.example",
      },
      "120363000000000000@g.us": {
        id: "120363000000000000@g.us",
        subject: "120363000000000000@g.us", // raw JID should be ignored
      },
    },
  });
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: true,
    logError: () => {},
  });
  controller.attachSocketEvents(sock);

  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });

  assert.equal(getFetchAllCalls(), 1);
  assert.deepEqual(events, [
    {
      type: "status",
      status: "connected",
      jid: "48111222333:1@s.whatsapp.net",
      phone: "+48111222333",
      error: null,
    },
    {
      type: "chat_metadata",
      jid: "120363000000000105@g.us",
      name: "studio.example",
      is_group: true,
    },
  ]);

  // Subsequent incoming message uses cached group subject immediately.
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: {
          remoteJid: "120363000000000105@g.us",
          id: "m1",
          fromMe: false,
          participant: "48500111222@s.whatsapp.net",
        },
        pushName: "Konrad",
        message: { conversation: "REF\n0000000123" },
        messageTimestamp: 1700000000,
      },
    ],
  });
  assert.equal(events[2].type, "message");
  assert.equal(events[2].chat_name, "studio.example");
});

test("groupFetchAllParticipating failure is safely caught", async () => {
  const events = [];
  const errors = [];
  const { sock } = makeFakeSock({
    participating: () => Promise.reject(new Error("rate limited")),
  });
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: true,
    logError: (msg) => errors.push(msg),
  });

  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });

  assert.equal(events.length, 1);
  assert.equal(events[0].status, "connected");
  assert.equal(errors.length, 1);
  assert.match(errors[0], /rate limited/);
});

test("ingestGroups=false skips participating group fetch until enabled", async () => {
  const events = [];
  const { sock, getFetchAllCalls, metadataCalls } = makeFakeSock({
    participating: {
      "120363000000000105@g.us": { id: "120363000000000105@g.us", subject: "studio.example" },
    },
    metadataByJid: {
      "120363999999999999@g.us": { id: "120363999999999999@g.us", subject: "Other Group" },
    },
  });
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: false,
    logError: () => {},
  });
  controller.attachSocketEvents(sock);

  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });
  sock.ev.emit("groups.upsert", [{ id: "120363000000000105@g.us", subject: "studio.example" }]);
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: { remoteJid: "120363999999999999@g.us", id: "m-drop", fromMe: false, participant: "1@s.whatsapp.net" },
        message: { conversation: "hi" },
        messageTimestamp: 1700000001,
      },
    ],
  });
  await controller.waitForPending();

  assert.equal(getFetchAllCalls(), 0);
  assert.equal(metadataCalls.length, 0);
  assert.equal(events.filter((e) => e.type === "chat_metadata").length, 0);

  // Enabling ingestGroups dynamically syncs participating groups immediately.
  await controller.setIngestGroups(true);
  assert.equal(getFetchAllCalls(), 1);
  assert.deepEqual(
    events.filter((e) => e.type === "chat_metadata"),
    [{ type: "chat_metadata", jid: "120363000000000105@g.us", name: "studio.example", is_group: true }],
  );
});

test("groups.upsert, groups.update, chats.upsert, and chats.update keep names fresh and deduped", async () => {
  const events = [];
  const { sock } = makeFakeSock();
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: true,
    logError: () => {},
  });
  controller.attachSocketEvents(sock);
  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });

  sock.ev.emit("groups.upsert", [{ id: "1203631@g.us", subject: "Alpha" }]);
  sock.ev.emit("groups.update", [{ id: "1203631@g.us", subject: "Alpha" }]); // duplicate ignored
  sock.ev.emit("groups.update", [{ id: "1203631@g.us", subject: "Alpha Renamed" }]);
  sock.ev.emit("chats.update", [{ id: "1203632@g.us", name: "Beta Chat" }]);
  sock.ev.emit("chats.upsert", [{ id: "48500111222@s.whatsapp.net", name: "Konrad" }]);

  assert.deepEqual(
    events.filter((e) => e.type === "chat_metadata"),
    [
      { type: "chat_metadata", jid: "1203631@g.us", name: "Alpha", is_group: true },
      { type: "chat_metadata", jid: "1203631@g.us", name: "Alpha Renamed", is_group: true },
      { type: "chat_metadata", jid: "1203632@g.us", name: "Beta Chat", is_group: true },
      { type: "chat_metadata", jid: "48500111222@s.whatsapp.net", name: "Konrad", is_group: false },
    ],
  );
});

test("messages.upsert lazily resolves unknown group subject with negative-cache backoff", async () => {
  let clock = 1_000_000;
  let attempts = 0;
  const events = [];
  const { sock, metadataCalls } = makeFakeSock({
    metadataByJid: (jid) => {
      attempts += 1;
      if (jid === "120363bad@g.us") {
        return Promise.reject(new Error("forbidden"));
      }
      return Promise.resolve({ id: jid, subject: "Resolved Group" });
    },
  });
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: true,
    logError: () => {},
    now: () => clock,
    baseBackoffMs: 60_000,
  });
  controller.attachSocketEvents(sock);
  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });

  // Unknown group resolves once and caches.
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: { remoteJid: "120363good@g.us", id: "g1", fromMe: false, participant: "1@s.whatsapp.net" },
        message: { conversation: "hello" },
        messageTimestamp: 1700000010,
      },
    ],
  });
  await controller.waitForPending();
  assert.deepEqual(
    events.filter((e) => e.type === "chat_metadata"),
    [{ type: "chat_metadata", jid: "120363good@g.us", name: "Resolved Group", is_group: true }],
  );

  // Second message in same group hits in-memory cache and does NOT call groupMetadata again.
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: { remoteJid: "120363good@g.us", id: "g2", fromMe: false, participant: "1@s.whatsapp.net" },
        message: { conversation: "hello again" },
        messageTimestamp: 1700000011,
      },
    ],
  });
  await controller.waitForPending();
  assert.equal(metadataCalls.filter((j) => j === "120363good@g.us").length, 1);

  // Failing group backs off and does not spam WhatsApp on repeated messages.
  for (let i = 0; i < 3; i += 1) {
    sock.ev.emit("messages.upsert", {
      messages: [
        {
          key: { remoteJid: "120363bad@g.us", id: `b${i}`, fromMe: false, participant: "1@s.whatsapp.net" },
          message: { conversation: `msg ${i}` },
          messageTimestamp: 1700000020 + i,
        },
      ],
    });
    await controller.waitForPending();
  }
  assert.equal(metadataCalls.filter((j) => j === "120363bad@g.us").length, 1);

  // After backoff expires, one retry is permitted.
  clock += 60_001;
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: { remoteJid: "120363bad@g.us", id: "b3", fromMe: false, participant: "1@s.whatsapp.net" },
        message: { conversation: "msg 3" },
        messageTimestamp: 1700000030,
      },
    ],
  });
  await controller.waitForPending();
  assert.equal(metadataCalls.filter((j) => j === "120363bad@g.us").length, 2);
  assert.equal(attempts, 3);
});

test("contacts.upsert and @lid contacts never leak into chat_metadata on flushCachedChatMetadata", async () => {
  const events = [];
  const { sock } = makeFakeSock();
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: false,
    logError: () => {},
  });
  controller.attachSocketEvents(sock);

  // Contacts arrive before connection open (including address-book contact with no chat and @lid contact).
  sock.ev.emit("contacts.upsert", [
    { id: "48500999888@s.whatsapp.net", name: "Unused Address Book Contact" },
    { id: "123456789012345@lid", notify: "Hidden LID Contact" },
  ]);
  // An actual chat arriving before connection open IS emittable once connected.
  sock.ev.emit("chats.upsert", [
    { id: "48500111222@s.whatsapp.net", name: "Active DM Chat" },
  ]);

  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });
  await controller.setIngestGroups(true);

  assert.deepEqual(
    events.filter((e) => e.type === "chat_metadata"),
    [
      {
        type: "chat_metadata",
        jid: "48500111222@s.whatsapp.net",
        name: "Active DM Chat",
        is_group: false,
      },
    ],
  );

  // Lookup map still resolves sender/chat display names for incoming messages from those contacts.
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: {
          remoteJid: "48500999888@s.whatsapp.net",
          id: "m-contact",
          fromMe: false,
        },
        message: { conversation: "hi there" },
        messageTimestamp: 1700000100,
      },
    ],
  });
  const msg = events.find((e) => e.type === "message");
  assert.equal(msg.chat_name, "Unused Address Book Contact");
  assert.equal(msg.sender_name, "Unused Address Book Contact");
});

test("handleChatsEvent and handleGroupsEvent guard non-string jids and preserve backoff on invalid names", async () => {
  let clock = 2_000_000;
  const events = [];
  const { sock, metadataCalls } = makeFakeSock({
    metadataByJid: () => Promise.reject(new Error("forbidden")),
  });
  const controller = createBridgeController({
    emit: (e) => events.push(e),
    getSock: () => sock,
    ingestGroups: true,
    logError: () => {},
    now: () => clock,
    baseBackoffMs: 60_000,
  });
  controller.attachSocketEvents(sock);
  await controller.onConnectionOpen({ jid: sock.user.id, phone: "+48111222333" });

  // Non-string jids must not throw.
  assert.doesNotThrow(() => {
    sock.ev.emit("chats.upsert", [
      { id: 12345, name: "Numeric ID" },
      { id: { nested: true }, subject: "Object ID" },
      { id: null, name: "Null ID" },
    ]);
    sock.ev.emit("groups.upsert", [
      { id: 99999, subject: "Numeric Group" },
      { id: undefined, subject: "Undefined Group" },
    ]);
  });
  assert.equal(events.filter((e) => e.type === "chat_metadata").length, 0);

  // Trigger a failed lookup to place the group in backoff.
  const badGroup = "120363backoff@g.us";
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: { remoteJid: badGroup, id: "mb1", fromMe: false, participant: "1@s.whatsapp.net" },
        message: { conversation: "first" },
        messageTimestamp: 1700000200,
      },
    ],
  });
  await controller.waitForPending();
  assert.equal(metadataCalls.filter((j) => j === badGroup).length, 1);

  // Invalid / raw-JID updates MUST NOT clear backoff.
  sock.ev.emit("groups.update", [{ id: badGroup, subject: badGroup }]);
  sock.ev.emit("chats.update", [{ id: badGroup, name: "   " }]);

  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: { remoteJid: badGroup, id: "mb2", fromMe: false, participant: "1@s.whatsapp.net" },
        message: { conversation: "second" },
        messageTimestamp: 1700000201,
      },
    ],
  });
  await controller.waitForPending();
  assert.equal(metadataCalls.filter((j) => j === badGroup).length, 1);
  assert.equal(events.filter((e) => e.type === "chat_metadata").length, 0);

  // Valid normalized name emits chat_metadata cleanly.
  sock.ev.emit("groups.update", [{ id: ` ${badGroup} `, subject: "  Real Group  " }]);
  assert.deepEqual(
    events.filter((e) => e.type === "chat_metadata"),
    [{ type: "chat_metadata", jid: badGroup, name: "Real Group", is_group: true }],
  );
});

test("executeSendCommand sends PDF documents, images, captions, and @lid/@g.us JIDs cleanly", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "wa-worker-send-"));
  const pdfPath = path.join(tmpDir, "quarterly-summary.pdf");
  const pngPath = path.join(tmpDir, "chart.png");
  const gifPath = path.join(tmpDir, "animation.gif");
  const emptyPath = path.join(tmpDir, "empty.pdf");
  const linkPath = path.join(tmpDir, "link.pdf");
  fs.writeFileSync(pdfPath, Buffer.from("%PDF-1.4\n%synthetic\n"));
  fs.writeFileSync(pngPath, Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00]));
  fs.writeFileSync(gifPath, Buffer.from("GIF89a\x01\x00\x01\x00\x00\x00\x00;"));
  fs.writeFileSync(emptyPath, Buffer.alloc(0));
  fs.symlinkSync(pdfPath, linkPath);

  try {
    const sentCalls = [];
    const emitted = [];
    const ownerJid = "15550009999:1@s.whatsapp.net";
    const sock = {
      user: { id: ownerJid },
      async sendMessage(jid, content, options) {
        sentCalls.push({ jid, content, options });
        return { key: { id: `wamid.test.${sentCalls.length}` } };
      },
    };

    // 1. PDF document without caption to @lid JID
    await executeSendCommand(
      {
        cmd: "send",
        owner_jid: ownerJid,
        req_id: "req-pdf",
        chat_jid: "123456789012345@lid",
        body: "",
        file_path: pdfPath,
        mimetype: "application/pdf",
        file_name: "summary-2026.pdf",
      },
      { sock, emit: (e) => emitted.push(e) },
    );
    assert.deepEqual(sentCalls[0], {
      jid: "123456789012345@lid",
      content: {
        document: { url: pdfPath },
        mimetype: "application/pdf",
        fileName: "summary-2026.pdf",
      },
      options: {},
    });
    assert.deepEqual(emitted[0], {
      type: "send_result",
      req_id: "req-pdf",
      ok: true,
      msg_id: "wamid.test.1",
      error: null,
    });

    // 2. PNG image with caption to @s.whatsapp.net JID
    await executeSendCommand(
      {
        cmd: "send",
        owner_jid: ownerJid,
        req_id: "req-png",
        chat_jid: "15550001111@s.whatsapp.net",
        body: "See attached chart",
        file_path: pngPath,
        mimetype: "image/png",
        file_name: "chart.png",
      },
      { sock, emit: (e) => emitted.push(e) },
    );
    assert.deepEqual(sentCalls[1], {
      jid: "15550001111@s.whatsapp.net",
      content: {
        image: { url: pngPath },
        mimetype: "image/png",
        caption: "See attached chart",
      },
      options: {},
    });

    // 3. Explicit media_kind='document' sends PNG as document to @g.us with reply quote
    await executeSendCommand(
      {
        cmd: "send",
        owner_jid: ownerJid,
        req_id: "req-doc-img",
        chat_jid: "120363000000@g.us",
        body: "Original uncompressed image",
        file_path: pngPath,
        mimetype: "image/png",
        file_name: "chart-raw.png",
        media_kind: "document",
        reply_to: "MSG42",
        reply_to_sender_jid: "15550002222@s.whatsapp.net",
        reply_to_from_me: false,
        reply_to_body: "Send raw PNG please",
      },
      { sock, emit: (e) => emitted.push(e) },
    );
    assert.deepEqual(sentCalls[2], {
      jid: "120363000000@g.us",
      content: {
        document: { url: pngPath },
        mimetype: "image/png",
        fileName: "chart-raw.png",
        caption: "Original uncompressed image",
      },
      options: {
        quoted: {
          key: {
            remoteJid: "120363000000@g.us",
            id: "MSG42",
            fromMe: false,
            participant: "15550002222@s.whatsapp.net",
          },
          message: { conversation: "Send raw PNG please" },
        },
      },
    });

    // 4. GIF is sent as a document (not imageMessage) even without explicit media_kind
    await executeSendCommand(
      {
        cmd: "send",
        owner_jid: ownerJid,
        req_id: "req-gif",
        chat_jid: "15550001111@s.whatsapp.net",
        body: "Animated GIF",
        file_path: gifPath,
        mimetype: "image/gif",
        file_name: "animation.gif",
      },
      { sock, emit: (e) => emitted.push(e) },
    );
    assert.deepEqual(sentCalls[3], {
      jid: "15550001111@s.whatsapp.net",
      content: {
        document: { url: gifPath },
        mimetype: "image/gif",
        fileName: "animation.gif",
        caption: "Animated GIF",
      },
      options: {},
    });

    // 5. Reject empty file, symlink, directory, and missing body+file
    assert.throws(() => buildSendMessageContent({ file_path: emptyPath }), /empty/i);
    assert.throws(() => buildSendMessageContent({ file_path: linkPath }), /regular file/i);
    assert.throws(() => buildSendMessageContent({ file_path: tmpDir }), /regular file/i);
    assert.throws(() => buildSendMessageContent({ body: "   " }), /required/i);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

const MEDIA_KEY = Buffer.from(Array.from({ length: 32 }, (_, i) => i));
const IMAGE_BYTES = Buffer.from("synthetic image bytes");
const IMAGE_SHA256 = crypto.createHash("sha256").update(IMAGE_BYTES).digest();

function imageMessage(extra = {}) {
  return {
    imageMessage: {
      url: "https://mmg.whatsapp.net/v/t62/x?oh=1",
      directPath: "/v/t62/x?oh=1",
      mediaKey: MEDIA_KEY,
      fileSha256: IMAGE_SHA256,
      fileLength: { toNumber: () => IMAGE_BYTES.length },
      mimetype: "image/jpeg",
      ...extra,
    },
  };
}

test("extractMediaInfo keeps the least a later download needs, and only WhatsApp's own host", () => {
  const image = extractMediaInfo(imageMessage());
  assert.equal(image.kind, "image");
  assert.equal(image.file_size, IMAGE_BYTES.length);
  assert.deepEqual(image.descriptor, {
    message_type: "imageMessage",
    url: "https://mmg.whatsapp.net/v/t62/x?oh=1",
    direct_path: "/v/t62/x?oh=1",
    media_key: MEDIA_KEY.toString("base64"),
    file_sha256: IMAGE_SHA256.toString("base64"),
    file_enc_sha256: null,
    file_length: IMAGE_BYTES.length,
    mimetype: "image/jpeg",
  });

  const voice = extractMediaInfo({
    audioMessage: { directPath: "/v/a", mediaKey: MEDIA_KEY, ptt: true, mimetype: "audio/ogg; codecs=opus" },
  });
  assert.equal(voice.kind, "voice");
  assert.equal(voice.is_voice, true);
  const document = extractMediaInfo({
    documentWithCaptionMessage: {
      message: { documentMessage: { directPath: "/v/d", mediaKey: MEDIA_KEY, fileName: "a\nb.pdf" } },
    },
  });
  assert.equal(document.kind, "document");
  assert.equal(document.file_name, "ab.pdf");

  // The sender picks the address: any other host or protocol-relative path is dropped.
  for (const [url, directPath] of [
    ["https://evil.example/x", undefined],
    ["https://mmg.whatsapp.net.evil.example/x", "@evil.example/x"],
    ["https://mmg.whatsapp.net@127.0.0.1:8080/x", "//evil.example/x"],
    [undefined, "/\\evil.example/x"],
    ["http://mmg.whatsapp.net/x", ""],
  ]) {
    assert.equal(buildMediaDescriptor("imageMessage", { url, directPath, mediaKey: MEDIA_KEY }), null);
  }
  assert.equal(buildMediaDescriptor("imageMessage", { directPath: "/v/x" }), null);

  // A view-once file is named but cannot be downloaded.
  for (const once of [
    { viewOnceMessage: { message: imageMessage() } },
    { viewOnceMessageV2: { message: imageMessage() } },
    imageMessage({ viewOnce: true }),
  ]) {
    const info = extractMediaInfo(once);
    assert.equal(info.kind, "image");
    assert.equal(info.descriptor, null);
  }
  assert.equal(extractMediaInfo({ conversation: "Hello" }), null);
  assert.equal(extractMediaInfo(null), null);
});

function downloadFixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "wa-media-test-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const dest = path.join(dir, "M1_image.jpg");
  const run = async (options, cmd = {}) => {
    const events = [];
    await executeDownloadCommand(
      {
        cmd: "download_media",
        req_id: "r1",
        chat_jid: "120363000000000300@g.us",
        message_id: "M1",
        from_me: false,
        participant: "15550300002@s.whatsapp.net",
        descriptor: extractMediaInfo(imageMessage()).descriptor,
        dest_path: dest,
        max_bytes: 1024,
        ...cmd,
      },
      { sock: {}, emit: (event) => events.push(event), ...options },
    );
    assert.equal(events.length, 1);
    assert.equal(events[0].type, "media_result");
    assert.equal(events[0].req_id, "r1");
    return events[0];
  };
  return { dir, dest, run };
}

test("executeDownloadCommand writes a private file and reports its size", async (t) => {
  const { dir, dest, run } = downloadFixture(t);
  let asked = null;
  const result = await run({
    downloadMediaMessage: async (message, type) => {
      asked = { message, type };
      return Readable.from([IMAGE_BYTES.subarray(0, 5), IMAGE_BYTES.subarray(5)]);
    },
  });
  assert.equal(result.ok, true);
  assert.equal(result.file_size, IMAGE_BYTES.length);
  assert.equal(result.descriptor, null);
  assert.deepEqual(fs.readFileSync(dest), IMAGE_BYTES);
  assert.equal(fs.statSync(dest).mode & 0o777, 0o600);
  assert.deepEqual(fs.readdirSync(dir), ["M1_image.jpg"]);
  assert.equal(asked.type, "stream");
  assert.deepEqual(asked.message.key, {
    remoteJid: "120363000000000300@g.us",
    id: "M1",
    fromMe: false,
    participant: "15550300002@s.whatsapp.net",
  });
  assert.deepEqual(asked.message.message.imageMessage.mediaKey, MEDIA_KEY);
});

test("executeDownloadCommand refreshes an expired link once and returns the new details", async (t) => {
  for (const status of [403, 404, 410]) {
    const { dest, run } = downloadFixture(t);
    let refreshes = 0;
    const result = await run({
      sock: {
        async updateMediaMessage(message) {
          refreshes += 1;
          message.message.imageMessage.directPath = "/v/t62/new";
          message.message.imageMessage.url = "https://mmg.whatsapp.net/v/t62/new";
          return message;
        },
      },
      downloadMediaMessage: async (message) => {
        if (message.message.imageMessage.directPath !== "/v/t62/new") {
          throw Object.assign(new Error("expired"), { response: { status } });
        }
        return Readable.from([IMAGE_BYTES]);
      },
    });
    assert.equal(result.ok, true, `${status}`);
    assert.equal(result.descriptor.direct_path, "/v/t62/new");
    assert.equal(refreshes, 1);
    assert.deepEqual(fs.readFileSync(dest), IMAGE_BYTES);
  }
});

test("executeDownloadCommand rejects malicious refreshed links before retrying download", async (t) => {
  for (const badPatch of [
    { url: "https://mmg.whatsapp.net.evil.example/x", directPath: ".evil.example/x" },
    { url: "https://mmg.whatsapp.net@127.0.0.1:8080/x", directPath: "@127.0.0.1:8080/x" },
    { url: undefined, directPath: "//evil.example/x" },
  ]) {
    const { dir, run } = downloadFixture(t);
    let downloadCalls = 0;
    const result = await run({
      sock: {
        async updateMediaMessage(message) {
          return {
            ...message,
            message: {
              imageMessage: {
                ...message.message.imageMessage,
                ...badPatch,
              },
            },
          };
        },
      },
      downloadMediaMessage: async () => {
        downloadCalls += 1;
        throw Object.assign(new Error("expired"), { response: { status: 410 } });
      },
    });
    assert.equal(result.ok, false);
    assert.match(result.error, /host validation/i);
    assert.equal(downloadCalls, 1, "must not call downloadMediaMessage with unvalidated refreshed host");
    assert.deepEqual(fs.readdirSync(dir), []);
  }
});

test("executeDownloadCommand leaves nothing behind when it fails", async (t) => {
  const { dir, run } = downloadFixture(t);
  const bytes = (...chunks) => async () => Readable.from(chunks);
  const expired = async () => {
    throw Object.assign(new Error("expired"), { output: { statusCode: 410 } });
  };
  const never = () => new Promise(() => {});
  const cases = [
    [/byte limit/, { downloadMediaMessage: bytes(Buffer.alloc(2048)) }],
    [/checksum/, { downloadMediaMessage: bytes(Buffer.from("other bytes")) }],
    [/empty/, { downloadMediaMessage: bytes() }],
    [/did not upload/, { downloadMediaMessage: expired, sock: { updateMediaMessage: never }, refreshTimeoutMs: 20 }],
    [
      /timed out/,
      { downloadMediaMessage: async () => new Readable({ read() {} }), timeoutMs: 20 },
    ],
    [/not connected/, { downloadMediaMessage: bytes(IMAGE_BYTES), sock: null }],
    [/dest_path/, { downloadMediaMessage: bytes(IMAGE_BYTES) }, { dest_path: "relative.jpg" }],
    [/Incomplete/, { downloadMediaMessage: bytes(IMAGE_BYTES) }, { descriptor: { message_type: "imageMessage" } }],
    [/Unsupported/, { downloadMediaMessage: bytes(IMAGE_BYTES) }, { descriptor: { message_type: "constructor" } }],
  ];
  for (const [expected, options, cmd] of cases) {
    const result = await run(options, cmd);
    assert.equal(result.ok, false, `${expected}`);
    assert.match(result.error, expected);
    assert.deepEqual(fs.readdirSync(dir), [], `${expected}`);
  }
});

test("createTaskQueue limits parallel downloads and lets an urgent one pass", async () => {
  const queue = createTaskQueue(1);
  const order = [];
  const task = (name) => async () => {
    order.push(name);
    if (name === "fails") throw new Error("x");
  };
  await Promise.all([
    queue(task("first")),
    queue(task("fails")),
    queue(task("last")),
    queue(task("urgent"), { urgent: true }),
  ]);
  assert.deepEqual(order, ["first", "urgent", "fails", "last"]);
});

test("messages.upsert reports a file right after its message", async () => {
  const events = [];
  const { sock } = makeFakeSock();
  const controller = createBridgeController({
    getSock: () => sock,
    emit: (event) => events.push(event),
    ingestGroups: true,
  });
  await controller.handleMessagesUpsert({
    type: "notify",
    messages: [
      {
        key: { remoteJid: "15550300002@s.whatsapp.net", id: "M1", fromMe: false },
        messageTimestamp: 1_700_000_000,
        pushName: "Alex",
        message: imageMessage({ caption: "Look" }),
      },
      {
        key: { remoteJid: "15550300002@s.whatsapp.net", id: "M2", fromMe: false },
        messageTimestamp: 1_700_000_001,
        message: { conversation: "Only text" },
      },
    ],
  });
  const seen = events.filter((event) => event.type === "message" || event.type === "media");
  assert.deepEqual(
    seen.map((event) => [event.type, event.id ?? event.message_id]),
    [["message", "M1"], ["media", "M1"], ["message", "M2"]],
  );
  assert.equal(seen[1].chat_jid, seen[0].chat_jid);
  assert.equal(seen[1].sender_jid, seen[0].sender_jid);
  assert.equal(seen[1].timestamp_ms, seen[0].timestamp_ms);
});

test("buildSendMessageContent sends voice notes, audio and video natively", (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "wa-kind-test-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, "staged.tmp");
  fs.writeFileSync(file, "bytes");
  const content = (extra) => buildSendMessageContent({ file_path: file, file_name: "x", ...extra });
  assert.deepEqual(content({ media_kind: "voice", mimetype: "audio/ogg; codecs=opus" }), {
    audio: { url: file },
    mimetype: "audio/ogg; codecs=opus",
    ptt: true,
  });
  assert.deepEqual(content({ media_kind: "audio", mimetype: "audio/mpeg" }), {
    audio: { url: file },
    mimetype: "audio/mpeg",
  });
  assert.deepEqual(content({ media_kind: "video", mimetype: "video/mp4", body: "Look" }), {
    video: { url: file },
    mimetype: "video/mp4",
    caption: "Look",
  });
  assert.throws(() => content({ media_kind: "voice", mimetype: "audio/mpeg" }), /OGG/);
  assert.throws(
    () => content({ media_kind: "voice", mimetype: "audio/ogg; codecs=opus", body: "Hi" }),
    /caption/,
  );
  // An older server sends no kind: a video is still a document then.
  assert.ok(content({ mimetype: "video/mp4" }).document);
});

test("history sync is marked, live and missed messages are not", () => {
  const events = [];
  const controller = createBridgeController({ emit: (event) => events.push(event), getSock: () => null });
  const record = (id, key = {}) => ({
    key: { remoteJid: "123@lid", id, ...key },
    message: { conversation: "hi" },
    messageTimestamp: 1_700_000_000,
  });
  controller.handleMessagingHistorySet({ messages: [record("old")] });
  controller.handleMessagesUpsert({ type: "append", messages: [record("missed")] });
  controller.handleMessagesUpsert({ type: "notify", messages: [record("new", { senderPn: "48111@s.whatsapp.net" })] });
  assert.deepEqual(
    events.map((event) => [event.id, event.history, event.sender_alt_jid]),
    [["old", true, null], ["missed", false, null], ["new", false, "48111@s.whatsapp.net"]],
  );
});

test("a pairing code waits for the pairing connection and takes only digits", async () => {
  const events = [];
  const asked = [];
  const sock = { requestPairingCode: async (phone) => (asked.push(phone), "ABCD1234") };
  const pairing = createPairing({ emit: (event) => events.push(event), getSock: () => sock });
  await pairing.request("12ab");
  await pairing.request("0048123456789");
  assert.equal(events.filter((event) => event.error && event.code === null).length, 2);
  await pairing.request("+48123456789");
  assert.deepEqual(asked, []);
  await pairing.onQr();
  await pairing.onQr();
  assert.deepEqual(asked, ["48123456789"]);
  assert.deepEqual(events.at(-1), { type: "pairing_code", code: "ABCD1234", phone: "48123456789", error: null });
  sock.requestPairingCode = async () => { throw new Error("rate-overlimit"); };
  await pairing.request("48123456789");
  assert.equal(events.at(-1).error, "rate-overlimit");
});

test("credentials of a code that was never typed are not used again", () => {
  const me = { id: "48123456789@s.whatsapp.net" };
  assert.equal(isUnfinishedCodePairing({ me, pairingCode: "ABCD1234" }), true);
  assert.equal(isUnfinishedCodePairing({ me, pairingCode: "ABCD1234", account: {} }), false);
  assert.equal(isUnfinishedCodePairing({ me }), false);
  assert.equal(isUnfinishedCodePairing({}), false);
});
