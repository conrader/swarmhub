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
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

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
];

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
  const args = options.args || [
    "--caps",
    "vision",
    "--cdp-endpoint",
    process.env.CDP_ENDPOINT || "http://127.0.0.1:9223",
  ];
  const controlPort = Number(options.controlPort || process.env.CONTROL_PORT || 9224);
  const input = options.stdin || process.stdin;
  const output = options.stdout || process.stdout;
  const errOut = options.stderr || process.stderr;

  const child = spawn(command, args, { stdio: ["pipe", "pipe", "pipe"] });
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
        try {
          const res = await postControl(controlPort, "/fill-saved-login", { username }, 12000);
          const formatted = formatFillSavedLoginResult(res);
          sendToolResult(msg.id, formatted.text, formatted.isError);
        } catch (err) {
          sendToolResult(msg.id, `Could not fill saved login: ${err.message}`, true);
        }
        return;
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
