import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
const BOX_DIR = path.resolve(TEST_DIR, "..");
const EXT_DIR = path.join(BOX_DIR, "webauthn-proxy-ext");

const {
  createWebAuthnProxyController,
  parseRequestMetadata,
  normalizeRequestId,
} = require(path.join(EXT_DIR, "background.js"));

function makeFakeProxyApi(overrides = {}) {
  const calls = [];
  const listeners = {
    onGetRequest: [],
    onRequestCanceled: [],
    onIsUvpaaRequest: [],
    onCreateRequest: [],
  };
  const api = {
    calls,
    listeners,
    async attach() {
      calls.push({ op: "attach" });
      if (overrides.attach) return overrides.attach();
    },
    async detach() {
      calls.push({ op: "detach" });
      if (overrides.detach) return overrides.detach();
    },
    async completeGetRequest(details) {
      calls.push({ op: "completeGetRequest", details });
      if (overrides.completeGetRequest) return overrides.completeGetRequest(details);
    },
    async completeCreateRequest(details) {
      calls.push({ op: "completeCreateRequest", details });
      if (overrides.completeCreateRequest) return overrides.completeCreateRequest(details);
    },
    async completeIsUvpaaRequest(details) {
      calls.push({ op: "completeIsUvpaaRequest", details });
      if (overrides.completeIsUvpaaRequest) return overrides.completeIsUvpaaRequest(details);
    },
    onGetRequest: { addListener: (fn) => listeners.onGetRequest.push(fn) },
    onRequestCanceled: { addListener: (fn) => listeners.onRequestCanceled.push(fn) },
    onIsUvpaaRequest: { addListener: (fn) => listeners.onIsUvpaaRequest.push(fn) },
    onCreateRequest: { addListener: (fn) => listeners.onCreateRequest.push(fn) },
  };
  return api;
}

test("manifest.json, Dockerfile, and box-init.sh wire the MV3 WebAuthn proxy safely", () => {
  const manifest = JSON.parse(fs.readFileSync(path.join(EXT_DIR, "manifest.json"), "utf8"));
  assert.equal(manifest.manifest_version, 3);
  assert.deepEqual(manifest.permissions, ["webAuthenticationProxy"]);
  assert.equal(manifest.background?.service_worker, "background.js");
  assert.equal(manifest.content_scripts, undefined);
  assert.equal(manifest.externally_connectable, undefined);
  assert.equal(manifest.host_permissions, undefined);

  const dockerfile = fs.readFileSync(path.join(BOX_DIR, "Dockerfile"), "utf8");
  assert.match(dockerfile, /COPY\s+webauthn-proxy-ext\s+\/opt\/swarmhub\/webauthn-proxy-ext/);

  const boxInit = fs.readFileSync(path.join(BOX_DIR, "box-init.sh"), "utf8");
  assert.match(boxInit, /--load-extension=\/opt\/swarmhub\/webauthn-proxy-ext/);
  assert.match(boxInit, /--enable-unsafe-extension-debugging/);
  // Security invariant: loopback must still go through door so web pages cannot reach CDP/control ports.
  assert.match(boxInit, /--proxy-bypass-list='<-loopback>'/);

  const bgSource = fs.readFileSync(path.join(EXT_DIR, "background.js"), "utf8");
  assert.doesNotMatch(bgSource, /console\.(log|info|debug|warn|error)/);
});

test("extension stays DETACHED by default and ignores requests while detached", () => {
  const api = makeFakeProxyApi();
  const events = [];
  const ctrl = createWebAuthnProxyController(api, (raw) => events.push(JSON.parse(raw)));
  ctrl.registerListeners();

  assert.equal(ctrl.isAttached(), false);
  assert.deepEqual(ctrl.ready(), { ok: true, attached: false, pendingCount: 0, version: 1 });
  assert.equal(api.calls.length, 0, "must never attach on startup");

  // Even if an event fires while detached, nothing is emitted.
  api.listeners.onGetRequest[0]({
    requestId: 1,
    requestDetailsJson: JSON.stringify({ rpId: "example.com", challenge: "abc" }),
  });
  assert.equal(events.length, 0);
  assert.equal(ctrl.pendingCount(), 0);
});

