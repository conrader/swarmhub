#!/usr/bin/env node
// Stdio JSON-RPC MCP wrapper around Playwright MCP inside the Browser Box container.
//
// Adds native SwarmHub browser tools on top of Playwright MCP:
//   - browser_fill_saved_login: origin-locked + visible-password-field-locked blind password fill
//     via cdp-visual.mjs (127.0.0.1:9224), never revealing the password to the bot.
//   - browser_narrate: updates the bottom-left atomic narration pill inside the Browser Box so the
//     person watching knows what goal/form step the bot is performing right now.
//   - browser_list_files: lists files stored in /files for upload/download workflows.
//   - browser_screen_snapshot: captures the full X11 desktop (1280x800) via scrot so the bot can
//     see Chrome's native UI bubbles (Save password, permissions, translate, autofill, OAuth).
//   - browser_chrome_ui_action: dismisses or clicks Chrome native UI popups on X11 via xdotool.
// Also emits lightweight fallback narrations for Playwright actions when no recent explicit
// narration is active.

import { execFile as execFileCb, spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import {
  formatFileUploadFallbackResult,
  resolveBoxFilePaths,
} from "./file-upload.mjs";
import { heldBack } from "./protected-fields.mjs";

export { formatFileUploadFallbackResult, resolveBoxFilePaths };

const execFileAsync = promisify(execFileCb);
const TEMP_PREFIX = ".swarmhub-tmp-";
export const SCREEN_WIDTH = 1280;
export const SCREEN_HEIGHT = 800;

export const EXTRA_TOOLS = [
  {
    name: "browser_fill_saved_login",
    description:
      "Fill a saved password from Chrome's password store into the visible password field on the current page without revealing the password. Origin-locked to the current page's exact origin and refuses to fill unless a visible password input is present. On 2-step or multi-account logins (such as Google, Microsoft, AWS, or Stripe), call without arguments to auto-fill or list available usernames for this origin, or pass username to pick one.",
    inputSchema: {
      $schema: "https://json-schema.org/draft/2020-12/schema",
      type: "object",
      properties: {
        username: {
          type: "string",
          description:
            "Optional saved username or email to select when multiple saved logins exist for this origin.",
        },
        tab: {
          type: "integer",
          minimum: 0,
          description:
            "Optional 0-based tab index to target. Omit to target the currently active/selected browser tab.",
        },
      },
      additionalProperties: false,
    },
    annotations: {
      title: "Fill saved login",
      readOnlyHint: false,
      destructiveHint: false,
      openWorldHint: true,
    },
  },
  {
    name: "browser_narrate",
    description:
      "Show a concise status pill inside the Browser Box describing the current atomic step or form goal you are working on (for example, 'Signing into Google Cloud Console' or 'Filling OAuth consent screen'). Call when starting a meaningful step or form rather than on every individual click.",
    inputSchema: {
      $schema: "https://json-schema.org/draft/2020-12/schema",
      type: "object",
      properties: {
        status: {
          type: "string",
          description:
            "Short atomic description of what you are doing right now (e.g. 'Configuring OAuth redirect URI'). Pass an empty string to clear.",
        },
      },
      required: ["status"],
      additionalProperties: false,
    },
    annotations: {
      title: "Show live status in Browser Box",
      readOnlyHint: false,
      destructiveHint: false,
      openWorldHint: false,
    },
  },
  {
    name: "browser_list_files",
    description:
      "List files stored in the Browser Box (/files), including files uploaded by the person and files downloaded by Chrome. Returns each file's name, absolute /files/... path (ready for browser_file_upload or browser_drop), size in bytes, and modified timestamp.",
    inputSchema: {
      $schema: "https://json-schema.org/draft/2020-12/schema",
      type: "object",
      properties: {},
      additionalProperties: false,
    },
    annotations: {
      title: "List Browser Box files",
      readOnlyHint: true,
      destructiveHint: false,
      openWorldHint: false,
    },
  },
  {
    name: "browser_screen_snapshot",
    description:
      "Capture a screenshot of the full Browser Box X11 desktop (1280x800), including Chrome's address bar, tabs, and native Chrome UI popups (such as 'Save password?', 'Update password', permission prompts, translate, autofill, or OAuth dialogs) that browser_take_screenshot cannot see. Returns a PNG image and a summary of any open Chrome popup/dialog windows.",
    inputSchema: {
      $schema: "https://json-schema.org/draft/2020-12/schema",
      type: "object",
      properties: {},
      additionalProperties: false,
    },
    annotations: {
      title: "Capture full Browser Box screen",
      readOnlyHint: true,
      destructiveHint: false,
      openWorldHint: false,
    },
  },
  {
    name: "browser_chrome_ui_action",
    description:
      "Interact with Chrome's native UI popups and dialogs on the Browser Box X11 screen (1280x800), such as 'Save password?', 'Update password', permission prompts, translate, autofill, or OAuth dialogs. Use action='dismiss_popup' to focus any open Chrome popup and press Escape, or action='click' with integer x (0..1279) and y (0..799) coordinates from browser_screen_snapshot to click a specific button (e.g. Save, Never, Not now, Allow, Block, or close X).",
    inputSchema: {
      $schema: "https://json-schema.org/draft/2020-12/schema",
      type: "object",
      properties: {
        action: {
          type: "string",
          enum: ["dismiss_popup", "click"],
          description:
            "Action to perform on Chrome native UI: 'dismiss_popup' focuses an open popup bubble if present and sends Escape; 'click' moves the X11 pointer and left-clicks at (x, y).",
        },
        x: {
          type: "integer",
          minimum: 0,
          maximum: 1279,
          description:
            "X coordinate on the 1280x800 X11 screen (0..1279). Required when action is 'click'.",
        },
        y: {
          type: "integer",
          minimum: 0,
          maximum: 799,
          description:
            "Y coordinate on the 1280x800 X11 screen (0..799). Required when action is 'click'.",
        },
      },
      required: ["action"],
      additionalProperties: false,
    },
    annotations: {
      title: "Interact with Chrome native UI",
      readOnlyHint: false,
      destructiveHint: false,
      openWorldHint: false,
    },
  },
];

export function listBoxFiles(filesDir = process.env.SWARMHUB_FILES_DIR || "/files") {
  let realRoot;
  try {
    realRoot = fs.realpathSync(filesDir);
  } catch (err) {
    if (err && err.code === "ENOENT") return [];
    throw err;
  }
  const entries = fs.readdirSync(realRoot, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const name = entry.name;
    if (name.startsWith(TEMP_PREFIX)) continue;
    const full = path.join(realRoot, name);
    let stat;
    try {
      stat = fs.lstatSync(full);
    } catch {
      continue;
    }
    if (!stat.isFile()) continue;
    files.push({
      name,
      path: path.posix.join("/files", name),
      size: stat.size,
      modified_ms: Math.floor(stat.mtimeMs),
    });
  }
  files.sort((a, b) => b.modified_ms - a.modified_ms || a.name.localeCompare(b.name));
  return files;
}

function shortHost(urlString) {
  try {
    return new URL(urlString).hostname.replace(/^www\./, "");
  } catch {
    return "";
  }
}

function cleanLabel(text, max = 48) {
  if (typeof text !== "string") return "";
  const one = text.replace(/\s+/g, " ").trim();
  return one.length > max ? one.slice(0, max - 1) + "…" : one;
}

export function describeToolCall(name, args = {}) {
  switch (name) {
    case "browser_navigate": {
      const host = shortHost(args?.url);
      return host ? `Opening ${host}` : "Opening page";
    }
    case "browser_navigate_back":
      return "Going back to previous page";
    case "browser_fill_form": {
      const count = Array.isArray(args?.fields) ? args.fields.length : 0;
      return count > 0 ? `Filling form (${count} ${count === 1 ? "field" : "fields"})` : "Filling form";
    }
    case "browser_type": {
      const el = cleanLabel(args?.element);
      return el ? `Typing into ${el}` : "Typing into form field";
    }
    case "browser_click": {
      const el = cleanLabel(args?.element);
      return el ? `Clicking ${el}` : "Clicking element";
    }
    case "browser_select_option": {
      const el = cleanLabel(args?.element);
      return el ? `Selecting option in ${el}` : "Selecting dropdown option";
    }
    case "browser_file_upload":
      return "Uploading file";
    case "browser_tabs":
      if (args?.action === "new") return "Opening new browser tab";
      if (args?.action === "select") return "Switching browser tab";
      if (args?.action === "close") return "Closing browser tab";
      return "";
    default:
      return "";
  }
}

export function formatFillSavedLoginResult(res) {
  if (!res || res.ok === false) {
    return {
      isError: true,
      text: `Could not fill saved login: ${res?.error || "browser control service unavailable"}`,
    };
  }
  if (res.filled) {
    const who = res.username ? ` for ${res.username}` : "";
    const extra = res.filledUsername ? " (and filled the username field)" : "";
    return {
      isError: false,
      text: `Filled the saved password${who} on ${res.origin}${extra}. The password was entered directly into Chrome and was not revealed. Submit the form when ready.`,
    };
  }
  const list =
    Array.isArray(res.usernames) && res.usernames.length > 0
      ? ` Saved usernames for ${res.origin}: ${res.usernames.join(", ")}.`
      : "";
  switch (res.reason) {
    case "no_saved_login":
      return {
        isError: false,
        text: `No saved login found in Chrome for ${res.origin}.`,
      };
    case "no_password_field":
      return {
        isError: false,
        text: `No visible password field is currently on ${res.origin}, so no password was filled.${list} Advance to the password step first, then call browser_fill_saved_login again.`,
      };
    case "multiple_accounts":
      return {
        isError: false,
        text: `Multiple saved accounts exist for ${res.origin}.${list} Call browser_fill_saved_login again with username set to the account you want.`,
      };
    case "username_not_found":
      return {
        isError: false,
        text: `No saved login matched that username on ${res.origin}.${list}`,
      };
    case "page_changed":
      return {
        isError: true,
        text: `The tab moved to another site (${res.origin}) while the login was looked up, so the password was not filled. Check the page with browser_snapshot, then try again.`,
      };
    case "unsupported_origin":
      return {
        isError: true,
        text: "Saved logins can only be filled on http:// or https:// pages.",
      };
    default:
      return {
        isError: true,
        text: `Could not fill the password field on ${res.origin} (${res.reason || "unknown"}).`,
      };
  }
}

function postControl(controlPort, urlPath, body, timeoutMs = 10000) {
  return new Promise((resolve, reject) => {
    const payload = Buffer.from(JSON.stringify(body || {}), "utf8");
    const req = http.request(
      {
        host: "127.0.0.1",
        port: controlPort,
        path: urlPath,
        method: "POST",
        headers: {
          "content-type": "application/json",
          "content-length": String(payload.length),
        },
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          try {
            resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")));
          } catch (e) {
            reject(e);
          }
        });
      },
    );
    req.on("error", reject);
    req.setTimeout(timeoutMs, () => req.destroy(new Error("control request timeout")));
    req.end(payload);
  });
}

