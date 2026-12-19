// Internal Chrome MV3 service worker for on-demand Browser Box iPhone WebAuthn ceremonies.
//
// CRITICAL INVARIANT:
// - This extension stays DETACHED by default so Browser Box virtual CTAP2 passkeys (keys.rs)
//   keep working identically whenever no iPhone ceremony is active.
// - Commands arrive strictly over Chrome DevTools Protocol (CDP) bound to this isolated
//   service worker target by HerdrWorkspace (127.0.0.1:9222, unreachable from web pages).
// - Never log requestDetailsJson, responseJson, challenges, or assertion material.
"use strict";

function parseRequestMetadata(requestInfo) {
  const rawJson =
    typeof requestInfo?.requestDetailsJson === "string"
      ? requestInfo.requestDetailsJson
      : "";
  let parsed = null;
  if (rawJson) {
    try {
      parsed = JSON.parse(rawJson);
    } catch {
      parsed = null;
    }
  }
  const rpId =
    typeof parsed?.rpId === "string"
      ? parsed.rpId
      : typeof requestInfo?.rpId === "string"
        ? requestInfo.rpId
        : "";
  const origin =
    typeof requestInfo?.origin === "string"
      ? requestInfo.origin
      : typeof parsed?.origin === "string"
        ? parsed.origin
        : "";
  return {
    request_details_json: rawJson,
    rp_id: rpId,
    origin,
  };
}

function normalizeRequestId(value) {
  if (typeof value === "number" && Number.isSafeInteger(value)) {
    return value;
  }
  if (typeof value === "string" && /^-?\d+$/.test(value.trim())) {
    const parsed = Number(value.trim());
    if (Number.isSafeInteger(parsed)) {
      return parsed;
    }
  }
  return null;
}

