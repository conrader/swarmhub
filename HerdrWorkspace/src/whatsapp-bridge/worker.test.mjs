import test from "node:test";
import assert from "node:assert/strict";
import {
  createBridgeController,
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
  assert.equal(normalizeChatName("120363431844113705@g.us", "120363431844113705@g.us"), null);
  assert.equal(normalizeChatName("120363431844113705@g.us", "  saldora.pl  "), "saldora.pl");
});

test("connection open fetches participating groups and emits chat_metadata after connected", async () => {
  const events = [];
  const { sock, getFetchAllCalls } = makeFakeSock({
    participating: {
      "120363431844113705@g.us": {
        id: "120363431844113705@g.us",
        subject: "saldora.pl",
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
      jid: "120363431844113705@g.us",
      name: "saldora.pl",
      is_group: true,
    },
  ]);

  // Subsequent incoming message uses cached group subject immediately.
  sock.ev.emit("messages.upsert", {
    messages: [
      {
        key: {
          remoteJid: "120363431844113705@g.us",
          id: "m1",
          fromMe: false,
          participant: "48500111222@s.whatsapp.net",
        },
        pushName: "Konrad",
        message: { conversation: "KRS\n0001285704" },
        messageTimestamp: 1700000000,
      },
    ],
  });
  assert.equal(events[2].type, "message");
  assert.equal(events[2].chat_name, "saldora.pl");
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
      "120363431844113705@g.us": { id: "120363431844113705@g.us", subject: "saldora.pl" },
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
  sock.ev.emit("groups.upsert", [{ id: "120363431844113705@g.us", subject: "saldora.pl" }]);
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
    [{ type: "chat_metadata", jid: "120363431844113705@g.us", name: "saldora.pl", is_group: true }],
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
