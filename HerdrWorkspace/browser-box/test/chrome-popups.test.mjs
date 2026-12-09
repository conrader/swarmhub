import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import { fileURLToPath } from "node:url";

import {
  EXTRA_TOOLS,
  captureScreenSnapshot,
  performChromeUiAction,
  startMcpProxy,
  validateScreenCoords,
} from "../mcp-proxy.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BOX_DIR = path.resolve(HERE, "..");
const TOOLS_JSON_PATH = path.resolve(BOX_DIR, "..", "src", "browser_box", "tools.json");

// Minimal 1x1 PNG header/bytes for mock scrot output
const SAMPLE_PNG = Buffer.from(
  "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082",
  "hex",
);

/**
 * Lightweight strict XML well-formedness checker (tags balanced, valid declaration,
 * no unclosed comments or tags) so the test has zero external binary dependencies.
 */
function assertWellFormedXml(xml) {
  assert.match(xml, /^\s*<\?xml\s+version="1\.0"\s+encoding="UTF-8"\?>/);
  const stripped = xml
    .replace(/<\?xml[\s\S]*?\?>/, "")
    .replace(/<!--[\s\S]*?-->/g, "");
  assert.ok(!stripped.includes("<!--") && !stripped.includes("-->"), "unclosed XML comment");
  const stack = [];
  const tagRe = /<(\/?)([A-Za-z_][\w:.-]*)([^>]*)>/g;
  let match;
  let rootCount = 0;
  while ((match = tagRe.exec(stripped)) !== null) {
    const [, closing, name, attrs] = match;
    const selfClosing = attrs.trim().endsWith("/");
    if (closing) {
      assert.ok(stack.length > 0, `unexpected closing tag </${name}>`);
      const top = stack.pop();
      assert.equal(top, name, `mismatched XML tag: expected </${top}>, got </${name}>`);
    } else if (!selfClosing) {
      if (stack.length === 0) rootCount += 1;
      stack.push(name);
    }
  }
  assert.equal(rootCount, 1, "XML must have exactly one root element");
  assert.deepEqual(stack, [], `unclosed XML tags: ${stack.join(", ")}`);
}

test("browser_screen_snapshot and browser_chrome_ui_action match between mcp-proxy.mjs and tools.json", () => {
  const toolsJson = JSON.parse(fs.readFileSync(TOOLS_JSON_PATH, "utf8"));
  assert.ok(Array.isArray(toolsJson.tools));

  for (const toolName of ["browser_screen_snapshot", "browser_chrome_ui_action"]) {
    const proxyTool = EXTRA_TOOLS.find((t) => t.name === toolName);
    const rustTool = toolsJson.tools.find((t) => t.name === toolName);
    assert.ok(proxyTool, `${toolName} missing from EXTRA_TOOLS`);
    assert.ok(rustTool, `${toolName} missing from HerdrWorkspace/src/browser_box/tools.json`);
    assert.deepEqual(proxyTool, rustTool, `${toolName} schema mismatch between mcp-proxy.mjs and tools.json`);
  }
});

test("validateScreenCoords enforces strict integer bounds (0..1279 x 0..799)", () => {
  for (const [x, y] of [
    [0, 0],
    [1279, 799],
    [640, 400],
    [1024, 95],
  ]) {
    assert.deepEqual(validateScreenCoords(x, y), { ok: true, x, y });
  }

  for (const [x, y] of [
    [-1, 0],
    [0, -1],
    [1280, 0],
    [0, 800],
    [9999, 10],
    [10.5, 20],
    [10, 20.1],
    [NaN, 10],
    [10, Infinity],
    ["10", 20],
    [10, "20"],
    [undefined, 20],
    [10, null],
  ]) {
    const res = validateScreenCoords(x, y);
    assert.equal(res.ok, false, `expected rejection for (${String(x)}, ${String(y)})`);
  }
});