function createWebAuthnProxyController(proxyApi, emitEvent) {
  let attached = false;
  let browserAttached = false;
  let pendingDetaches = 0;
  let opGeneration = 0;
  let opQueue = Promise.resolve();
  const pendingRequestIds = new Set();

  function enqueueOp(fn) {
    const next = opQueue.then(fn, fn);
    // Keep the queue settled so one rejected operation never stalls subsequent operations.
    opQueue = next.then(
      () => {},
      () => {},
    );
    return next;
  }

  function isAcceptingEvents() {
    return attached && pendingDetaches === 0;
  }

  function emit(payload) {
    if (typeof emitEvent !== "function") return;
    try {
      emitEvent(JSON.stringify(payload));
    } catch {
      // Never throw from event emission or log payload details.
    }
  }

  function handleGetRequest(requestInfo) {
    if (!isAcceptingEvents()) return;
    const requestId = normalizeRequestId(requestInfo?.requestId);
    if (requestId === null) return;
    pendingRequestIds.add(requestId);
    const meta = parseRequestMetadata(requestInfo);
    emit({
      event: "get_request",
      request_id: requestId,
      kind: "get",
      request_details_json: meta.request_details_json,
      origin: meta.origin,
      rp_id: meta.rp_id,
    });
  }

  function handleRequestCanceled(requestIdOrObj) {
    if (!isAcceptingEvents()) return;
    const requestId = normalizeRequestId(
      typeof requestIdOrObj === "object" && requestIdOrObj !== null
        ? requestIdOrObj.requestId
        : requestIdOrObj,
    );
    if (requestId === null) return;
    pendingRequestIds.delete(requestId);
    emit({
      event: "request_canceled",
      request_id: requestId,
    });
  }

  function handleIsUvpaaRequest(requestInfo) {
    if (!isAcceptingEvents() || !proxyApi?.completeIsUvpaaRequest) return;
    const requestId = normalizeRequestId(requestInfo?.requestId);
    if (requestId === null) return;
    Promise.resolve(
      proxyApi.completeIsUvpaaRequest({
        requestId,
        isUvpaa: true,
      }),
    ).catch(() => {});
  }

  function handleCreateRequest(requestInfo) {
    if (!isAcceptingEvents() || !proxyApi?.completeCreateRequest) return;
    const requestId = normalizeRequestId(requestInfo?.requestId);
    if (requestId === null) return;
    Promise.resolve(
      proxyApi.completeCreateRequest({
        requestId,
        error: {
          name: "NotSupportedError",
          message: "iPhone WebAuthn proxy ceremony only supports sign-in (get) requests.",
        },
      }),
    ).catch(() => {});
  }

  function registerListeners() {
    if (!proxyApi) return;
    if (proxyApi.onGetRequest?.addListener) {
      proxyApi.onGetRequest.addListener(handleGetRequest);
    }
    if (proxyApi.onRequestCanceled?.addListener) {
      proxyApi.onRequestCanceled.addListener(handleRequestCanceled);
    }
    if (proxyApi.onIsUvpaaRequest?.addListener) {
      proxyApi.onIsUvpaaRequest.addListener(handleIsUvpaaRequest);
    }
    if (proxyApi.onCreateRequest?.addListener) {
      proxyApi.onCreateRequest.addListener(handleCreateRequest);
    }
  }

  async function detachCore() {
    // Mark detached immediately before awaiting any abort calls so no new events fire during teardown.
    attached = false;
    const toAbort = Array.from(pendingRequestIds);
    pendingRequestIds.clear();
    for (const requestId of toAbort) {
      if (proxyApi?.completeGetRequest) {
        try {
          await proxyApi.completeGetRequest({
            requestId,
            error: {
              name: "AbortError",
              message: "WebAuthn iPhone ceremony cancelled.",
            },
          });
        } catch {
          // Request may already have been canceled or completed by Chrome.
        }
      }
    }
    if (proxyApi?.detach) {
      try {
        await proxyApi.detach();
      } catch (err) {
        if (browserAttached) {
          const msg = err && typeof err.message === "string" ? err.message : "";
          // Idempotent detach: ignore already-detached errors.
          if (!/not attached/i.test(msg)) {
            browserAttached = false;
            attached = false;
            throw err;
          }
        }
      }
    }
    browserAttached = false;
    attached = false;
    return { ok: true, attached: false };
  }

  function detach() {
    // Synchronously suppress new events and supersede any in-flight attach() before queuing teardown.
    opGeneration += 1;
    pendingDetaches += 1;
    attached = false;
    return enqueueOp(async () => {
      try {
        return await detachCore();
      } finally {
        pendingDetaches = Math.max(0, pendingDetaches - 1);
      }
    });
  }

  function attach() {
    if (!proxyApi?.attach) {
      return Promise.resolve({
        ok: false,
        error: "chrome.webAuthenticationProxy API is unavailable.",
      });
    }
    const gen = ++opGeneration;
    return enqueueOp(async () => {
      if (gen !== opGeneration || pendingDetaches > 0) {
        return {
          ok: false,
          attached: false,
          error: "WebAuthn proxy attach cancelled by detach.",
        };
      }
      if (attached && browserAttached) {
        return { ok: true, attached: true, alreadyAttached: true };
      }
      await proxyApi.attach();
      browserAttached = true;
      if (gen !== opGeneration || pendingDetaches > 0) {
        return {
          ok: false,
          attached: false,
          error: "WebAuthn proxy attach cancelled by detach.",
        };
      }
      attached = true;
      return { ok: true, attached: true };
    });
  }

  function complete(details) {
    if (!proxyApi?.completeGetRequest) {
      return Promise.resolve({
        ok: false,
        error: "chrome.webAuthenticationProxy API is unavailable.",
      });
    }
    const requestId = normalizeRequestId(details?.requestId ?? details?.request_id);
    if (requestId === null) {
      return Promise.resolve({ ok: false, error: "Invalid WebAuthn requestId." });
    }
    const hasError = details?.error && typeof details.error === "object";
    const responseJson =
      typeof details?.responseJson === "string"
        ? details.responseJson
        : typeof details?.response_json === "string"
          ? details.response_json
          : null;
    if (!hasError && (!responseJson || responseJson.length === 0)) {
      return Promise.resolve({
        ok: false,
        error: "Either responseJson or error must be provided.",
      });
    }

    const payload = hasError
      ? {
          requestId,
          error: {
            name:
              typeof details.error.name === "string" && details.error.name.trim()
                ? details.error.name.trim()
                : "NotAllowedError",
            message:
              typeof details.error.message === "string"
                ? details.error.message
                : "WebAuthn iPhone ceremony failed.",
          },
        }
      : {
          requestId,
          responseJson,
        };

    opGeneration += 1;
    return enqueueOp(async () => {
      attached = false;
      pendingRequestIds.delete(requestId);
      let completionError = null;
      try {
        await proxyApi.completeGetRequest(payload);
      } catch (err) {
        completionError = err instanceof Error ? err.message : String(err);
      } finally {
        try {
          await detachCore();
        } catch {
          browserAttached = false;
          attached = false;
        }
      }
      if (completionError !== null) {
        return { ok: false, attached: false, error: completionError };
      }
      return { ok: true, attached: false };
    });
  }

  function ready() {
    return {
      ok: true,
      attached: attached || browserAttached,
      pendingCount: pendingRequestIds.size,
      version: 1,
    };
  }

  return {
    ready,
    attach,
    complete,
    detach,
    isAttached: () => attached,
    pendingCount: () => pendingRequestIds.size,
    registerListeners,
    _handlers: {
      handleGetRequest,
      handleRequestCanceled,
      handleIsUvpaaRequest,
      handleCreateRequest,
    },
  };
}

// Wire up synchronously at top level when running inside Chrome's MV3 service worker.
if (typeof chrome !== "undefined" && chrome && chrome.webAuthenticationProxy) {
  const controller = createWebAuthnProxyController(
    chrome.webAuthenticationProxy,
    (jsonPayload) => {
      if (typeof globalThis.__swarmhubWebAuthnEvent === "function") {
        globalThis.__swarmhubWebAuthnEvent(jsonPayload);
      }
    },
  );
  controller.registerListeners();
  globalThis.__swarmhubWebAuthnProxy = {
    ready: () => controller.ready(),
    attach: () => controller.attach(),
    complete: (details) => controller.complete(details),
    detach: () => controller.detach(),
  };
}

if (typeof module !== "undefined" && module.exports) {
  module.exports = {
    createWebAuthnProxyController,
    parseRequestMetadata,
    normalizeRequestId,
  };
}
