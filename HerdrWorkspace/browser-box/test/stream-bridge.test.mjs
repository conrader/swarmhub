import test from "node:test";
import assert from "node:assert/strict";
import net from "node:net";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import {
  MSG,
  MAX_CLIPBOARD_BYTES,
  BACKPRESSURE_BYTES,
  encodeFrame,
  FrameDecoder,
  AnnexBParser,
  AccessUnitAssembler,
  buildFfmpegArgs,
  createStreamBridge,
} from "../stream-bridge.mjs";

const SC4 = Buffer.from([0x00, 0x00, 0x00, 0x01]);
const SC3 = Buffer.from([0x00, 0x00, 0x01]);
const SPS = Buffer.from([0x67, 0x4d, 0x00, 0x28, 0xaa]);
const PPS = Buffer.from([0x68, 0xee, 0x3c, 0x80]);
// MSB of byte 1 = 1 -> first_mb_in_slice == 0 (start of picture)
const IDR1 = Buffer.from([0x65, 0x88, 0x01, 0x02, 0x03]);
const IDR2 = Buffer.from([0x65, 0x88, 0x04, 0x05, 0x06]);
const P1 = Buffer.from([0x41, 0x9a, 0x11, 0x22]);
const P2 = Buffer.from([0x41, 0x9a, 0x33, 0x44]);
const P3 = Buffer.from([0x41, 0x9a, 0x55, 0x66]);

function createFakeEncoder() {
  const proc = new EventEmitter();
  proc.stdout = new PassThrough();
  proc.stderr = new PassThrough();
  proc.signals = [];
  proc.autoExitOnTerm = true;
  proc.kill = (sig) => {
    proc.signals.push(sig);
    if (sig === "SIGKILL" || (sig === "SIGTERM" && proc.autoExitOnTerm)) {
      queueMicrotask(() => {
        proc.stdout.end();
        proc.emit("exit", 0, sig);
      });
    }
    return true;
  };
  return proc;
}

function connectClient(port, host = "127.0.0.1") {
  const socket = net.connect(port, host);
  const frames = [];
  const waiters = [];
  const decoder = new FrameDecoder((frame) => {
    if (waiters.length > 0) {
      const resolve = waiters.shift();
      resolve(frame);
    } else {
      frames.push(frame);
    }
  });
  socket.on("data", (chunk) => decoder.push(chunk));
  socket.on("error", () => {});

  const nextFrame = (timeoutMs = 2000) => {
    if (frames.length > 0) return Promise.resolve(frames.shift());
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const idx = waiters.indexOf(onFrame);
        if (idx >= 0) waiters.splice(idx, 1);
        reject(new Error(`timed out waiting for frame after ${timeoutMs}ms`));
      }, timeoutMs);
      const onFrame = (frame) => {
        clearTimeout(timer);
        resolve(frame);
      };
      waiters.push(onFrame);
    });
  };

  return { socket, frames, nextFrame };
}

function parseVideoAu(payload) {
  return {
    ptsUs: payload.readBigUInt64BE(0),
    flags: payload[8],
    isKeyframe: (payload[8] & 0x01) !== 0,
    width: payload.readUInt16BE(9),
    height: payload.readUInt16BE(11),
    annexB: payload.subarray(13),
  };
}