function attachLineReader(stream, onLine) {
  let buf = "";
  stream.setEncoding("utf8");
  stream.on("data", (chunk) => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, idx).replace(/\r$/, "");
      buf = buf.slice(idx + 1);
      if (line.length > 0) onLine(line);
    }
  });
  stream.on("end", () => {
    const rest = buf.replace(/\r$/, "");
    if (rest.length > 0) onLine(rest);
  });
}

export function validateScreenCoords(x, y) {
  if (
    typeof x !== "number" ||
    typeof y !== "number" ||
    !Number.isFinite(x) ||
    !Number.isFinite(y) ||
    !Number.isInteger(x) ||
    !Number.isInteger(y) ||
    x < 0 ||
    x >= SCREEN_WIDTH ||
    y < 0 ||
    y >= SCREEN_HEIGHT
  ) {
    return {
      ok: false,
      error: `Invalid coordinates: x must be an integer in 0..${SCREEN_WIDTH - 1} and y must be an integer in 0..${SCREEN_HEIGHT - 1}.`,
    };
  }
  return { ok: true, x, y };
}

function parseXdotoolGeometry(stdout) {
  if (typeof stdout !== "string") return null;
  const geom = {};
  for (const line of stdout.split(/\r?\n/)) {
    const m = /^(X|Y|WIDTH|HEIGHT)=(-?\d+)$/.exec(line.trim());
    if (m) geom[m[1].toLowerCase()] = Number(m[2]);
  }
  if (
    Number.isFinite(geom.x) &&
    Number.isFinite(geom.y) &&
    Number.isFinite(geom.width) &&
    Number.isFinite(geom.height)
  ) {
    return geom;
  }
  return null;
}

