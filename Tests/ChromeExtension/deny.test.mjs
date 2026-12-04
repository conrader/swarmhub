import { test } from "node:test";
import assert from "node:assert/strict";
import { denied } from "../../Resources/ChromeExtension/deny.js";

test("deny list", () => {
  for (const method of [
    "Browser.close",
    "Browser.crash",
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
    "SystemInfo.getInfo",
    "Tracing.start",
    "IO.read",
    "",
    "Page",
  ]) {
    assert.ok(denied(method), `${method} is denied`);
  }
  for (const method of [
    "Page.navigate",
    "Runtime.evaluate",
    "Target.setAutoAttach",
    "Target.getTargetInfo",
    "Network.enable",
    "Input.dispatchMouseEvent",
  ]) {
    assert.equal(denied(method), null, `${method} is allowed`);
  }
  assert.equal(denied("Target.detachFromTarget", { sessionId: "C1" }), null, "a child session may go");
  assert.ok(denied("Target.detachFromTarget", { targetId: "T5" }), "not by target id");
  assert.ok(denied("Target.getTargetInfo", { targetId: "T5" }), "not another target's info");
  assert.match(denied("Browser.close"), /Browser\.close is not available/);
});
