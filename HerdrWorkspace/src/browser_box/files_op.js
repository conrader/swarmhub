// Manages persistent files inside a bot's Browser Box `/files` volume.
// Runs via `node --no-warnings -e` in a sealed one-off container from the box image
// with ONLY the files volume mounted (never `/profile`) and `--network none`.
// Exit codes:
//   3 + NOT_FOUND      file does not exist
//   4 + TOO_LARGE      file exceeds MAX_FILE_BYTES
//   5 + INVALID_FILE   invalid file name or non-regular entry
//   6 + QUOTA_EXCEEDED total files volume quota exceeded
"use strict";
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");

const ROOT = process.env.SWARMHUB_FILES_DIR || "/files";
const TEMP_PREFIX = ".swarmhub-tmp-";
const MAX_FILE_BYTES = 50 * 1024 * 1024;
const MAX_TOTAL_BYTES = 512 * 1024 * 1024;
const NOFOLLOW = fs.constants.O_NOFOLLOW || 0;

function fail(code, message) {
  process.stderr.write(message + "\n");
  process.exit(code);
}

function validName(name) {
  if (typeof name !== "string" || !name.trim()) return false;
  if (name === "." || name === ".." || name.startsWith(TEMP_PREFIX)) return false;
  if (Buffer.byteLength(name, "utf8") > 180) return false;
  for (let i = 0; i < name.length; i++) {
    const c = name.charCodeAt(i);
    if (c < 0x20 || c === 0x7f || c === 0x2f || c === 0x5c) return false;
  }
  return true;
}

function scan() {
  let entries;
  try {
    entries = fs.readdirSync(ROOT);
  } catch (err) {
    if (err && err.code === "ENOENT") return { files: [], total_bytes: 0 };
    fail(1, `Could not read Browser Box files: ${err.message}`);
  }
  const files = [];
  let total = 0;
  for (const name of entries) {
    if (name.startsWith(TEMP_PREFIX)) continue;
    let stat;
    try {
      stat = fs.lstatSync(path.join(ROOT, name));
    } catch {
      continue;
    }
    if (!stat.isFile()) continue;
    total += stat.size;
    files.push({
      name,
      size: stat.size,
      modified_ms: Math.floor(stat.mtimeMs),
    });
  }
  files.sort((a, b) => b.modified_ms - a.modified_ms || a.name.localeCompare(b.name));
  return { files, total_bytes: total };
}

function opList() {
  const { files, total_bytes } = scan();
  process.stdout.write(
    JSON.stringify({
      files,
      total_bytes,
      max_file_bytes: MAX_FILE_BYTES,
      max_total_bytes: MAX_TOTAL_BYTES,
    }) + "\n",
  );
}

function opGet(name) {
  if (!validName(name)) fail(5, "INVALID_FILE");
  const target = path.join(ROOT, name);
  let fd;
  try {
    fd = fs.openSync(target, fs.constants.O_RDONLY | NOFOLLOW);
  } catch (err) {
    if (err && err.code === "ENOENT") fail(3, "NOT_FOUND");
    if (err && err.code === "ELOOP") fail(5, "INVALID_FILE");
    fail(1, `Could not open file: ${err.message}`);
  }
  let stat;
  try {
    stat = fs.fstatSync(fd);
  } catch (err) {
    try { fs.closeSync(fd); } catch {}
    fail(1, `Could not inspect file: ${err.message}`);
  }
  if (!stat.isFile()) {
    try { fs.closeSync(fd); } catch {}
    fail(5, "INVALID_FILE");
  }
  if (stat.size > MAX_FILE_BYTES) {
    try { fs.closeSync(fd); } catch {}
    fail(4, "TOO_LARGE");
  }
  const stream = fs.createReadStream("", { fd, autoClose: true });
  stream.on("error", (err) => fail(1, `Could not read file: ${err.message}`));
  stream.pipe(process.stdout);
}

function opPut(name) {
  if (!validName(name)) fail(5, "INVALID_FILE");
  const target = path.join(ROOT, name);
  let replaceSize = 0;
  try {
    const existing = fs.lstatSync(target);
    if (!existing.isFile()) fail(5, "INVALID_FILE");
    replaceSize = existing.size;
  } catch (err) {
    if (!err || err.code !== "ENOENT") fail(1, `Could not inspect target: ${err.message}`);
  }
  const { total_bytes } = scan();
  const baseTotal = Math.max(0, total_bytes - replaceSize);
  const tmp = path.join(ROOT, TEMP_PREFIX + crypto.randomBytes(12).toString("hex"));
  let fd;
  try {
    fd = fs.openSync(
      tmp,
      fs.constants.O_CREAT | fs.constants.O_EXCL | fs.constants.O_WRONLY | NOFOLLOW,
      0o600,
    );
  } catch (err) {
    if (err && err.code === "EACCES") {
      fail(1, "Browser Box files storage is not writable; update the Browser Box image and retry.");
    }
    fail(1, `Could not stage uploaded file: ${err.message}`);
  }
  let written = 0;
  let aborted = false;
  const abort = (code, msg) => {
    if (aborted) return;
    aborted = true;
    try { fs.closeSync(fd); } catch {}
    try { fs.unlinkSync(tmp); } catch {}
    fail(code, msg);
  };
  process.stdin.on("data", (chunk) => {
    if (aborted) return;
    written += chunk.length;
    if (written > MAX_FILE_BYTES) {
      abort(4, "TOO_LARGE");
      return;
    }
    if (baseTotal + written > MAX_TOTAL_BYTES) {
      abort(6, "QUOTA_EXCEEDED");
      return;
    }
    try {
      let off = 0;
      while (off < chunk.length) {
        off += fs.writeSync(fd, chunk, off, chunk.length - off);
      }
    } catch (err) {
      abort(1, `Could not write file: ${err.message}`);
    }
  });
  process.stdin.on("error", (err) => abort(1, `Could not read upload: ${err.message}`));
  process.stdin.on("end", () => {
    if (aborted) return;
    try {
      fs.fsyncSync(fd);
      fs.closeSync(fd);
      fs.renameSync(tmp, target);
      const stat = fs.lstatSync(target);
      process.stdout.write(
        JSON.stringify({
          name,
          size: stat.size,
          modified_ms: Math.floor(stat.mtimeMs),
        }) + "\n",
      );
    } catch (err) {
      try { fs.unlinkSync(tmp); } catch {}
      fail(1, `Could not save file: ${err.message}`);
    }
  });
}

function opDelete(name) {
  if (!validName(name)) fail(5, "INVALID_FILE");
  const target = path.join(ROOT, name);
  let stat;
  try {
    stat = fs.lstatSync(target);
  } catch (err) {
    if (err && err.code === "ENOENT") fail(3, "NOT_FOUND");
    fail(1, `Could not inspect file: ${err.message}`);
  }
  if (!stat.isFile()) fail(5, "INVALID_FILE");
  try {
    fs.unlinkSync(target);
  } catch (err) {
    if (err && err.code === "ENOENT") fail(3, "NOT_FOUND");
    fail(1, `Could not delete file: ${err.message}`);
  }
  process.stdout.write(JSON.stringify({ deleted: true }) + "\n");
}

const [op, name] = process.argv.slice(1);
switch (op) {
  case "list":
    opList();
    break;
  case "get":
    opGet(name);
    break;
  case "put":
    opPut(name);
    break;
  case "delete":
    opDelete(name);
    break;
  default:
    fail(2, `Unknown files operation: ${op || ""}`);
}
