// Bridges stdin/stdout newline-delimited JSON-RPC to Chrome's local CDP WebSocket
// (127.0.0.1:9222) inside the Browser Box container. Node built-ins only.
"use strict";
const http = require("node:http");
const net = require("node:net");
const crypto = require("node:crypto");

const CDP_PORT = Number(process.env.CDP_PORT || 9222);
const MAX_FRAME_BYTES = 67108864; // 64 MiB
const MAX_HANDSHAKE_BYTES = 65536; // 64 KiB

function getJsonVersion(port) {
  return new Promise((resolve, reject) => {
    const req = http.get({ host: "127.0.0.1", port, path: "/json/version" }, (res) => {
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => {
        if (res.statusCode !== 200) return reject(new Error(`HTTP ${res.statusCode}`));
        try {
          resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")));
        } catch (err) {
          reject(err);
        }
      });
    });
    req.on("error", reject);
    req.setTimeout(5000, () => req.destroy(new Error("CDP version timeout")));
  });
}

function encodeWsFrame(payload, opcode = 0x1, mask = true) {
  const data = Buffer.isBuffer(payload) ? payload : Buffer.from(payload, "utf8");
  const len = data.length;
  let headerLen = 2;
  if (len >= 126 && len < 65536) headerLen += 2;
  else if (len >= 65536) headerLen += 8;
  if (mask) headerLen += 4;
  const out = Buffer.allocUnsafe(headerLen + len);
  out[0] = 0x80 | (opcode & 0x0f);
  const maskBit = mask ? 0x80 : 0x00;
  let offset = 2;
  if (len < 126) {
    out[1] = maskBit | len;
  } else if (len < 65536) {
    out[1] = maskBit | 126;
    out.writeUInt16BE(len, 2);
    offset = 4;
  } else {
    out[1] = maskBit | 127;
    out.writeBigUInt64BE(BigInt(len), 2);
    offset = 10;
  }
  if (mask) {
    const key = crypto.randomBytes(4);
    key.copy(out, offset);
    offset += 4;
    for (let i = 0; i < len; i++) out[offset + i] = data[i] ^ key[i & 3];
  } else {
    data.copy(out, offset);
  }
  return out;
}

class WsParser {
  constructor(onMessage) {
    this.onMessage = onMessage;
    this.chunks = [];
    this.offset = 0;
    this.total = 0;
    this.fragOp = null;
    this.fragParts = [];
    this.fragTotal = 0;
  }
  push(chunk) {
    if (!chunk || chunk.length === 0) return;
    this.chunks.push(chunk);
    this.total += chunk.length;
    this._drain();
  }
  _byteAt(idx) {
    let rem = idx + this.offset;
    for (let i = 0; i < this.chunks.length; i++) {
      const c = this.chunks[i];
      if (rem < c.length) return c[rem];
      rem -= c.length;
    }
    return 0;
  }
  _readBytes(n) {
    const first = this.chunks[0];
    const avail = first.length - this.offset;
    if (avail >= n) {
      const out = first.subarray(this.offset, this.offset + n);
      this.offset += n;
      this.total -= n;
      if (this.offset === first.length) {
        this.chunks.shift();
        this.offset = 0;
      }
      return out;
    }
    const out = Buffer.allocUnsafe(n);
    let copied = 0;
    while (copied < n) {
      const head = this.chunks[0];
      const headAvail = head.length - this.offset;
      const take = Math.min(n - copied, headAvail);
      head.copy(out, copied, this.offset, this.offset + take);
      copied += take;
      this.offset += take;
      this.total -= take;
      if (this.offset === head.length) {
        this.chunks.shift();
        this.offset = 0;
      }
    }
    return out;
  }
  _drain() {
    while (this.total >= 2) {
      const b0 = this._byteAt(0);
      const b1 = this._byteAt(1);
      const fin = (b0 & 0x80) !== 0;
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let len = b1 & 0x7f;
      let pos = 2;
      if (len === 126) {
        if (this.total < 4) return;
        len = (this._byteAt(2) << 8) | this._byteAt(3);
        pos = 4;
      } else if (len === 127) {
        if (this.total < 10) return;
        let big = 0n;
        for (let i = 2; i < 10; i++) {
          big = (big << 8n) | BigInt(this._byteAt(i));
        }
        if (big > BigInt(MAX_FRAME_BYTES)) {
          this.onMessage({ opcode: 0x8, payload: Buffer.alloc(0) });
          return;
        }
        len = Number(big);
        pos = 10;
      }
      const maskLen = masked ? 4 : 0;
      const totalLen = pos + maskLen + len;
      if (this.total < totalLen) return;
      const frame = this._readBytes(totalLen);
      let payload;
      if (masked) {
        const key = frame.subarray(pos, pos + 4);
        payload = Buffer.allocUnsafe(len);
        const start = pos + 4;
        for (let i = 0; i < len; i++) payload[i] = frame[start + i] ^ key[i & 3];
      } else {
        payload = Buffer.from(frame.subarray(pos, pos + len));
      }
      if (opcode >= 0x8) {
        this.onMessage({ opcode, payload });
        continue;
      }
      if (opcode !== 0x0) {
        if (fin) {
          this.onMessage({ opcode, payload });
        } else {
          this.fragOp = opcode;
          this.fragParts = [payload];
          this.fragTotal = payload.length;
        }
      } else if (this.fragOp !== null) {
        this.fragTotal += payload.length;
        if (this.fragTotal > MAX_FRAME_BYTES) {
          this.fragOp = null;
          this.fragParts = [];
          this.fragTotal = 0;
          this.onMessage({ opcode: 0x8, payload: Buffer.alloc(0) });
          return;
        }
        this.fragParts.push(payload);
        if (fin) {
          const full = Buffer.concat(this.fragParts, this.fragTotal);
          const op = this.fragOp;
          this.fragOp = null;
          this.fragParts = [];
          this.fragTotal = 0;
          this.onMessage({ opcode: op, payload: full });
        }
      }
    }
  }
}

