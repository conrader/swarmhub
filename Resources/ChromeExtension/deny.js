// The extension's own method policy: a second gate behind the server's CDP shim, with the same policy so
// both fail closed. It is an ALLOW list, copied from `HerdrWorkspace/src/browser_box/chrome/shim.rs`
// (Tests/ChromeExtension/deny.test.mjs compares the lists, so they cannot drift):
//
// - a method of a domain in SESSION_DOMAINS (the shim's), except the profile-wide Network cookie and cache
//   calls in NETWORK_DENIED and Page.setDownloadBehavior in SESSION_DENIED (both the shim's; downloads stay
//   where the person set them);
// - of Target, only the tab's own session: Target.setAutoAttach, Target.getTargetInfo without a targetId,
//   Target.detachFromTarget by sessionId (one of the tab's child sessions);
// - of Browser, only the window calls the shim allows on a session (BROWSER_ALLOWED; the shim answers them
//   itself, so they are allowed here only to keep one policy).
//
// Everything else is refused: Browser.close and the rest of Browser, Target.createTarget / attachToTarget /
// getTargets and other targets, Storage.*, ServiceWorker.*, IndexedDB.*, CacheStorage.*, SystemInfo.*,
// Tracing.*, unknown domains, and anything that is not "Domain.method".
//
// The end-to-end test (Playwright MCP 0.0.86 navigating and snapshotting, `chrome/e2e_tests.rs`) had nothing
// refused here or in the shim.

export const SESSION_DOMAINS = Object.freeze([
  "Page",
  "Runtime",
  "DOM",
  "CSS",
  "Network",
  "Fetch",
  "Emulation",
  "Input",
  "Log",
  "Accessibility",
  "Overlay",
  "Performance",
  "Security",
  "Debugger",
  "Console",
  "Inspector",
  "IO",
  "Profiler",
  "HeapProfiler",
  "DOMSnapshot",
  "Animation",
  "Audits",
  "Media",
  "Preload",
]);

export const NETWORK_DENIED = Object.freeze([
  "Network.getCookies",
  "Network.setCookie",
  "Network.setCookies",
  "Network.deleteCookies",
  "Network.setCookieControls",
  "Network.clearBrowserCookies",
  "Network.clearBrowserCache",
  "Network.getAllCookies",
]);

/// Refused although the domain is allowed (the shim's SESSION_DENIED).
export const SESSION_DENIED = Object.freeze(["Page.setDownloadBehavior"]);

export const BROWSER_ALLOWED = Object.freeze([
  "Browser.getWindowForTarget",
  "Browser.getWindowBounds",
  "Browser.setWindowBounds",
]);

const DOMAINS = new Set(SESSION_DOMAINS);
const DENIED = new Set([...NETWORK_DENIED, ...SESSION_DENIED]);
const BROWSER = new Set(BROWSER_ALLOWED);

/// Why a CDP method may not be sent to a group tab, or null when it may.
export function denied(method, params = {}) {
  if (typeof method !== "string") return "A CDP method must be a string.";
  const refusal = `${method} is not available in the person's Chrome`;
  const match = /^([A-Za-z]+)\.([A-Za-z]+)$/.exec(method);
  if (!match) return refusal;
  const domain = match[1];
  const p = params && typeof params === "object" ? params : {};
  if (domain === "Target") {
    if (method === "Target.setAutoAttach") return null;
    if (method === "Target.getTargetInfo" && p.targetId === undefined) return null;
    if (method === "Target.detachFromTarget" && typeof p.sessionId === "string" && p.targetId === undefined) {
      return null;
    }
    return refusal;
  }
  if (domain === "Browser") return BROWSER.has(method) ? null : refusal;
  if (!DOMAINS.has(domain) || DENIED.has(method)) return refusal;
  return null;
}