export async function listChromeUiWindows(options = {}) {
  const execFile = options.execFile || execFileAsync;
  const display = options.display !== undefined ? options.display : process.env.DISPLAY;
  if (!display) return [];
  const xEnv = { ...(options.env || process.env), DISPLAY: display };

  let searchOut;
  try {
    const res = await execFile("xdotool", ["search", "--onlyvisible", "--class", "google-chrome"], {
      env: xEnv,
      timeout: 4000,
    });
    searchOut = typeof res === "string" ? res : res?.stdout || "";
  } catch {
    return [];
  }

  const ids = [
    ...new Set(
      searchOut
        .split(/\s+/)
        .map((s) => s.trim())
        .filter((s) => /^\d+$/.test(s)),
    ),
  ].slice(0, 20);

  const windows = [];
  for (const id of ids) {
    let title = "";
    let geom = null;
    let props = "";
    try {
      const r = await execFile("xdotool", ["getwindowname", id], { env: xEnv, timeout: 2000 });
      title = (typeof r === "string" ? r : r?.stdout || "").trim();
    } catch {}
    try {
      const r = await execFile("xdotool", ["getwindowgeometry", "--shell", id], { env: xEnv, timeout: 2000 });
      geom = parseXdotoolGeometry(typeof r === "string" ? r : r?.stdout || "");
    } catch {}
    try {
      const r = await execFile(
        "xprop",
        ["-id", id, "_NET_WM_WINDOW_TYPE", "WM_WINDOW_ROLE", "WM_TRANSIENT_FOR"],
        { env: xEnv, timeout: 2000 },
      );
      props = typeof r === "string" ? r : r?.stdout || "";
    } catch {}

    const hasTransient = /WM_TRANSIENT_FOR\([^)]*\)\s*=/.test(props);
    const isPopupRole = /WM_WINDOW_ROLE\([^)]*\)\s*=\s*"pop-up"/.test(props);
    const isBrowserRole = /WM_WINDOW_ROLE\([^)]*\)\s*=\s*"browser"/.test(props);
    const isDialogType = /_NET_WM_WINDOW_TYPE\([^)]*\)\s*=.*(?:DIALOG|UTILITY|POPUP_MENU|MENU|TOOLTIP|NOTIFICATION)/.test(
      props,
    );
    const isSmallWindow = Boolean(
      geom && (geom.width < SCREEN_WIDTH - 80 || geom.height < SCREEN_HEIGHT - 80) && !isBrowserRole,
    );
    const isPopup = Boolean(hasTransient || isPopupRole || isDialogType || isSmallWindow);

    windows.push({
      id,
      title,
      ...(geom || {}),
      isPopup,
    });
  }
  return windows;
}