function connectWs(port, urlPath) {
  return new Promise((resolve, reject) => {
    const key = crypto.randomBytes(16).toString("base64");
    let settled = false;
    let timer = null;
    const socket = net.connect({ host: "127.0.0.1", port }, () => {
      socket.write(
        [
          `GET ${urlPath} HTTP/1.1`,
          `Host: 127.0.0.1:${port}`,
          "Upgrade: websocket",
          "Connection: Upgrade",
          `Sec-WebSocket-Key: ${key}`,
          "Sec-WebSocket-Version: 13",
          "",
          "",
        ].join("\r\n"),
      );
    });
    const cleanup = () => {
      if (timer) {
        clearTimeout(timer);
        timer = null;
      }
      socket.off("data", onData);
      socket.off("error", onError);
      socket.off("close", onClose);
      socket.off("end", onEnd);
    };
    const fail = (err) => {
      if (settled) return;
      settled = true;
      cleanup();
      socket.destroy();
      reject(err);
    };
    const onError = (err) => fail(err);
    const onClose = () => fail(new Error("WebSocket upgrade closed before handshake completed"));
    const onEnd = () => fail(new Error("WebSocket upgrade ended before handshake completed"));
    timer = setTimeout(() => {
      fail(new Error("WebSocket upgrade handshake timed out"));
    }, 5000);
    let headBuf = Buffer.alloc(0);
    const onData = (chunk) => {
      headBuf = Buffer.concat([headBuf, chunk]);
      const idx = headBuf.indexOf("\r\n\r\n");
      if (idx < 0) {
        if (headBuf.length > MAX_HANDSHAKE_BYTES) {
          return fail(new Error("WebSocket upgrade response headers too large"));
        }
        return;
      }
      const firstLine = headBuf.subarray(0, idx).toString("utf8").split("\r\n")[0] || "";
      if (!firstLine.includes(" 101 ")) {
        return fail(new Error(`WebSocket upgrade failed: ${firstLine}`));
      }
      if (settled) return;
      settled = true;
      cleanup();
      resolve({ socket, leftover: headBuf.subarray(idx + 4) });
    };
    socket.on("data", onData);
    socket.on("error", onError);
    socket.on("close", onClose);
    socket.on("end", onEnd);
  });
}

async function main() {
  const version = await getJsonVersion(CDP_PORT);
  const wsUrl = new URL(version.webSocketDebuggerUrl);
  const { socket, leftover } = await connectWs(
    Number(wsUrl.port || CDP_PORT),
    wsUrl.pathname + wsUrl.search,
  );
  let shuttingDown = false;
  const shutdown = (code = 0) => {
    if (shuttingDown) return;
    shuttingDown = true;
    try { socket.destroy(); } catch {}
    process.exit(code);
  };
  process.stdout.on("error", () => shutdown(0));
  process.stdin.on("error", () => shutdown(0));
  const parser = new WsParser(({ opcode, payload }) => {
    if (opcode === 0x9) {
      if (!socket.destroyed) socket.write(encodeWsFrame(payload, 0xa, true));
      return;
    }
    if (opcode === 0x8) {
      shutdown(0);
      return;
    }
    if (opcode === 0x1) {
      process.stdout.write(payload.toString("utf8") + "\n");
    }
  });
  socket.on("data", (c) => parser.push(c));
  socket.on("close", () => shutdown(0));
  socket.on("error", (err) => {
    try {
      process.stderr.write((err && err.message ? err.message : String(err)) + "\n");
    } catch {}
    shutdown(1);
  });
  if (leftover && leftover.length > 0) parser.push(leftover);

  process.stdout.write('{"__bridge":"ready"}\n');

  let inBuf = "";
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    inBuf += chunk;
    let idx;
    while ((idx = inBuf.indexOf("\n")) !== -1) {
      const line = inBuf.slice(0, idx).replace(/\r$/, "");
      inBuf = inBuf.slice(idx + 1);
      if (line && !socket.destroyed) {
        socket.write(encodeWsFrame(line, 0x1, true));
      }
    }
  });
  process.stdin.on("end", () => shutdown(0));
}

main().catch((err) => {
  const message = err && err.message ? err.message : String(err);
  try {
    process.stdout.write(JSON.stringify({ __bridge: "error", message }) + "\n");
  } catch {}
  try {
    process.stderr.write(message + "\n");
  } catch {}
  process.exit(1);
});