function startMockRfbServer() {
  const events = {
    connections: 0,
    sharedFlags: [],
    pointers: [],
    keys: [],
    cutTexts: [],
    framebufferRequests: 0,
    sockets: [],
  };

  const server = net.createServer((sock) => {
    events.connections++;
    events.sockets.push(sock);
    sock.on("error", () => {});
    sock.write("RFB 003.008\n");
    let stage = "version";
    let buf = Buffer.alloc(0);

    sock.on("data", (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      while (true) {
        if (stage === "version") {
          if (buf.length < 12) return;
          buf = buf.subarray(12);
          // 1 security type: None (1)
          sock.write(Buffer.from([1, 1]));
          stage = "sec";
        } else if (stage === "sec") {
          if (buf.length < 1) return;
          assert.equal(buf[0], 1);
          buf = buf.subarray(1);
          // SecurityResult = OK (0)
          sock.write(Buffer.from([0, 0, 0, 0]));
          stage = "client_init";
        } else if (stage === "client_init") {
          if (buf.length < 1) return;
          events.sharedFlags.push(buf[0]);
          buf = buf.subarray(1);
          // ServerInit: 1280x800, 16-byte pixel format, name "box"
          const name = Buffer.from("box", "utf8");
          const init = Buffer.alloc(24 + name.length);
          init.writeUInt16BE(1280, 0);
          init.writeUInt16BE(800, 2);
          init.writeUInt32BE(name.length, 20);
          name.copy(init, 24);
          sock.write(init);
          stage = "ready";
        } else if (stage === "ready") {
          if (buf.length < 1) return;
          const type = buf[0];
          if (type === 3) {
            if (buf.length < 10) return;
            events.framebufferRequests++;
            buf = buf.subarray(10);
          } else if (type === 4) {
            if (buf.length < 8) return;
            events.keys.push({
              down: buf[1],
              keysym: buf.readUInt32BE(4),
            });
            buf = buf.subarray(8);
          } else if (type === 5) {
            if (buf.length < 6) return;
            events.pointers.push({
              buttonMask: buf[1],
              x: buf.readUInt16BE(2),
              y: buf.readUInt16BE(4),
            });
            buf = buf.subarray(6);
          } else if (type === 6) {
            if (buf.length < 8) return;
            const len = buf.readUInt32BE(4);
            if (buf.length < 8 + len) return;
            events.cutTexts.push(buf.subarray(8, 8 + len).toString("utf8"));
            buf = buf.subarray(8 + len);
          } else {
            return;
          }
        }
      }
    });
  });

  const sendServerCutText = (textBuf) => {
    const raw = Buffer.isBuffer(textBuf) ? textBuf : Buffer.from(textBuf, "utf8");
    const msg = Buffer.alloc(8 + raw.length);
    msg[0] = 3; // ServerCutText
    msg.writeUInt32BE(raw.length, 4);
    raw.copy(msg, 8);
    for (const sock of events.sockets) {
      if (!sock.destroyed && sock.writable) sock.write(msg);
    }
  };

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      resolve({
        server,
        port: server.address().port,
        events,
        sendServerCutText,
        close: () =>
          new Promise((r) => {
            for (const s of events.sockets) s.destroy();
            server.close(() => r());
          }),
      });
    });
  });
}

async function waitFor(predicate, timeoutMs = 2000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((r) => setTimeout(r, 10));
  }
  assert.fail(`condition not met within ${timeoutMs}ms`);
}

test("AnnexBParser splits 3-byte and 4-byte start codes across arbitrary chunk boundaries", () => {
  const nalsWithFalseZeros = Buffer.from([0x41, 0x9a, 0x00, 0x00, 0x00, 0x05, 0x77]);
  const stream = Buffer.concat([
    Buffer.from([0xde, 0xad]), // garbage before first start code
    SC4, SPS,
    SC3, PPS,
    SC4, IDR1,
    SC3, nalsWithFalseZeros,
    SC4, P2,
  ]);

  for (const chunkSize of [1, 2, 3, 5, 7, stream.length]) {
    const got = [];
    const parser = new AnnexBParser((nal) => got.push(nal));
    for (let i = 0; i < stream.length; i += chunkSize) {
      parser.push(stream.subarray(i, i + chunkSize));
    }
    parser.flush();
    assert.deepEqual(got, [SPS, PPS, IDR1, nalsWithFalseZeros, P2], `chunkSize=${chunkSize}`);
  }
});

