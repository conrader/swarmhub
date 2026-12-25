import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";

import {
  listBoxFiles,
  resolveBoxFilePaths,
  startMcpProxy,
} from "../mcp-proxy.mjs";

function makeTempFilesDir() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-files-test-"));
  const filesDir = path.join(root, "files");
  const secretDir = path.join(root, "profile");
  fs.mkdirSync(filesDir);
  fs.mkdirSync(secretDir);
  fs.writeFileSync(path.join(secretDir, "Login Data"), "secret-passwords");
  return { root, filesDir, secretDir };
}

test("listBoxFiles returns regular files sorted newest-first and skips temp files and symlinks", () => {
  const { root, filesDir, secretDir } = makeTempFilesDir();
  try {
    const older = path.join(filesDir, "older.pdf");
    const newer = path.join(filesDir, "newer.csv");
    fs.writeFileSync(older, "old");
    fs.writeFileSync(newer, "new-data");
    fs.utimesSync(older, new Date(1_700_000_000_000), new Date(1_700_000_000_000));
    fs.utimesSync(newer, new Date(1_700_000_100_000), new Date(1_700_000_100_000));
    fs.writeFileSync(path.join(filesDir, ".swarmhub-tmp-123"), "staging");
    fs.symlinkSync(path.join(secretDir, "Login Data"), path.join(filesDir, "link.db"));
    fs.mkdirSync(path.join(filesDir, "subdir"));

    const listed = listBoxFiles(filesDir);
    assert.deepEqual(
      listed.map((f) => ({ name: f.name, path: f.path, size: f.size })),
      [
        { name: "newer.csv", path: "/files/newer.csv", size: 8 },
        { name: "older.pdf", path: "/files/older.pdf", size: 3 },
      ],
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("resolveBoxFilePaths allows /files paths and bare names, and blocks escapes and symlinks", () => {
  const { root, filesDir, secretDir } = makeTempFilesDir();
  try {
    const invoice = path.join(filesDir, "invoice.pdf");
    fs.writeFileSync(invoice, "pdf-bytes");
    fs.symlinkSync(path.join(secretDir, "Login Data"), path.join(filesDir, "escape.db"));

    const okBare = resolveBoxFilePaths(filesDir, ["invoice.pdf"]);
    assert.equal(okBare.ok, true);
    assert.deepEqual(okBare.paths, [fs.realpathSync(invoice)]);

    const okPrefixed = resolveBoxFilePaths(filesDir, ["/files/invoice.pdf"]);
    assert.equal(okPrefixed.ok, true);
    assert.deepEqual(okPrefixed.paths, [fs.realpathSync(invoice)]);

    for (const bad of [
      ["/profile/Default/Login Data"],
      ["../profile/Login Data"],
      ["/files/../profile/Login Data"],
      ["escape.db"],
      ["/files/escape.db"],
      ["missing.pdf"],
    ]) {
      const res = resolveBoxFilePaths(filesDir, bad);
      assert.equal(res.ok, false, `expected rejection for ${JSON.stringify(bad)}`);
    }
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("mcp-proxy exposes browser_list_files and enforces /files boundary on browser_file_upload", async () => {
  const { root, filesDir, secretDir } = makeTempFilesDir();
  const fakeScript = path.join(root, "fake-mcp.mjs");
  fs.writeFileSync(
    fakeScript,
    `
import readline from "node:readline";
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (msg.method === "tools/list") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { tools: [{ name: "browser_file_upload" }] } }) + "\\n");
  } else if (msg.method === "tools/call") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text: JSON.stringify(msg.params) }] } }) + "\\n");
  }
});
`,
  );
  const report = path.join(filesDir, "report.pdf");
  fs.writeFileSync(report, "hello-pdf");

  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  // Stands in for the check for protected values, which finds none here. Without it every answer is held back.
  const check = http.createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    res.end(JSON.stringify({ ok: true, texts: JSON.parse(body).texts }));
  });
  await new Promise((resolve) => check.listen(0, "127.0.0.1", resolve));
  const child = startMcpProxy({
    command: process.execPath,
    args: [fakeScript],
    filesDir,
    controlPort: check.address().port,
    stdin,
    stdout,
    stderr,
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
    assert.ok(listReply.result.tools.some((t) => t.name === "browser_list_files"));

    stdin.write(
      JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "browser_list_files", arguments: {} } }) + "\n",
    );
    const filesReply = await waitReply(2);
    assert.equal(filesReply.result.isError, undefined);
    assert.match(filesReply.result.content[0].text, /report\.pdf/);
    assert.match(filesReply.result.content[0].text, /\/files\/report\.pdf/);

    stdin.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 3,
        method: "tools/call",
        params: { name: "browser_file_upload", arguments: { paths: [path.join(secretDir, "Login Data")] } },
      }) + "\n",
    );
    const blockedReply = await waitReply(3);
    assert.equal(blockedReply.result.isError, true);
    assert.match(blockedReply.result.content[0].text, /inside \/files/);

    stdin.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 4,
        method: "tools/call",
        params: { name: "browser_file_upload", arguments: { paths: ["report.pdf"] } },
      }) + "\n",
    );
    const okReply = await waitReply(4);
    const forwarded = JSON.parse(okReply.result.content[0].text);
    assert.deepEqual(forwarded.arguments.paths, [fs.realpathSync(report)]);
  } finally {
    stdin.end();
    child.kill("SIGTERM");
    check.closeAllConnections();
    check.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});
