// The extension's own deny list, a second gate behind the server's CDP shim (which forwards only an allow
// list of session methods). Whatever the server sends, these never reach chrome.debugger.
//
// Denied:
// - Browser.*                        the whole browser (close, crash, permissions, downloads)
// - Target.*                         other targets, except on the tab's own session:
//     Target.setAutoAttach             (iframes and workers of this tab),
//     Target.getTargetInfo             without a targetId (this tab's own info),
//     Target.detachFromTarget          by sessionId (one of this tab's child sessions)
// - Storage.*                        profile-wide storage and cookies (clearDataForOrigin, clearCookies,
//                                    clearDataForStorageKey, getCookies, setCookies, ...)
// - Network.clearBrowserCookies, Network.clearBrowserCache, and the profile-wide cookie calls
//   Network.getAllCookies, getCookies, setCookie, setCookies, deleteCookies, setCookieControls
//   (the same list as the shim's NETWORK_DENIED)
// - SystemInfo.*, Tracing.*, IO.*
// - anything that is not "Domain.method"
//
// IO.* is denied as the Task 7 brief says, although the shim allows it: Playwright reads streams with
// IO.read for PDFs and response bodies taken as streams, which Playwright MCP 0.0.86 with --caps vision
// does not use. Revisit after the end-to-end run (Task 8) shows what a page session sends.

const DENIED_DOMAINS = new Set(["Browser", "Storage", "SystemInfo", "Tracing", "IO"]);

const DENIED_METHODS = new Set([
  "Network.clearBrowserCookies",
  "Network.clearBrowserCache",
  "Network.getAllCookies",
  "Network.getCookies",
  "Network.setCookie",
  "Network.setCookies",
  "Network.deleteCookies",
  "Network.setCookieControls",
]);

/// Why a CDP method may not be sent to a group tab, or null when it may.
export function denied(method, params = {}) {
  const refusal = `${method} is not available in Konrad's Chrome`;
  if (typeof method !== "string") return "A CDP method must be a string.";
  const dot = method.indexOf(".");
  if (dot <= 0 || dot === method.length - 1) return refusal;
  const domain = method.slice(0, dot);
  if (DENIED_DOMAINS.has(domain) || DENIED_METHODS.has(method)) return refusal;
  if (domain === "Target") {
    const p = params ?? {};
    if (method === "Target.setAutoAttach") return null;
    if (method === "Target.getTargetInfo" && p.targetId === undefined) return null;
    if (method === "Target.detachFromTarget" && typeof p.sessionId === "string" && p.targetId === undefined) {
      return null;
    }
    return refusal;
  }
  return null;
}