export async function captureScreenSnapshot(options = {}) {
  const execFile = options.execFile || execFileAsync;
  const display = options.display !== undefined ? options.display : process.env.DISPLAY;
  const env = options.env || process.env;
  const baseTmpDir = options.tmpDir || os.tmpdir();

  if (!display) {
    return {
      isError: true,
      content: [
        {
          type: "text",
          text: "Screen snapshot is unavailable: no X11 DISPLAY is configured (remote-chrome mode does not have a Browser Box X11 desktop).",
        },
      ],
    };
  }

  const snapDir = fs.mkdtempSync(path.join(baseTmpDir, "swarmhub-screen-"));
  fs.chmodSync(snapDir, 0o700);
  const tmpPath = path.join(snapDir, `screen-${process.pid}-${crypto.randomUUID()}.png`);
  const xEnv = { ...env, DISPLAY: display };

  try {
    await execFile("scrot", ["-z", "-o", tmpPath], { env: xEnv, timeout: 10000 });
    const pngBytes = fs.readFileSync(tmpPath);
    if (!pngBytes || pngBytes.length === 0) {
      throw new Error("scrot produced an empty screenshot");
    }
    const base64 = pngBytes.toString("base64");
    const windows = await listChromeUiWindows({ execFile, display, env });
    const popups = windows.filter((w) => w.isPopup);

    let summary = `Captured full Browser Box X11 screen (${SCREEN_WIDTH}x${SCREEN_HEIGHT}, DISPLAY=${display}).`;
    if (popups.length > 0) {
      const lines = popups.map((w) => {
        const label = w.title ? `"${w.title}"` : "(untitled)";
        const geo =
          Number.isFinite(w.x) && Number.isFinite(w.y) && Number.isFinite(w.width) && Number.isFinite(w.height)
            ? `, x=${w.x}, y=${w.y}, ${w.width}x${w.height}`
            : "";
        return `- ${label} (id=${w.id}${geo})`;
      });
      summary += `\nOpen Chrome popup/dialog windows (${popups.length}):\n${lines.join("\n")}\nUse browser_chrome_ui_action with action="dismiss_popup" or action="click" at (x, y) to interact with these popups.`;
    } else {
      summary += `\nNo separate Chrome popup/dialog X11 windows detected. If a Chrome bubble or prompt is visible in the image, use browser_chrome_ui_action with action="dismiss_popup" or action="click" at (x, y).`;
    }

    return {
      isError: false,
      content: [
        { type: "image", data: base64, mimeType: "image/png" },
        { type: "text", text: summary },
      ],
    };
  } catch (err) {
    const text =
      err && err.code === "ENOENT"
        ? "Screen snapshot is unavailable: scrot is not installed in this environment."
        : `Could not capture Browser Box screen: ${err?.message || String(err)}`;
    return {
      isError: true,
      content: [{ type: "text", text }],
    };
  } finally {
    try {
      fs.rmSync(snapDir, { recursive: true, force: true });
    } catch {}
  }
}