test("AccessUnitAssembler caches SPS+PPS, prepends to every IDR, and groups multi-slice frames", () => {
  const aus = [];
  const assembler = new AccessUnitAssembler((au) => aus.push(au));

  // Multi-slice IDR: slice 0 has MSB=1 (first_mb=0), slice 1 has MSB=0 (first_mb>0)
  const idrSlice0 = Buffer.from([0x65, 0x88, 0x10]);
  const idrSlice1 = Buffer.from([0x65, 0x20, 0x11]);

  const stream = Buffer.concat([
    SC3, SPS,
    SC3, PPS,
    SC3, idrSlice0,
    SC4, idrSlice1,
    SC3, P1,
    // Second IDR WITHOUT repeating SPS/PPS in input stream
    SC4, IDR2,
    SC4, P2,
  ]);

  // Feed 2 bytes at a time
  for (let i = 0; i < stream.length; i += 2) {
    assembler.pushChunk(stream.subarray(i, i + 2));
  }
  assembler.flush();

  assert.equal(aus.length, 4);
  // AU 0: SPS + PPS + idrSlice0 + idrSlice1 with canonical 4-byte start codes
  assert.equal(aus[0].isKeyframe, true);
  assert.deepEqual(aus[0].data, Buffer.concat([SC4, SPS, SC4, PPS, SC4, idrSlice0, SC4, idrSlice1]));

  // AU 1: P1 (non-keyframe, no SPS/PPS)
  assert.equal(aus[1].isKeyframe, false);
  assert.deepEqual(aus[1].data, Buffer.concat([SC4, P1]));

  // AU 2: IDR2 still gets cached SPS+PPS prepended
  assert.equal(aus[2].isKeyframe, true);
  assert.deepEqual(aus[2].data, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR2]));
  assert.deepEqual(assembler.lastKeyframeAu, aus[2].data);

  // AU 3: P2
  assert.equal(aus[3].isKeyframe, false);
  assert.deepEqual(aus[3].data, Buffer.concat([SC4, P2]));
});

test("buildFfmpegArgs matches the pinned 60fps libx264 zerolatency pipeline", () => {
  const args = buildFfmpegArgs();
  assert.deepEqual(args, [
    "-f", "x11grab",
    "-framerate", "60",
    "-video_size", "1280x800",
    "-i", ":1.0",
    "-c:v", "libx264",
    "-preset", "ultrafast",
    "-tune", "zerolatency",
    "-profile:v", "main",
    "-pix_fmt", "yuv420p",
    "-bf", "0",
    "-g", "120",
    "-b:v", "4M",
    "-maxrate", "6M",
    "-bufsize", "1M",
    "-f", "h264",
    "pipe:1",
  ]);
});

test("DOOR_IP mismatch rejects connections immediately without starting encoder", async (t) => {
  let spawned = 0;
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.2", // local connects arrive from 127.0.0.1
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    spawnEncoder: () => {
      spawned++;
      return createFakeEncoder();
    },
  });
  await bridge.start();
  t.after(() => bridge.close());

  for (const port of [bridge.viewPort, bridge.controlPort]) {
    const sock = net.connect(port, "127.0.0.1");
    const data = await new Promise((resolve) => {
      const chunks = [];
      sock.on("data", (c) => chunks.push(c));
      sock.on("close", () => resolve(Buffer.concat(chunks)));
      sock.on("error", () => {});
    });
    assert.equal(data.length, 0);
  }
  assert.equal(spawned, 0);
  assert.equal(bridge.hasEncoder(), false);
});

