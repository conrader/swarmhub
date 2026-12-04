import { test } from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync, existsSync } from "node:fs";

const root = new URL("../../", import.meta.url);
const read = (path) => readFileSync(new URL(path, root), "utf8");

test("manifest pins permissions and the id", () => {
  const manifest = JSON.parse(read("Resources/ChromeExtension/manifest.json"));
  assert.equal(manifest.manifest_version, 3);
  assert.equal(manifest.name, "SwarmHub");
  assert.equal(manifest.minimum_chrome_version, "116");
  assert.deepEqual(manifest.permissions, ["debugger", "tabs", "tabGroups", "storage", "alarms"]);
  assert.equal(manifest.host_permissions, undefined);
  assert.equal(manifest.optional_permissions, undefined);
  assert.equal(manifest.optional_host_permissions, undefined);
  assert.equal(manifest.content_scripts, undefined);
  assert.equal(manifest.externally_connectable, undefined);
  assert.deepEqual(manifest.background, { service_worker: "background.js", type: "module" });
  assert.equal(manifest.action.default_popup, "popup.html");

  const der = Buffer.from(manifest.key, "base64");
  const id = [...createHash("sha256").update(der).digest("hex").slice(0, 32)]
    .map((c) => String.fromCharCode(97 + parseInt(c, 16)))
    .join("");
  const rust = read("HerdrWorkspace/src/browser_box/chrome.rs");
  const pinned = rust.match(/pub\(crate\) const EXTENSION_ID: &str = "([a-p]{32})";/);
  assert.ok(pinned, "EXTENSION_ID in chrome.rs");
  assert.equal(id, pinned[1]);
  assert.notEqual(id, "a".repeat(32));

  for (const file of ["background.js", "link.js", "tabs.js", "deny.js", "popup.html", "popup.js", "INSTALL.txt", "LICENSE-playwright-mcp.txt"]) {
    assert.ok(existsSync(new URL(`Resources/ChromeExtension/${file}`, root)), file);
  }
  assert.match(read("Resources/ChromeExtension/LICENSE-playwright-mcp.txt"), /Apache License\s+Version 2\.0/);
});