export async function performChromeUiAction(args = {}, options = {}) {
  const execFile = options.execFile || execFileAsync;
  const display = options.display !== undefined ? options.display : process.env.DISPLAY;
  const env = options.env || process.env;

  const action = args?.action;
  if (action !== "dismiss_popup" && action !== "click") {
    return {
      isError: true,
      text: 'Invalid action: expected "dismiss_popup" or "click".',
    };
  }

  if (!display) {
    return {
      isError: true,
      text: "Chrome UI action is unavailable: no X11 DISPLAY is configured (remote-chrome mode does not have a Browser Box X11 desktop).",
    };
  }

  const xEnv = { ...env, DISPLAY: display };

  if (action === "click") {
    const coords = validateScreenCoords(args?.x, args?.y);
    if (!coords.ok) {
      return { isError: true, text: coords.error };
    }
    try {
      await execFile("xdotool", ["mousemove", "--sync", String(coords.x), String(coords.y), "click", "1"], {
        env: xEnv,
        timeout: 10000,
      });
      return {
        isError: false,
        text: `Clicked Chrome UI at (${coords.x}, ${coords.y}) on X11 ${display}.`,
      };
    } catch (err) {
      const text =
        err && err.code === "ENOENT"
          ? "Chrome UI action is unavailable: xdotool is not installed in this environment."
          : `Could not click Chrome UI at (${coords.x}, ${coords.y}): ${err?.message || String(err)}`;
      return { isError: true, text };
    }
  }

  // action === "dismiss_popup"
  try {
    const windows = await listChromeUiWindows({ execFile, display, env });
    const popups = windows.filter((w) => w.isPopup);
    let focusedPopup = null;
    if (popups.length > 0) {
      const target = popups[popups.length - 1];
      try {
        await execFile("xdotool", ["windowactivate", "--sync", target.id], { env: xEnv, timeout: 4000 });
      } catch {
        try {
          await execFile("xdotool", ["windowfocus", "--sync", target.id], { env: xEnv, timeout: 4000 });
        } catch {}
      }
      focusedPopup = target;
    }
    await execFile("xdotool", ["key", "--clearmodifiers", "Escape"], { env: xEnv, timeout: 5000 });
    if (focusedPopup) {
      const label = focusedPopup.title ? `"${focusedPopup.title}"` : "(untitled)";
      return {
        isError: false,
        text: `Focused Chrome popup ${label} (id=${focusedPopup.id}) and sent Escape to dismiss it.`,
      };
    }
    return {
      isError: false,
      text: `Sent Escape to the active X11 window on ${display} to dismiss any open Chrome popup.`,
    };
  } catch (err) {
    const text =
      err && err.code === "ENOENT"
        ? "Chrome UI action is unavailable: xdotool is not installed in this environment."
        : `Could not dismiss Chrome popup: ${err?.message || String(err)}`;
    return { isError: true, text };
  }
}

/** Every text in a tool's answer, with the way to put its checked form back; pictures are left alone. */
function textsOf(node, out = []) {
  if (!node || typeof node !== "object") return out;
  for (const key of Object.keys(node)) {
    if (typeof node[key] === "string") {
      if (key === "type" || key === "mimeType" || (key === "data" && node.type === "image")) continue;
      out.push({ text: node[key], put: (text) => (node[key] = text) });
    } else textsOf(node[key], out);
  }
  return out;
}

/** The rows of `browser_tabs` list: index, current, url. */
export function parseTabs(text) {
  const tabs = [];
  for (const line of String(text || "").split("\n")) {
    const row = /^- (\d+):( \(current\))? \[.*\]\((.*?)\)(?: \[.*\])?$/.exec(line.trim());
    if (row) tabs.push({ index: Number(row[1]), current: Boolean(row[2]), url: row[3] });
  }
  return tabs;
}