test("view :5903 drops input frames while control :5904 relays to RFB 3.8 without requesting pixels", async (t) => {
  const rfb = await startMockRfbServer();
  t.after(() => rfb.close());

  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbHost: "127.0.0.1",
    rfbPort: rfb.port,
    spawnEncoder: () => createFakeEncoder(),
  });
  await bridge.start();
  t.after(() => bridge.close());

  await waitFor(() => rfb.events.sharedFlags.length === 1);
  assert.deepEqual(rfb.events.sharedFlags, [1]);

  const viewer = connectClient(bridge.viewPort);
  const controller = connectClient(bridge.controlPort);
  t.after(() => {
    viewer.socket.destroy();
    controller.socket.destroy();
  });

  const viewMeta = await viewer.nextFrame();
  assert.equal(viewMeta.type, MSG.META);
  assert.deepEqual(JSON.parse(viewMeta.payload.toString("utf8")), {
    width: 1280,
    height: 800,
    fps: 60,
    codec: "h264",
    control: false,
  });

  const ctrlMeta = await controller.nextFrame();
  assert.equal(ctrlMeta.type, MSG.META);
  assert.deepEqual(JSON.parse(ctrlMeta.payload.toString("utf8")), {
    width: 1280,
    height: 800,
    fps: 60,
    codec: "h264",
    control: true,
  });

  // PING -> PONG works on both ports
  const pingPayload = Buffer.alloc(8);
  pingPayload.writeBigUInt64BE(123456789n, 0);
  viewer.socket.write(encodeFrame(MSG.PING, pingPayload));
  const pong = await viewer.nextFrame();
  assert.equal(pong.type, MSG.PONG);
  assert.equal(pong.payload.readBigUInt64BE(0), 123456789n);

  // Send POINTER, KEY, CLIPBOARD on view port -> MUST be dropped!
  const ptr = Buffer.alloc(5);
  ptr.writeUInt16BE(100, 0);
  ptr.writeUInt16BE(200, 2);
  ptr[4] = 0x01;
  const key = Buffer.alloc(5);
  key[0] = 1;
  key.writeUInt32BE(0xff0d, 1);

  viewer.socket.write(encodeFrame(MSG.POINTER, ptr));
  viewer.socket.write(encodeFrame(MSG.KEY, key));
  viewer.socket.write(encodeFrame(MSG.CLIPBOARD_IN, Buffer.from("from-viewer", "utf8")));

  // Send distinct POINTER, KEY, CLIPBOARD on control port -> MUST reach RFB!
  const ctrlPtr = Buffer.alloc(5);
  ctrlPtr.writeUInt16BE(640, 0);
  ctrlPtr.writeUInt16BE(400, 2);
  ctrlPtr[4] = 0x04;
  const ctrlKey = Buffer.alloc(5);
  ctrlKey[0] = 1;
  ctrlKey.writeUInt32BE(0x0061, 1);

  controller.socket.write(encodeFrame(MSG.POINTER, ctrlPtr));
  controller.socket.write(encodeFrame(MSG.KEY, ctrlKey));
  controller.socket.write(encodeFrame(MSG.CLIPBOARD_IN, Buffer.from("hello-rfb", "utf8")));

  await waitFor(
    () =>
      rfb.events.pointers.length === 1 &&
      rfb.events.keys.length === 1 &&
      rfb.events.cutTexts.length === 1,
  );
  assert.deepEqual(rfb.events.pointers, [{ x: 640, y: 400, buttonMask: 0x04 }]);
  assert.deepEqual(rfb.events.keys, [{ down: 1, keysym: 0x0061 }]);
  assert.deepEqual(rfb.events.cutTexts, ["hello-rfb"]);
  assert.equal(rfb.events.framebufferRequests, 0, "must never send FramebufferUpdateRequest");

  // ServerCutText relays ONLY to control port, capped at 512 KiB
  const oversized = Buffer.alloc(MAX_CLIPBOARD_BYTES + 128, 0x41);
  rfb.sendServerCutText(oversized);
  const clipFrame = await controller.nextFrame();
  assert.equal(clipFrame.type, MSG.CLIPBOARD_OUT);
  assert.equal(clipFrame.payload.length, MAX_CLIPBOARD_BYTES);

  // Confirm viewer did NOT receive CLIPBOARD_OUT by sending a PING and seeing PONG first
  viewer.socket.write(encodeFrame(MSG.PING, pingPayload));
  const viewerNext = await viewer.nextFrame();
  assert.equal(viewerNext.type, MSG.PONG);
});