test("performChromeUiAction rejects invalid coordinates without invoking execFile", async () => {
  const calls = [];
  const fakeExec = async (cmd, args, opts) => {
    calls.push({ cmd, args, opts });
    return { stdout: "", stderr: "" };
  };

  for (const badArgs of [
    { action: "click", x: -1, y: 10 },
    { action: "click", x: 1280, y: 10 },
    { action: "click", x: 10, y: 800 },
    { action: "click", x: 12.5, y: 10 },
    { action: "click" },
    { action: "bogus" },
  ]) {
    const res = await performChromeUiAction(badArgs, { execFile: fakeExec, display: ":1" });
    assert.equal(res.isError, true, `expected error for ${JSON.stringify(badArgs)}`);
  }
  assert.equal(calls.length, 0, "execFile must never be called on invalid input");
});

test("performChromeUiAction executes xdotool click and dismiss_popup with arg arrays", async () => {
  const calls = [];
  const fakeExec = async (cmd, args, opts) => {
    calls.push({ cmd, args, display: opts?.env?.DISPLAY });
    if (cmd === "xdotool" && args[0] === "search") {
      return { stdout: "1001\n2002\n", stderr: "" };
    }
    if (cmd === "xdotool" && args[0] === "getwindowname") {
      return { stdout: args[1] === "2002" ? "Save password?\n" : "Example - Google Chrome\n", stderr: "" };
    }
    if (cmd === "xdotool" && args[0] === "getwindowgeometry") {
      return {
        stdout:
          args[2] === "2002"
            ? "WINDOW=2002\nX=910\nY=84\nWIDTH=340\nHEIGHT=210\n"
            : "WINDOW=1001\nX=0\nY=0\nWIDTH=1280\nHEIGHT=800\n",
        stderr: "",
      };
    }
    if (cmd === "xprop") {
      if (args[1] === "2002") {
        return {
          stdout:
            "_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_DIALOG\nWM_TRANSIENT_FOR(WINDOW): window id # 0x3e9\n",
          stderr: "",
        };
      }
      return {
        stdout: '_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_NORMAL\nWM_WINDOW_ROLE(STRING) = "browser"\n',
        stderr: "",
      };
    }
    return { stdout: "", stderr: "" };
  };

  // Click action
  const clickRes = await performChromeUiAction(
    { action: "click", x: 1120, y: 240 },
    { execFile: fakeExec, display: ":1" },
  );
  assert.equal(clickRes.isError, false);
  assert.match(clickRes.text, /1120, 240/);
  assert.deepEqual(calls[0], {
    cmd: "xdotool",
    args: ["mousemove", "--sync", "1120", "240", "click", "1"],
    display: ":1",
  });

  // Dismiss popup action focuses the popup window and sends Escape
  calls.length = 0;
  const dismissRes = await performChromeUiAction(
    { action: "dismiss_popup" },
    { execFile: fakeExec, display: ":1" },
  );
  assert.equal(dismissRes.isError, false);
  assert.match(dismissRes.text, /Save password\?/);
  assert.ok(
    calls.some((c) => c.cmd === "xdotool" && c.args[0] === "windowactivate" && c.args[2] === "2002"),
    "expected windowactivate on popup 2002",
  );
  assert.ok(
    calls.some((c) => c.cmd === "xdotool" && c.args[0] === "key" && c.args[2] === "Escape"),
    "expected xdotool Escape key",
  );

  // Missing DISPLAY fails gracefully (e.g. remote-chrome mode)
  const noDisplayRes = await performChromeUiAction(
    { action: "dismiss_popup" },
    { execFile: fakeExec, display: "" },
  );
  assert.equal(noDisplayRes.isError, true);
  assert.match(noDisplayRes.text, /DISPLAY/);
});

