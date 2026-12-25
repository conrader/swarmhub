// box-init.sh in remote-Chrome mode (Konrad's own Chrome): no desktop, socat forwards 127.0.0.1:9222 to the
// mounted cdp.sock, and Playwright MCP speaks stdio. The session's secret arrives as the first stdin line and
// reaches Playwright MCP only through its environment, never argv.
import test from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const INIT = path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "box-init.sh");
const SECRET = "0123456789abcdef".repeat(4);
const SOCAT_ARGS = "TCP-LISTEN:9222,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/run/swarmhub/cdp.sock";
const HELLO = '{"jsonrpc":"2.0","id":1,"method":"hello"}';
const SECOND = '{"jsonrpc":"2.0","method":"second"}';
const DESKTOP = ["Xvnc", "X0tigervnc", "Xvfb", "x11vnc", "google-chrome-stable", "xauth"];

/// Fakes first on PATH: each logs `<name> <argv>` (and the CDP variable it sees) to `log`; playwright-mcp then
/// echoes its stdin.
function rig() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "remote-chrome-"));
  const bin = path.join(dir, "bin");
  fs.mkdirSync(bin);
  const log = path.join(dir, "log");
  const fake = (name, rest = "") => {
    const file = path.join(bin, name);
    fs.writeFileSync(
      file,
      `#!/bin/bash\necho "${name} $*" >> '${log}'\necho "${name}-env \${PLAYWRIGHT_MCP_CDP_ENDPOINT:-}" >> '${log}'\n${rest}\n`,
    );
    fs.chmodSync(file, 0o755);
    return file;
  };
  for (const name of ["socat", ...DESKTOP]) fake(name);
  const mcp = fake("playwright-mcp", "exec cat");
  const lines = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8").split("\n").filter(Boolean) : []);
  return { dir, bin, mcp, lines };
}

function run(r, input) {
  return new Promise((resolve) => {
    const child = spawn("bash", [INIT], {
      env: {
        ...process.env,
        PATH: `${r.bin}:${process.env.PATH}`,
        HOME: r.dir,
        SWARMHUB_MODE: "remote-chrome",
        PLAYWRIGHT_MCP: r.mcp,
        MCP_PROXY: path.join(path.dirname(INIT), "mcp-proxy.mjs"),
      },
      stdio: ["pipe", "pipe", "pipe"],
    });
    let out = "";
    let err = "";
    child.stdout.on("data", (d) => (out += d));
    child.stderr.on("data", (d) => (err += d));
    child.on("close", (code) => resolve({ code, out, err }));
    child.stdin.end(input);
  });
}

/// socat runs in the background; give it a moment to log.
async function settle(r, name) {
  for (let i = 0; i < 40 && !r.lines().some((l) => l.startsWith(`${name} `)); i++) {
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

test("remote-chrome mode forwards cdp.sock and hands the endpoint to Playwright MCP without argv", { timeout: 20000 }, async () => {
  const r = rig();
  const { code, out, err } = await run(r, `${SECRET}\n${HELLO}\n${SECOND}\n`);
  await settle(r, "socat");
  const lines = r.lines();
  assert.equal(code, 0, err);
  // The first line is consumed; the MCP traffic after it comes back.
  assert.equal(out, `${HELLO}\n${SECOND}\n`);
  for (const name of DESKTOP) {
    assert.ok(!lines.some((l) => l.startsWith(`${name} `)), `${name} was started: ${lines}`);
  }
  assert.ok(lines.includes(`socat ${SOCAT_ARGS}`), lines.join("\n"));
  // socat never sees the endpoint.
  assert.ok(lines.includes("socat-env "), lines.join("\n"));
  assert.ok(lines.includes("playwright-mcp --caps vision"), lines.join("\n"));
  // The field guard sits between Playwright MCP and socat's 9222, on a port of its own.
  const guarded = new RegExp(`^playwright-mcp-env http://127\\.0\\.0\\.1:(?!9222/)\\d+/s/${SECRET}$`);
  assert.ok(lines.some((l) => guarded.test(l)), lines.join("\n"));
  // No argv carries the secret, and none names a CDP endpoint.
  const argv = lines.filter((l) => !/^[\w-]+-env /.test(l));
  assert.ok(!argv.some((l) => l.includes(SECRET) || l.includes("--cdp-endpoint")), argv.join("\n"));
  fs.rmSync(r.dir, { recursive: true, force: true });
});

test("a malformed first line exits 2 and starts nothing", { timeout: 20000 }, async () => {
  for (const first of ["", "nope", SECRET.toUpperCase(), SECRET.slice(1), `${SECRET}0`, ` ${SECRET}`, `${SECRET}\r`]) {
    const r = rig();
    const { code, out } = await run(r, `${first}\nhello\n`);
    assert.equal(code, 2, JSON.stringify(first));
    assert.equal(out, "");
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.deepEqual(r.lines(), [], JSON.stringify(first));
    fs.rmSync(r.dir, { recursive: true, force: true });
  }
  // stdin closed before any line.
  const r = rig();
  const { code } = await run(r, "");
  assert.equal(code, 2);
  assert.deepEqual(r.lines(), []);
  fs.rmSync(r.dir, { recursive: true, force: true });
});