test("on-demand encoder starts on first unpaused viewer, stops on pause/disconnect, and delivers cached IDR", async (t) => {
  const encoders = [];
  let fakeClockUs = 1_000_000n;
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    killTimeoutMs: 40,
    nowUs: () => fakeClockUs,
    spawnEncoder: () => {
      const proc = createFakeEncoder();
      encoders.push(proc);
      return proc;
    },
  });
  await bridge.start();
  t.after(() => bridge.close());

  assert.equal(encoders.length, 0);
  assert.equal(bridge.hasEncoder(), false);

  // First viewer connects -> encoder starts
  const c1 = connectClient(bridge.viewPort);
  t.after(() => c1.socket.destroy());
  const meta1 = await c1.nextFrame();
  assert.equal(meta1.type, MSG.META);
  await waitFor(() => encoders.length === 1);
  assert.equal(bridge.hasEncoder(), true);

  // Feed SPS + PPS + IDR1 + P1
  fakeClockUs = 1_016_666n;
  encoders[0].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1, SC4, P1]));

  const au1 = await c1.nextFrame();
  assert.equal(au1.type, MSG.VIDEO_AU);
  const parsed1 = parseVideoAu(au1.payload);
  assert.equal(parsed1.isKeyframe, true);
  assert.equal(parsed1.width, 1280);
  assert.equal(parsed1.height, 800);
  assert.deepEqual(parsed1.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1]));

  // Second viewer connects -> gets META + immediate cached keyframe!
  const c2 = connectClient(bridge.viewPort);
  t.after(() => c2.socket.destroy());
  assert.equal((await c2.nextFrame()).type, MSG.META);
  const cachedAu = parseVideoAu((await c2.nextFrame()).payload);
  assert.equal(cachedAu.isKeyframe, true);
  assert.deepEqual(cachedAu.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1]));

  // KEYFRAME_REQ delivers cached keyframe immediately
  c2.socket.write(encodeFrame(MSG.KEYFRAME_REQ));
  const reqAu = parseVideoAu((await c2.nextFrame()).payload);
  assert.equal(reqAu.isKeyframe, true);
  assert.deepEqual(reqAu.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1]));

  // Pause c1 -> encoder still runs because c2 is unpaused
  c1.socket.write(encodeFrame(MSG.PAUSE, Buffer.from([1])));
  await waitFor(() => bridge.activeUnpausedCount() === 1);
  assert.equal(bridge.hasEncoder(), true);

  // Pause c2 -> unpaused count reaches 0 -> SIGTERM sent, encoder stops
  c2.socket.write(encodeFrame(MSG.PAUSE, Buffer.from([1])));
  await waitFor(() => bridge.activeUnpausedCount() === 0);
  assert.equal(bridge.hasEncoder(), false);
  assert.deepEqual(encoders[0].signals, ["SIGTERM"]);

  // Resume c1 -> new encoder spawns; test SIGKILL fallback if it ignores SIGTERM
  c1.socket.write(encodeFrame(MSG.PAUSE, Buffer.from([0])));
  await waitFor(() => encoders.length === 2);
  encoders[1].autoExitOnTerm = false;

  // Disconnect both -> SIGTERM then SIGKILL
  c1.socket.destroy();
  c2.socket.destroy();
  await waitFor(() => encoders[1].signals.includes("SIGKILL"));
  assert.deepEqual(encoders[1].signals, ["SIGTERM", "SIGKILL"]);
  assert.equal(bridge.hasEncoder(), false);
});

test("backpressure drops non-keyframe P-frames until next IDR arrives", async (t) => {
  const encoders = [];
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    backpressureBytes: BACKPRESSURE_BYTES,
    spawnEncoder: () => {
      const proc = createFakeEncoder();
      encoders.push(proc);
      return proc;
    },
  });

  // Intercept server-side socket so we can simulate writableLength > 256 KiB deterministically
  let serverSocket = null;
  bridge.viewServer.on("connection", (sock) => {
    serverSocket = sock;
  });

  await bridge.start();
  t.after(() => bridge.close());

  const client = connectClient(bridge.viewPort);
  t.after(() => client.socket.destroy());
  assert.equal((await client.nextFrame()).type, MSG.META);
  await waitFor(() => encoders.length === 1 && serverSocket !== null);

  // Initial IDR1 is delivered normally
  encoders[0].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1, SC4, P1]));
  const f0 = parseVideoAu((await client.nextFrame()).payload);
  assert.equal(f0.isKeyframe, true);

  // Simulate backpressure > 256 KiB on the server socket when P1 is flushed (by feeding P2)
  let fakeWritableLength = BACKPRESSURE_BYTES + 1;
  Object.defineProperty(serverSocket, "writableLength", {
    configurable: true,
    get: () => fakeWritableLength,
  });

  // Feeding P2 flushes P1 -> dropped due to backpressure, setting dropUntilIdr = true
  encoders[0].stdout.write(Buffer.concat([SC4, P2]));
  // Even after writableLength drops back to 0, P2 MUST still be dropped until next IDR!
  fakeWritableLength = 0;
  encoders[0].stdout.write(Buffer.concat([SC4, IDR2]));
  // Now feed P3 -> flushes IDR2 (delivered, clears dropUntilIdr)
  encoders[0].stdout.write(Buffer.concat([SC4, P3]));
  // Flush P3 by sending a trailing start code + header
  encoders[0].stdout.write(Buffer.concat([SC4, P1]));

  const next1 = parseVideoAu((await client.nextFrame()).payload);
  assert.equal(next1.isKeyframe, true, "P1 and P2 must be dropped until IDR2");
  assert.deepEqual(next1.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR2]));

  const next2 = parseVideoAu((await client.nextFrame()).payload);
  assert.equal(next2.isKeyframe, false, "P3 after IDR2 must resume normal delivery");
  assert.deepEqual(next2.annexB, Buffer.concat([SC4, P3]));
});
