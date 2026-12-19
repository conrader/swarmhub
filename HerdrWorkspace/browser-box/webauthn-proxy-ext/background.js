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
  const pendingRequestIds = new Set();

  function emit(payload) {
    if (typeof emitEvent !== "function") return;
    try {
      emitEvent(JSON.stringify(payload));
    } catch {
      // Never throw from event emission or log payload details.
    }
  }

  function handleGetRequest(requestInfo) {
    if (!attached) return;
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
    if (!attached || !proxyApi?.completeIsUvpaaRequest) return;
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
    if (!attached || !proxyApi?.completeCreateRequest) return;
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

  async function detach() {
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
        if (attached) {
          const msg = err && typeof err.message === "string" ? err.message : "";
          // Idempotent detach: ignore already-detached errors.
          if (!/not attached/i.test(msg)) {
            attached = false;
            throw err;
          }
        }
      }
    }
    attached = false;
    return { ok: true, attached: false };
  }

  async function attach() {
    if (!proxyApi?.attach) {
      return { ok: false, error: "chrome.webAuthenticationProxy API is unavailable." };
    }
    if (attached) {
      return { ok: true, attached: true, alreadyAttached: true };
    }
    await proxyApi.attach();
    attached = true;
    return { ok: true, attached: true };
  }

  async function complete(details) {
    if (!proxyApi?.completeGetRequest) {
      return { ok: false, error: "chrome.webAuthenticationProxy API is unavailable." };
    }
    const requestId = normalizeRequestId(details?.requestId ?? details?.request_id);
    if (requestId === null) {
      return { ok: false, error: "Invalid WebAuthn requestId." };
    }
    const hasError = details?.error && typeof details.error === "object";
    const responseJson =
      typeof details?.responseJson === "string"
        ? details.responseJson
        : typeof details?.response_json === "string"
          ? details.response_json
          : null;
    if (!hasError && (!responseJson || responseJson.length === 0)) {
      return { ok: false, error: "Either responseJson or error must be provided." };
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

    pendingRequestIds.delete(requestId);
    let completionError = null;
    try {
      await proxyApi.completeGetRequest(payload);
    } catch (err) {
      completionError = err instanceof Error ? err.message : String(err);
    } finally {
      try {
        await detach();
      } catch {
        attached = false;
      }
    }
    if (completionError !== null) {
      return { ok: false, attached: false, error: completionError };
    }
    return { ok: true, attached: false };
  }

  function ready() {
    return {
      ok: true,
      attached,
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
