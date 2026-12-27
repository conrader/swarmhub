import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { denied, SESSION_DOMAINS, NETWORK_DENIED, SESSION_DENIED, BROWSER_ALLOWED } from "../../Resources/ChromeExtension/deny.js";

const shim = readFileSync(new URL("../../HerdrWorkspace/src/browser_box/chrome/shim.rs", import.meta.url), "utf8");

/// The quoted strings of `const NAME: [&str; N] = [ ... ];` in shim.rs.
function rustList(name) {
  const found = shim.match(new RegExp(`const ${name}: \\[&str; (\\d+)\\] = \\[([^\\]]*)\\];`));
  assert.ok(found, `${name} in shim.rs`);
  const items = [...found[2].matchAll(/"([^"]*)"/g)].map((m) => m[1]);
  assert.equal(items.length, Number(found[1]));
  return items;
}

test("the allow list is the shim's", () => {
  assert.deepEqual([...SESSION_DOMAINS], rustList("SESSION_DOMAINS"));
  assert.deepEqual([...NETWORK_DENIED], rustList("NETWORK_DENIED"));
  assert.deepEqual([...SESSION_DENIED], rustList("SESSION_DENIED"));
  assert.ok(SESSION_DENIED.includes("Page.setDownloadBehavior"));
  for (const method of BROWSER_ALLOWED) assert.ok(shim.includes(`"${method}" =>`), `${method} in the shim's session subset`);
  for (const method of ["Target.setAutoAttach", "Target.detachFromTarget", "Target.getTargetInfo"]) {
    assert.ok(shim.includes(`"${method}"`), method);
  }
});

test("deny list", () => {
  for (const method of [
    "Browser.close",
    "Browser.crash",
    "Browser.grantPermissions",
    "Target.createTarget",
    "Target.closeTarget",
    "Target.attachToTarget",
    "Target.getTargets",
    "Target.createBrowserContext",
    "Storage.clearDataForOrigin",
    "Storage.clearCookies",
    "Storage.getCookies",
    "Storage.clearDataForStorageKey",
    "Network.clearBrowserCookies",
    "Network.clearBrowserCache",
    "Network.getAllCookies",
    "Network.getCookies",
    "Network.setCookie",
    "Network.deleteCookies",
    "Page.setDownloadBehavior",
    "SystemInfo.getInfo",
    "Tracing.start",
    "ServiceWorker.enable",
    "IndexedDB.requestDatabase",
    "CacheStorage.requestEntries",
    "Unknown.method",
    "page.navigate",
    "Page.",
    "",
    "Page",
    undefined,
  ]) {
    assert.ok(denied(method), `${method} is denied`);
  }
  for (const method of [
    "Page.navigate",
    "Runtime.evaluate",
    "Target.setAutoAttach",
    "Target.getTargetInfo",
    "Network.enable",
    "Fetch.enable",
    "IO.read",
    "Input.dispatchMouseEvent",
    "Browser.getWindowForTarget",
  ]) {
    assert.equal(denied(method), null, `${method} is allowed`);
  }
  assert.equal(denied("Target.detachFromTarget", { sessionId: "C1" }), null, "a child session may go");
  assert.ok(denied("Target.detachFromTarget", { targetId: "T5" }), "not by target id");
  assert.ok(denied("Target.getTargetInfo", { targetId: "T5" }), "not another target's info");
  assert.match(denied("Browser.close"), /Browser\.close is not available/);
});

test("the refusal is the shim's and names no one", () => {
  const text = shim.match(/"\{method\}( is not available in [^"]*)"/);
  assert.ok(text, "the refusal in shim.rs");
  assert.equal(denied("Browser.close"), `Browser.close${text[1]}`);
  assert.equal(text[1], " is not available in the person's Chrome");
});
