#!/usr/bin/env node
// Stdio JSON-RPC MCP wrapper around Playwright MCP inside the Browser Box container.
//
// Adds two native SwarmHub browser tools on top of Playwright MCP:
//   - browser_fill_saved_login: origin-locked + visible-password-field-locked blind password fill
//     via cdp-visual.mjs (127.0.0.1:9224), never revealing the password to the bot.
//   - browser_narrate: updates the bottom-left atomic narration pill inside the Browser Box so the
//     person watching knows what goal/form step the bot is performing right now.
// Also emits lightweight fallback narrations for Playwright actions when no recent explicit
// narration is active.

import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

const TEMP_PREFIX = ".swarmhub-tmp-";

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

export function resolveBoxFilePaths(filesDir, rawPaths) {
  if (rawPaths === undefined || rawPaths === null) return { ok: true, paths: rawPaths };
  if (!Array.isArray(rawPaths)) {
    return { ok: false, error: "paths must be an array of file paths inside /files." };
  }
  let realRoot;
  try {
    realRoot = fs.realpathSync(filesDir);
  } catch {
    return { ok: false, error: "Browser Box files directory is not available." };
  }
  const rootPrefix = realRoot.endsWith(path.sep) ? realRoot : realRoot + path.sep;
  const resolved = [];
  for (const raw of rawPaths) {
    if (typeof raw !== "string" || !raw.trim()) {
      return { ok: false, error: "Each upload path must be a non-empty file name or /files/<name> path." };
    }
    const candidate = raw.includes("/")
      ? (raw.startsWith("/files/") ? path.join(realRoot, raw.slice("/files/".length)) : path.resolve(realRoot, raw))
      : path.join(realRoot, raw);
    const rel = path.relative(realRoot, candidate);
    if (!rel || rel === "." || rel === ".." || rel.startsWith(".." + path.sep) || path.isAbsolute(rel)) {
      return {
        ok: false,
        error: "Files for upload must be inside /files. Use browser_list_files to see available files.",
      };
    }
    let stat;
    try {
      stat = fs.lstatSync(candidate);
    } catch {
      return {
        ok: false,
        error: `File not found in /files: ${raw}. Use browser_list_files to see available files.`,
      };
    }
    if (stat.isSymbolicLink() || !stat.isFile()) {
      return {
        ok: false,
        error: "Only regular files inside /files can be uploaded.",
      };
    }
    let realTarget;
    try {
      realTarget = fs.realpathSync(candidate);
    } catch {
      return { ok: false, error: `Could not access file in /files: ${raw}.` };
    }
    if (!realTarget.startsWith(rootPrefix)) {
      return {
        ok: false,
        error: "Files for upload must be inside /files. Use browser_list_files to see available files.",
      };
    }
    resolved.push(realTarget);
  }
  return { ok: true, paths: resolved };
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

export function startMcpProxy(options = {}) {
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
  const input = options.stdin || process.stdin;
  const output = options.stdout || process.stdout;
  const errOut = options.stderr || process.stderr;

  const child = spawn(command, args, {
    stdio: ["pipe", "pipe", "pipe"],
    ...(hasFilesDir ? { cwd: filesDir } : {}),
  });
  child.stderr.on("data", (chunk) => errOut.write(chunk));

  const toolsListIds = new Set();

  function writeClient(obj) {
    output.write(JSON.stringify(obj) + "\n");
  }

  function writeChild(objOrLine) {
    if (!child.stdin.writable) return;
    const line = typeof objOrLine === "string" ? objOrLine : JSON.stringify(objOrLine);
    child.stdin.write(line + "\n");
  }

  function sendToolResult(id, text, isError = false) {
    if (id === undefined || id === null) return;
    writeClient({
      jsonrpc: "2.0",
      id,
      result: {
        content: [{ type: "text", text }],
        ...(isError ? { isError: true } : {}),
      },
    });
  }

  attachLineReader(child.stdout, (line) => {
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      output.write(line + "\n");
      return;
    }
    const idKey = msg && msg.id !== undefined && msg.id !== null ? JSON.stringify(msg.id) : null;
    if (idKey && toolsListIds.has(idKey)) {
      toolsListIds.delete(idKey);
      if (msg.result && Array.isArray(msg.result.tools)) {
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
        const payload = { username };
        if (toolArgs.tab !== undefined && toolArgs.tab !== null) {
          payload.tab = toolArgs.tab;
        }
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

      if ((name === "browser_file_upload" || name === "browser_drop") && toolArgs.paths !== undefined) {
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
  const child = startMcpProxy();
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