test("attach -> onGetRequest -> complete(responseJson) -> auto-detach flow", async () => {
  const api = makeFakeProxyApi();
  const events = [];
  const ctrl = createWebAuthnProxyController(api, (raw) => events.push(JSON.parse(raw)));
  ctrl.registerListeners();

  const attached = await ctrl.attach();
  assert.deepEqual(attached, { ok: true, attached: true });
  assert.equal(ctrl.isAttached(), true);
  // Idempotent second attach does not call chrome.webAuthenticationProxy.attach() again.
  const attachedAgain = await ctrl.attach();
  assert.deepEqual(attachedAgain, { ok: true, attached: true, alreadyAttached: true });
  assert.equal(api.calls.filter((c) => c.op === "attach").length, 1);

  const reqDetails = JSON.stringify({
    challenge: "dGVzdC1jaGFsbGVuZ2U",
    rpId: "apple.com",
    userVerification: "preferred",
  });
  api.listeners.onGetRequest[0]({
    requestId: 42,
    requestDetailsJson: reqDetails,
  });

  assert.equal(events.length, 1);
  assert.deepEqual(events[0], {
    event: "get_request",
    request_id: 42,
    kind: "get",
    request_details_json: reqDetails,
    origin: "",
    rp_id: "apple.com",
  });
  assert.equal(ctrl.pendingCount(), 1);

  const responseJson = JSON.stringify({
    id: "cred-1",
    rawId: "cred-1",
    type: "public-key",
    response: {
      clientDataJSON: "e30",
      authenticatorData: "AAAA",
      signature: "BBBB",
    },
  });
  const done = await ctrl.complete({ requestId: 42, responseJson });
  assert.deepEqual(done, { ok: true, attached: false });
  assert.equal(ctrl.isAttached(), false);
  assert.equal(ctrl.pendingCount(), 0);

  const ops = api.calls.map((c) => c.op);
  assert.deepEqual(ops, ["attach", "completeGetRequest", "detach"]);
  assert.deepEqual(api.calls[1].details, { requestId: 42, responseJson });
});

test("complete with error forwards DOMExceptionDetails and still detaches", async () => {
  const api = makeFakeProxyApi();
  const ctrl = createWebAuthnProxyController(api, () => {});
  ctrl.registerListeners();

  await ctrl.attach();
  api.listeners.onGetRequest[0]({
    requestId: 7,
    requestDetailsJson: JSON.stringify({ rpId: "github.com" }),
  });

  const done = await ctrl.complete({
    request_id: "7",
    error: { name: "NotAllowedError", message: "User dismissed iPhone prompt." },
  });
  assert.deepEqual(done, { ok: true, attached: false });
  assert.equal(ctrl.isAttached(), false);
  assert.deepEqual(api.calls[1].details, {
    requestId: 7,
    error: { name: "NotAllowedError", message: "User dismissed iPhone prompt." },
  });
  assert.equal(api.calls[2].op, "detach");
});

test("onRequestCanceled, onIsUvpaaRequest, onCreateRequest, and detach aborting pending", async () => {
  const api = makeFakeProxyApi();
  const events = [];
  const ctrl = createWebAuthnProxyController(api, (raw) => events.push(JSON.parse(raw)));
  ctrl.registerListeners();
  await ctrl.attach();

  // isUvpaa responds true so passkey buttons remain enabled during iPhone ceremony.
  api.listeners.onIsUvpaaRequest[0]({ requestId: 100 });
  assert.deepEqual(api.calls.at(-1), {
    op: "completeIsUvpaaRequest",
    details: { requestId: 100, isUvpaa: true },
  });

  // onCreateRequest rejects cleanly with NotSupportedError rather than hanging.
  api.listeners.onCreateRequest[0]({ requestId: 101, requestDetailsJson: "{}" });
  assert.equal(api.calls.at(-1).op, "completeCreateRequest");
  assert.equal(api.calls.at(-1).details.requestId, 101);
  assert.equal(api.calls.at(-1).details.error.name, "NotSupportedError");

  // onGetRequest followed by onRequestCanceled (raw long requestId per Chromium WebIDL).
  api.listeners.onGetRequest[0]({
    requestId: 200,
    requestDetailsJson: JSON.stringify({ rpId: "idmsa.apple.com" }),
  });
  api.listeners.onRequestCanceled[0](200);
  assert.deepEqual(events.at(-1), { event: "request_canceled", request_id: 200 });
  assert.equal(ctrl.pendingCount(), 0);

  // Another request left pending when detach() is called gets aborted cleanly.
  api.listeners.onGetRequest[0]({
    requestId: 201,
    requestDetailsJson: JSON.stringify({ rpId: "idmsa.apple.com" }),
  });
  assert.equal(ctrl.pendingCount(), 1);

  const detached = await ctrl.detach();
  assert.deepEqual(detached, { ok: true, attached: false });
  assert.equal(ctrl.isAttached(), false);
  assert.equal(ctrl.pendingCount(), 0);

  const abortCall = api.calls.find(
    (c) => c.op === "completeGetRequest" && c.details.requestId === 201,
  );
  assert.ok(abortCall, "detach must abort still-pending get requests");
  assert.equal(abortCall.details.error.name, "AbortError");
  assert.equal(api.calls.at(-1).op, "detach");
});

test("parseRequestMetadata and normalizeRequestId handle malformed input safely", () => {
  assert.deepEqual(parseRequestMetadata({ requestDetailsJson: "not-json" }), {
    request_details_json: "not-json",
    rp_id: "",
    origin: "",
  });
  assert.equal(normalizeRequestId(12), 12);
  assert.equal(normalizeRequestId("34"), 34);
  assert.equal(normalizeRequestId("abc"), null);
  assert.equal(normalizeRequestId(null), null);
});