test("captureScreenSnapshot captures PNG, lists open Chrome popups, and cleans up temp file", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-snap-test-"));
  let capturedTmpPath = null;
  let capturedDirMode = null;

  const fakeExec = async (cmd, args) => {
    if (cmd === "scrot") {
      assert.equal(args[0], "-z");
      assert.equal(args[1], "-o");
      capturedTmpPath = args[2];
      capturedDirMode = fs.statSync(path.dirname(capturedTmpPath)).mode & 0o777;
      fs.writeFileSync(capturedTmpPath, SAMPLE_PNG);
      return { stdout: "", stderr: "" };
    }
    if (cmd === "xdotool" && args[0] === "search") {
      return { stdout: "1001\n2002\n", stderr: "" };
    }
    if (cmd === "xdotool" && args[0] === "getwindowname") {
      return { stdout: args[1] === "2002" ? "Save password?\n" : "Google Chrome\n", stderr: "" };
    }
    if (cmd === "xdotool" && args[0] === "getwindowgeometry") {
      return {
        stdout:
          args[2] === "2002"
            ? "WINDOW=2002\nX=910\nY=84\nWIDTH=340\nHEIGHT=210\n"
            : "WINDOW=1001\nX=0\nY=0\nWIDTH=1280\nHEIGHT=800\n",
        stderr: "",
      };
    }
    if (cmd === "xprop") {
      return {
        stdout:
          args[1] === "2002"
            ? "_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_DIALOG\n"
            : '_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_NORMAL\nWM_WINDOW_ROLE(STRING) = "browser"\n',
        stderr: "",
      };
    }
    return { stdout: "", stderr: "" };
  };

  try {
    const snap = await captureScreenSnapshot({ execFile: fakeExec, display: ":1", tmpDir });
    assert.equal(snap.isError, false);
    assert.equal(snap.content.length, 2);
    assert.equal(snap.content[0].type, "image");
    assert.equal(snap.content[0].mimeType, "image/png");
    assert.equal(snap.content[0].data, SAMPLE_PNG.toString("base64"));
    assert.equal(snap.content[1].type, "text");
    assert.match(snap.content[1].text, /Save password\?/);
    assert.match(snap.content[1].text, /340x210/);
    assert.ok(capturedTmpPath, "scrot should receive a temp path");
    assert.equal(capturedDirMode, 0o700, "temp screenshot directory must be private (0700)");
    assert.equal(fs.existsSync(capturedTmpPath), false, "temp screenshot file must be cleaned up");
    assert.equal(fs.existsSync(path.dirname(capturedTmpPath)), false, "private temp screenshot directory must be cleaned up");

    // Missing DISPLAY fails gracefully
    const noDisplay = await captureScreenSnapshot({ execFile: fakeExec, display: "", tmpDir });
    assert.equal(noDisplay.isError, true);
    assert.match(noDisplay.content[0].text, /DISPLAY/);

    // Missing scrot binary fails gracefully
    const enoentExec = async () => {
      const err = new Error("spawn scrot ENOENT");
      err.code = "ENOENT";
      throw err;
    };
    const noScrot = await captureScreenSnapshot({ execFile: enoentExec, display: ":1", tmpDir });
    assert.equal(noScrot.isError, true);
    assert.match(noScrot.content[0].text, /scrot/);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("mcp-proxy advertises and routes browser_screen_snapshot and browser_chrome_ui_action over JSON-RPC", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-mcp-ui-test-"));
  const fakeScript = path.join(dir, "fake-mcp.mjs");
  fs.writeFileSync(
    fakeScript,
    `
import readline from "node:readline";
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (msg.method === "tools/list") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { tools: [{ name: "browser_click" }] } }) + "\\n");
  }
});
`,
  );

  const execCalls = [];
  const fakeExec = async (cmd, args) => {
    execCalls.push({ cmd, args });
    if (cmd === "scrot") {
      fs.writeFileSync(args[2], SAMPLE_PNG);
      return { stdout: "", stderr: "" };
    }
    return { stdout: "", stderr: "" };
  };

  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const child = startMcpProxy({
    command: process.execPath,
    args: [fakeScript],
    controlPort: 1,
    stdin,
    stdout,
    stderr,
    execFile: fakeExec,
    display: ":1",
    tmpDir: dir,
  });

  const replies = [];
  let buf = "";
  stdout.setEncoding("utf8");
  stdout.on("data", (chunk) => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (line) replies.push(JSON.parse(line));
    }
  });

  const waitReply = async (id) => {
    for (let i = 0; i < 100; i++) {
      const found = replies.find((r) => r.id === id);
      if (found) return found;
      await new Promise((r) => setTimeout(r, 20));
    }
    throw new Error(`Timed out waiting for reply ${id}`);
  };

  try {
    stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }) + "\n");
    const listReply = await waitReply(1);
    const names = listReply.result.tools.map((t) => t.name);
    assert.ok(names.includes("browser_screen_snapshot"));
    assert.ok(names.includes("browser_chrome_ui_action"));

    stdin.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: { name: "browser_screen_snapshot", arguments: {} },
      }) + "\n",
    );
    const snapReply = await waitReply(2);
    assert.equal(snapReply.result.isError, undefined);
    assert.equal(snapReply.result.content[0].type, "image");
    assert.equal(snapReply.result.content[0].mimeType, "image/png");

    stdin.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 3,
        method: "tools/call",
        params: { name: "browser_chrome_ui_action", arguments: { action: "click", x: 500, y: 300 } },
      }) + "\n",
    );
    const clickReply = await waitReply(3);
    assert.equal(clickReply.result.isError, undefined);
    assert.ok(
      execCalls.some(
        (c) =>
          c.cmd === "xdotool" &&
          c.args.join(" ") === "mousemove --sync 500 300 click 1",
      ),
    );

    stdin.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 4,
        method: "tools/call",
        params: { name: "browser_chrome_ui_action", arguments: { action: "click", x: 1280, y: 300 } },
      }) + "\n",
    );
    const badClickReply = await waitReply(4);
    assert.equal(badClickReply.result.isError, true);
  } finally {
    stdin.end();
    child.kill("SIGTERM");
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("Dockerfile, openbox-rc.xml, box-init.sh, and policy.json configure Openbox + X11 tools safely", () => {
  const dockerfile = fs.readFileSync(path.join(BOX_DIR, "Dockerfile"), "utf8");
  for (const pkg of ["openbox", "xdotool", "scrot", "x11-utils"]) {
    assert.match(dockerfile, new RegExp(`\\b${pkg}\\b`), `Dockerfile must install ${pkg}`);
  }
  assert.match(dockerfile, /COPY\s+openbox-rc\.xml\s+\/opt\/swarmhub\/openbox-rc\.xml/);

  const openboxXml = fs.readFileSync(path.join(BOX_DIR, "openbox-rc.xml"), "utf8");
  assertWellFormedXml(openboxXml);
  assert.match(openboxXml, /<focusNew>yes<\/focusNew>/);
  assert.match(openboxXml, /<followMouse>no<\/followMouse>/);
  assert.match(openboxXml, /<decor>no<\/decor>/);
  assert.match(openboxXml, /<maximized>yes<\/maximized>/);
  assert.match(openboxXml, /<layer>above<\/layer>/);

  const boxInit = fs.readFileSync(path.join(BOX_DIR, "box-init.sh"), "utf8");
  const xvncIdx = boxInit.indexOf("Xvnc :1");
  const openboxIdx = boxInit.indexOf("openbox --config-file /opt/swarmhub/openbox-rc.xml");
  const chromeIdx = boxInit.indexOf("run_chrome &");
  assert.ok(xvncIdx !== -1, "box-init.sh must start Xvnc :1");
  assert.ok(openboxIdx !== -1, "box-init.sh must start openbox with /opt/swarmhub/openbox-rc.xml");
  assert.ok(chromeIdx !== -1, "box-init.sh must start run_chrome");
  assert.ok(xvncIdx < openboxIdx && openboxIdx < chromeIdx, "openbox must start after Xvnc and before Chrome");

  const policy = JSON.parse(fs.readFileSync(path.join(BOX_DIR, "policy.json"), "utf8"));
  assert.equal(policy.PasswordManagerEnabled, true);
  assert.ok(policy.URLBlocklist.includes("chrome://password-manager/*"));
  assert.ok(policy.URLBlocklist.includes("chrome://settings/passwords/*"));
});