export function startMcpProxy(options = {}) {
  // Chrome mode: Playwright's tools as they are, with only their answers checked.
  const protectOnly = Boolean(options.protectOnly);
  const command = options.command || process.env.PLAYWRIGHT_MCP || "/usr/local/bin/playwright-mcp";
  const filesDir = options.filesDir || process.env.SWARMHUB_FILES_DIR || "/files";
  let hasFilesDir = false;
  try {
    fs.accessSync(filesDir, fs.constants.R_OK | fs.constants.W_OK);
    hasFilesDir = true;
  } catch {
    hasFilesDir = false;
  }
  const args = options.args || [
    "--caps",
    "vision",
    "--cdp-endpoint",
    process.env.CDP_ENDPOINT || "http://127.0.0.1:9223",
    ...(hasFilesDir ? ["--output-dir", filesDir] : []),
  ];
  const controlPort = Number(options.controlPort || process.env.CONTROL_PORT || 9224);
  const fileUploadTimeoutMs = Number(
    options.fileUploadTimeoutMs ?? process.env.SWARMHUB_FILE_UPLOAD_TIMEOUT_MS ?? 10000,
  );
  const tabsTimeoutMs = Number(options.tabsTimeoutMs ?? 15000);
  const listTimeoutMs = Number(options.listTimeoutMs ?? 8000);
  const input = options.stdin || process.stdin;
  const output = options.stdout || process.stdout;
  const errOut = options.stderr || process.stderr;
  const x11Options = {
    execFile: options.execFile,
    display: options.display,
    env: options.env,
    tmpDir: options.tmpDir,
  };

  const child = spawn(command, args, {
    stdio: ["pipe", "pipe", "pipe"],
    ...(options.childEnv ? { env: options.childEnv } : {}),
    ...(hasFilesDir ? { cwd: filesDir } : {}),
  });
  child.stderr.on("data", (chunk) => errOut.write(chunk));

  const toolsListIds = new Set();
  const pendingFileUploads = new Map();
  const tabCalls = new Map(); // `browser_tabs` calls in flight: the timer that ends their wait.
  const calls = new Map(); // Tool calls in flight: what their answer must be checked against.
  const ownCalls = new Map(); // Calls this proxy made itself.
  let ownSeq = 0;

  /** Tells box-init that a bot is using the browser, so the pages are drawn (`rest_drawing`). */
  function markUse() {
    const file = process.env.SWARMHUB_USE_FILE;
    if (file) fs.appendFile(file, ".", () => {});
  }
  const using = setInterval(() => calls.size > 0 && markUse(), 5000); // A long call is a use too.
  using.unref();
  child.on("exit", () => clearInterval(using));

  /** Asks Playwright itself, so the tabs are numbered as the bot sees them. Null: it did not say. */
  function listTabs() {
    return new Promise((resolve) => {
      const id = `swarmhub-own-${++ownSeq}`;
      const done = (msg) => {
        clearTimeout(timer);
        ownCalls.delete(id);
        const tabs = (msg?.result?.content || []).flatMap((item) => parseTabs(item?.text));
        resolve(msg?.result?.isError || tabs.length === 0 ? null : tabs);
      };
      const timer = setTimeout(done, listTimeoutMs, null);
      ownCalls.set(id, done);
      writeChild({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "browser_tabs", arguments: { action: "list" } } });
    });
  }

  /** Sends Playwright's answer on without protected values, or holds it back and says why. */
  async function writeChecked(msg) {
    const idKey = msg.id !== undefined && msg.id !== null ? JSON.stringify(msg.id) : null;
    const call = (idKey && calls.get(idKey)) || { tool: "", since: Date.now() };
    if (idKey) calls.delete(idKey);
    const found = textsOf(msg.result ?? msg.error ?? msg.params);
    let checked = null;
    let reason = "the check did not answer";
    try {
      checked = await postControl(controlPort, "/protect", { ...call, texts: found.map((f) => f.text) }, 15000);
      if (checked?.reason) reason = checked.reason;
    } catch {}
    if (checked?.ok && Array.isArray(checked.texts) && checked.texts.length === found.length) {
      found.forEach((f, i) => f.put(checked.texts[i]));
      writeClient(msg);
    } else if (idKey) {
      sendToolResult(msg.id, heldBack(reason), true);
    }
  }
  const swallowedIds = new Set();

  function trackSwallowedId(idKey) {
    swallowedIds.add(idKey);
    if (swallowedIds.size > 200) {
      const oldest = swallowedIds.values().next().value;
      swallowedIds.delete(oldest);
    }
  }

  function clearPendingFileUploads() {
    for (const entry of pendingFileUploads.values()) {
      if (entry.timer) clearTimeout(entry.timer);
    }
    pendingFileUploads.clear();
  }
  child.on("exit", clearPendingFileUploads);
  child.on("exit", () => tabCalls.forEach(clearTimeout));

  /** Playwright lists every tab before it answers these; one that hangs must not keep the bot waiting. */
  function limitTabCall(id, args) {
    if (id === undefined || id === null || !["list", "select", "close"].includes(args.action)) return;
    const idKey = JSON.stringify(id);
    swallowedIds.delete(idKey);
    const timer = setTimeout(() => {
      tabCalls.delete(idKey);
      trackSwallowedId(idKey);
      const which = Number.isInteger(args.index) ? ` of tab ${args.index}` : "";
      sendToolResult(
        id,
        `browser_tabs ${args.action}${which} did not finish within ${Math.round(tabsTimeoutMs / 1000)} s: an open page is not responding. It may still have taken effect. Check with browser_tabs list, and close the page that hangs.`,
        true,
      );
    }, tabsTimeoutMs);
    timer.unref?.();
    tabCalls.set(idKey, timer);
  }

  function writeClient(obj) {
    output.write(JSON.stringify(obj) + "\n");
  }

  function writeChild(objOrLine) {
    if (!child.stdin.writable) return;
    const line = typeof objOrLine === "string" ? objOrLine : JSON.stringify(objOrLine);
    child.stdin.write(line + "\n");
  }

  function sendToolContent(id, content, isError = false) {
    if (id === undefined || id === null) return;
    calls.delete(JSON.stringify(id));
    writeClient({
      jsonrpc: "2.0",
      id,
      result: {
        content,
        ...(isError ? { isError: true } : {}),
      },
    });
  }

  function sendToolResult(id, text, isError = false) {
    sendToolContent(id, [{ type: "text", text }], isError);
  }

  async function runFileUploadFallback(entry, originalReply) {
    const payload = {
      ...(entry.resolvedPaths !== undefined ? { paths: entry.resolvedPaths } : {}),
      cancel: entry.cancel,
    };
    let fallbackRes = null;
    let fallbackErr = "";
    try {
      fallbackRes = await postControl(controlPort, "/file-upload", payload, 15000);
    } catch (err) {
      fallbackErr = err instanceof Error ? err.message : String(err);
    }

    if (fallbackRes && fallbackRes.ok === true) {
      const formatted = formatFileUploadFallbackResult(fallbackRes);
      sendToolResult(entry.id, formatted.text, formatted.isError);
      return;
    }

    if (originalReply) {
      await writeChecked(originalReply);
      return;
    }

    const detail = fallbackRes?.error || fallbackErr || "no upload target found";
    sendToolResult(
      entry.id,
      `File upload timed out waiting for Playwright's file chooser and fallback failed: ${detail}`,
      true,
    );
  }

  attachLineReader(child.stdout, (line) => {
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      errOut.write("mcp-proxy: dropped a line that is not JSON\n"); // It could not be checked.
      return;
    }
    if (msg && ownCalls.has(msg.id)) {
      ownCalls.get(msg.id)(msg);
      return;
    }
    const idKey = msg && msg.id !== undefined && msg.id !== null ? JSON.stringify(msg.id) : null;
    if (idKey && swallowedIds.has(idKey)) {
      swallowedIds.delete(idKey);
      return;
    }
    if (idKey && tabCalls.has(idKey)) {
      clearTimeout(tabCalls.get(idKey));
      tabCalls.delete(idKey);
    }
    if (idKey && pendingFileUploads.has(idKey)) {
      const entry = pendingFileUploads.get(idKey);
      pendingFileUploads.delete(idKey);
      if (entry.timer) clearTimeout(entry.timer);
      const isFailure = Boolean(msg.error || msg.result?.isError);
      if (!isFailure) {
        writeChecked(msg);
        return;
      }
      runFileUploadFallback(entry, msg).catch(() => writeChecked(msg));
      return;
    }
    if (idKey && toolsListIds.has(idKey)) {
      toolsListIds.delete(idKey);
      if (!protectOnly && msg.result && Array.isArray(msg.result.tools)) {
        const existing = new Set(msg.result.tools.map((t) => t?.name));
        for (const extra of EXTRA_TOOLS) {
          if (!existing.has(extra.name)) {
            msg.result.tools.push(extra);
          }
        }
      }
      writeClient(msg);
      return;
    }
    if ((idKey && calls.has(idKey)) || msg?.method === "notifications/message") {
      writeChecked(msg);
      return;
    }
    output.write(line + "\n");
  });

  attachLineReader(input, async (line) => {
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      writeChild(line);
      return;
    }

    if (msg && msg.method === "tools/list" && msg.id !== undefined && msg.id !== null) {
      toolsListIds.add(JSON.stringify(msg.id));
      writeChild(msg);
      return;
    }

    if (msg && msg.method === "tools/call") {
      const name = msg.params?.name;
      const toolArgs = msg.params?.arguments || {};
      markUse();
      if (msg.id !== undefined && msg.id !== null) {
        calls.set(JSON.stringify(msg.id), {
          tool: String(name || ""),
          since: Date.now(),
          ...(typeof toolArgs.filename === "string" ? { filename: toolArgs.filename } : {}),
        });
      }
      // The page's own script may remove a field it reads: learn the values before it runs.
      if (name === "browser_evaluate") {
        await postControl(controlPort, "/protect", { tool: name, since: Date.now(), texts: [] }, 10000).catch(() => {});
      }
      if (name === "browser_tabs") limitTabCall(msg.id, toolArgs);
      if (protectOnly) {
        writeChild(msg);
        return;
      }

      if (name === "browser_narrate") {
        const status = typeof toolArgs.status === "string" ? toolArgs.status : "";
        try {
          const res = await postControl(controlPort, "/narrate", { status, explicit: true }, 4000);
          const shown = res?.status ? `Status shown: ${res.status}` : "Status cleared.";
          sendToolResult(msg.id, shown, false);
        } catch (err) {
          sendToolResult(msg.id, `Could not update status overlay: ${err.message}`, true);
        }
        return;
      }

      if (name === "browser_fill_saved_login") {
        const username = typeof toolArgs.username === "string" ? toolArgs.username : "";
        const tab = toolArgs.tab ?? null;
        if (tab !== null && (!Number.isInteger(tab) || tab < 0)) {
          sendToolResult(msg.id, "Could not fill saved login: tab must be a non-negative whole number.", true);
          return;
        }
        // Without a sure answer nothing is filled: another tab can have another site's login page.
        const tabs = await listTabs();
        const wanted = tabs?.find((t) => (tab === null ? t.current : t.index === tab));
        if (!wanted) {
          const why = !tabs
            ? "the open tabs could not be listed, so it is not known which page is meant"
            : tab === null
              ? "no open tab is the current one; select one with browser_tabs"
              : `tab ${tab} does not exist (${tabs.length} open)`;
          sendToolResult(msg.id, `Could not fill saved login: ${why}. Nothing was filled.`, true);
          return;
        }
        const payload = { username, listedTab: { index: wanted.index, url: wanted.url } };
        try {
          const res = await postControl(controlPort, "/fill-saved-login", payload, 12000);
          const formatted = formatFillSavedLoginResult(res);
          sendToolResult(msg.id, formatted.text, formatted.isError);
        } catch (err) {
          sendToolResult(msg.id, `Could not fill saved login: ${err.message}`, true);
        }
        return;
      }

      if (name === "browser_list_files") {
        try {
          const files = listBoxFiles(filesDir);
          if (files.length === 0) {
            sendToolResult(msg.id, "No files are currently stored in /files.", false);
          } else {
            const lines = files.map(
              (f) => `- ${f.name} (${f.size} bytes, path: ${f.path})`,
            );
            sendToolResult(
              msg.id,
              `Browser Box files in /files (${files.length}):\n${lines.join("\n")}\n\nPass the /files/... path to browser_file_upload or browser_drop to upload a file to a page.`,
              false,
            );
          }
        } catch (err) {
          sendToolResult(msg.id, `Could not list Browser Box files: ${err.message}`, true);
        }
        return;
      }

      if (name === "browser_screen_snapshot") {
        const snap = await captureScreenSnapshot(x11Options);
        sendToolContent(msg.id, snap.content, snap.isError);
        return;
      }

      if (name === "browser_chrome_ui_action") {
        const res = await performChromeUiAction(toolArgs, x11Options);
        sendToolResult(msg.id, res.text, res.isError);
        return;
      }

      if (name === "browser_file_upload") {
        let resolvedPaths = undefined;
        const isCancel =
          toolArgs.paths === undefined ||
          toolArgs.paths === null ||
          (Array.isArray(toolArgs.paths) && toolArgs.paths.length === 0);
        if (toolArgs.paths !== undefined && toolArgs.paths !== null) {
          const checked = resolveBoxFilePaths(filesDir, toolArgs.paths);
          if (!checked.ok) {
            sendToolResult(msg.id, checked.error, true);
            return;
          }
          resolvedPaths = checked.paths;
          msg = {
            ...msg,
            params: {
              ...msg.params,
              arguments: {
                ...toolArgs,
                paths: checked.paths,
              },
            },
          };
        }
        if (msg.id !== undefined && msg.id !== null) {
          const idKey = JSON.stringify(msg.id);
          swallowedIds.delete(idKey);
          const existing = pendingFileUploads.get(idKey);
          if (existing?.timer) {
            clearTimeout(existing.timer);
          }
          const entry = {
            id: msg.id,
            resolvedPaths,
            cancel: isCancel,
            timer: null,
          };
          if (fileUploadTimeoutMs > 0) {
            entry.timer = setTimeout(() => {
              if (!pendingFileUploads.has(idKey)) return;
              pendingFileUploads.delete(idKey);
              trackSwallowedId(idKey);
              runFileUploadFallback(entry, null).catch(() => {});
            }, fileUploadTimeoutMs);
            entry.timer.unref?.();
          }
          pendingFileUploads.set(idKey, entry);
        }
      } else if (name === "browser_drop" && toolArgs.paths !== undefined) {
        const checked = resolveBoxFilePaths(filesDir, toolArgs.paths);
        if (!checked.ok) {
          sendToolResult(msg.id, checked.error, true);
          return;
        }
        msg = {
          ...msg,
          params: {
            ...msg.params,
            arguments: {
              ...toolArgs,
              paths: checked.paths,
            },
          },
        };
      }

      const fallback = describeToolCall(name, toolArgs);
      if (fallback) {
        postControl(controlPort, "/narrate", { status: fallback, explicit: false }, 2000).catch(() => {});
      }
    }

    writeChild(msg);
  });

  input.on("end", () => {
    try {
      child.stdin.end();
    } catch {}
  });

  return child;
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  let options = {};
  if (process.env.SWARMHUB_MODE === "remote-chrome") {
    // The person's own Chrome: the same guard, in this process, between Playwright and the bridge's socket.
    // The endpoint holds the session's secret, so it goes on in the environment only, never in argv.
    const { startVisualProxy } = await import("./cdp-visual.mjs");
    const endpoint = new URL(process.env.PLAYWRIGHT_MCP_CDP_ENDPOINT);
    const guard = await startVisualProxy({ protectOnly: true, upstreamPort: Number(endpoint.port), listenPort: 0, controlPort: 0 });
    endpoint.port = String(guard.cdpPort);
    options = {
      protectOnly: true,
      args: ["--caps", "vision"],
      controlPort: guard.controlPort,
      childEnv: { ...process.env, PLAYWRIGHT_MCP_CDP_ENDPOINT: endpoint.href },
    };
  }
  const child = startMcpProxy(options);
  const stop = () => {
    try {
      child.kill("SIGTERM");
    } catch {}
  };
  process.on("SIGTERM", stop);
  process.on("SIGINT", stop);
  child.on("exit", (code, signal) => {
    process.exit(signal ? 1 : (code ?? 0));
  });
}
