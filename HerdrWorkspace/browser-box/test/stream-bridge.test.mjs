import test from "node:test";
import assert from "node:assert/strict";
import net from "node:net";
import zlib from "node:zlib";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import {
  MSG,
  MAX_CLIPBOARD_BYTES,
  BACKPRESSURE_BYTES,
  MAX_STALLED_BYTES,
  RFB_PSEUDO_EXTENDED_CLIPBOARD,
  EXT_CLIP_FORMAT_TEXT,
  EXT_CLIP_ACTION_CAPS,
  EXT_CLIP_ACTION_REQUEST,
  EXT_CLIP_ACTION_PEEK,
  EXT_CLIP_ACTION_NOTIFY,
  EXT_CLIP_ACTION_PROVIDE,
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

function startMockRfbServer({ extendedClipboard = false } = {}) {
  const events = {
    connections: 0,
    sharedFlags: [],
    encodings: [],
    pointers: [],
    keys: [],
    cutTexts: [],
    cutTextBuffers: [],
    extCapsReceived: 0,
    extNotifies: [],
    extRequests: [],
    extProvides: [],
    framebufferRequests: 0,
    sockets: [],
  };

  const buildServerExtCutText = (body) => {
    const msg = Buffer.alloc(8 + body.length);
    msg[0] = 3; // ServerCutText
    msg.writeInt32BE(-body.length, 4);
    body.copy(msg, 8);
    return msg;
  };

  const sendServerExtCaps = (sock) => {
    const body = Buffer.alloc(8);
    const flags =
      (EXT_CLIP_ACTION_CAPS |
        EXT_CLIP_ACTION_REQUEST |
        EXT_CLIP_ACTION_PEEK |
        EXT_CLIP_ACTION_NOTIFY |
        EXT_CLIP_ACTION_PROVIDE |
        EXT_CLIP_FORMAT_TEXT) >>>
      0;
    body.writeUInt32BE(flags, 0);
    body.writeUInt32BE(0, 4);
    sock.write(buildServerExtCutText(body));
  };

  const sendServerExtNotify = (formats = EXT_CLIP_FORMAT_TEXT) => {
    const body = Buffer.alloc(4);
    body.writeUInt32BE((EXT_CLIP_ACTION_NOTIFY | (formats & 0xffff)) >>> 0, 0);
    const msg = buildServerExtCutText(body);
    for (const sock of events.sockets) {
      if (!sock.destroyed && sock.writable) sock.write(msg);
    }
  };

  const sendServerExtProvide = (text) => {
    const raw = Buffer.from(text, "utf8");
    const uncompressed = Buffer.alloc(4 + raw.length);
    uncompressed.writeUInt32BE(raw.length, 0);
    raw.copy(uncompressed, 4);
    const deflated = zlib.deflateSync(uncompressed);
    const body = Buffer.alloc(4 + deflated.length);
    body.writeUInt32BE((EXT_CLIP_ACTION_PROVIDE | EXT_CLIP_FORMAT_TEXT) >>> 0, 0);
    deflated.copy(body, 4);
    const msg = buildServerExtCutText(body);
    for (const sock of events.sockets) {
      if (!sock.destroyed && sock.writable) sock.write(msg);
    }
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
          if (type === 2) {
            // SetEncodings
            if (buf.length < 4) return;
            const count = buf.readUInt16BE(2);
            const total = 4 + count * 4;
            if (buf.length < total) return;
            const list = [];
            for (let i = 0; i < count; i++) {
              list.push(buf.readInt32BE(4 + i * 4));
            }
            events.encodings.push(list);
            buf = buf.subarray(total);
            if (extendedClipboard && list.includes(RFB_PSEUDO_EXTENDED_CLIPBOARD)) {
              sendServerExtCaps(sock);
            }
          } else if (type === 3) {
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
            const signedLen = buf.readInt32BE(4);
            if (signedLen >= 0) {
              if (buf.length < 8 + signedLen) return;
              const raw = Buffer.from(buf.subarray(8, 8 + signedLen));
              events.cutTextBuffers.push(raw);
              events.cutTexts.push(raw.toString("latin1"));
              buf = buf.subarray(8 + signedLen);
            } else {
              const extLen = -signedLen;
              if (buf.length < 8 + extLen) return;
              const body = Buffer.from(buf.subarray(8, 8 + extLen));
              buf = buf.subarray(8 + extLen);
              const flags = body.readUInt32BE(0);
              const formats = flags & 0xffff;
              const actions = (flags & 0xff000000) >>> 0;
              if ((actions & EXT_CLIP_ACTION_CAPS) !== 0) {
                events.extCapsReceived++;
              } else if (actions === EXT_CLIP_ACTION_NOTIFY) {
                events.extNotifies.push(formats);
                if (extendedClipboard && (formats & EXT_CLIP_FORMAT_TEXT) !== 0) {
                  // Mimic Xvnc requesting clipboard text immediately upon Notify
                  const reqBody = Buffer.alloc(4);
                  reqBody.writeUInt32BE((EXT_CLIP_ACTION_REQUEST | EXT_CLIP_FORMAT_TEXT) >>> 0, 0);
                  sock.write(buildServerExtCutText(reqBody));
                }
              } else if (actions === EXT_CLIP_ACTION_REQUEST) {
                events.extRequests.push(formats);
              } else if (actions === EXT_CLIP_ACTION_PROVIDE) {
                const inflated = zlib.inflateSync(body.subarray(4));
                const size = inflated.readUInt32BE(0);
                const slice = inflated.subarray(4, 4 + size);
                events.extProvides.push(slice.toString("utf8"));
              }
            }
          } else {
            return;
          }
        }
      }
    });
  });

  const sendServerCutText = (textBuf) => {
    const raw = Buffer.isBuffer(textBuf) ? textBuf : Buffer.from(textBuf, "latin1");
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
        sendServerExtNotify,
        sendServerExtProvide,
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

test("buildFfmpegArgs matches the pinned 20fps libx264 zerolatency pipeline", () => {
  const args = buildFfmpegArgs();
  assert.deepEqual(args, [
    "-f", "x11grab",
    "-framerate", "20",
    "-video_size", "1280x800",
    "-i", ":1.0",
    "-c:v", "libx264",
    "-preset", "ultrafast",
    "-tune", "zerolatency",
    "-profile:v", "main",
    "-pix_fmt", "yuv420p",
    "-bf", "0",
    "-g", "40",
    "-b:v", "4M",
    "-maxrate", "6M",
    "-bufsize", "1M",
    "-f", "h264",
    "pipe:1",
  ]);
});

test("buildFfmpegArgs keeps a keyframe every two seconds at any frame rate", () => {
  for (const fps of [15, 20, 60]) {
    const args = buildFfmpegArgs({ fps });
    assert.equal(args[args.indexOf("-framerate") + 1], String(fps));
    assert.equal(args[args.indexOf("-g") + 1], String(fps * 2));
  }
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
    fps: 20,
    codec: "h264",
    control: false,
  });

  const ctrlMeta = await controller.nextFrame();
  assert.equal(ctrlMeta.type, MSG.META);
  assert.deepEqual(JSON.parse(ctrlMeta.payload.toString("utf8")), {
    width: 1280,
    height: 800,
    fps: 20,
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

test("late join and KEYFRAME_REQ after P-frames do not forward mid-GOP P-frames until next live IDR", async (t) => {
  const encoders = [];
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    spawnEncoder: () => {
      const proc = createFakeEncoder();
      encoders.push(proc);
      return proc;
    },
  });
  await bridge.start();
  t.after(() => bridge.close());

  const c1 = connectClient(bridge.viewPort);
  t.after(() => c1.socket.destroy());
  assert.equal((await c1.nextFrame()).type, MSG.META);
  await waitFor(() => encoders.length === 1);

  // Emit IDR1 and P1 (feeding P2 flushes P1 so hasNonKeyframeSinceIdr becomes true).
  encoders[0].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1, SC4, P1, SC4, P2]));
  const c1Idr1 = parseVideoAu((await c1.nextFrame()).payload);
  assert.equal(c1Idr1.isKeyframe, true);
  const c1P1 = parseVideoAu((await c1.nextFrame()).payload);
  assert.equal(c1P1.isKeyframe, false);
  assert.deepEqual(c1P1.annexB, Buffer.concat([SC4, P1]));
  assert.equal(bridge.assembler.hasNonKeyframeSinceIdr, true);

  // Late joiner c2 connects mid-GOP: receives cached IDR1 preview, but MUST NOT get mid-GOP P2/P3.
  const c2 = connectClient(bridge.viewPort);
  t.after(() => c2.socket.destroy());
  assert.equal((await c2.nextFrame()).type, MSG.META);
  const c2Cached = parseVideoAu((await c2.nextFrame()).payload);
  assert.equal(c2Cached.isKeyframe, true);
  assert.deepEqual(c2Cached.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1]));

  // Flush P2 (by feeding P3): c1 receives P2, c2 skips it.
  encoders[0].stdout.write(Buffer.concat([SC4, P3]));
  const c1P2 = parseVideoAu((await c1.nextFrame()).payload);
  assert.equal(c1P2.isKeyframe, false);
  assert.deepEqual(c1P2.annexB, Buffer.concat([SC4, P2]));

  // c1 sends KEYFRAME_REQ mid-GOP: receives cached IDR1 preview, then MUST skip mid-GOP P3!
  c1.socket.write(encodeFrame(MSG.KEYFRAME_REQ));
  const c1Cached = parseVideoAu((await c1.nextFrame()).payload);
  assert.equal(c1Cached.isKeyframe, true);
  assert.deepEqual(c1Cached.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1]));

  // Feed IDR2 (flushes P3) + P1 (flushes IDR2) + P2 (flushes P1).
  encoders[0].stdout.write(Buffer.concat([SC4, IDR2, SC4, P1, SC4, P2]));

  // Next frame for BOTH c1 and c2 MUST be live IDR2 (no mid-GOP P2/P3 discontinuity!), followed by P1.
  const c1Next = parseVideoAu((await c1.nextFrame()).payload);
  assert.equal(c1Next.isKeyframe, true, "c1 must skip mid-GOP P3 after stale cached IDR1");
  assert.deepEqual(c1Next.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR2]));
  const c1After = parseVideoAu((await c1.nextFrame()).payload);
  assert.equal(c1After.isKeyframe, false);
  assert.deepEqual(c1After.annexB, Buffer.concat([SC4, P1]));

  const c2Next = parseVideoAu((await c2.nextFrame()).payload);
  assert.equal(c2Next.isKeyframe, true, "c2 must skip mid-GOP P2 and P3 until live IDR2");
  assert.deepEqual(c2Next.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR2]));
  const c2After = parseVideoAu((await c2.nextFrame()).payload);
  assert.equal(c2After.isKeyframe, false);
  assert.deepEqual(c2After.annexB, Buffer.concat([SC4, P1]));
});

test("stalled clients skip keyframes above backpressureBytes and are destroyed above maxStalledBytes", async (t) => {
  const encoders = [];
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    backpressureBytes: BACKPRESSURE_BYTES,
    maxStalledBytes: MAX_STALLED_BYTES,
    spawnEncoder: () => {
      const proc = createFakeEncoder();
      encoders.push(proc);
      return proc;
    },
  });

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

  let fakeWritableLength = 0;
  Object.defineProperty(serverSocket, "writableLength", {
    configurable: true,
    get: () => fakeWritableLength,
  });

  // Initial IDR1 delivered normally
  encoders[0].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1, SC4, P1]));
  assert.equal(parseVideoAu((await client.nextFrame()).payload).isKeyframe, true);

  // Exceed soft backpressureBytes -> keyframes AND P-frames must be skipped (no unbounded queue growth)
  fakeWritableLength = BACKPRESSURE_BYTES + 1;
  encoders[0].stdout.write(Buffer.concat([SC4, IDR2, SC4, IDR1, SC4, P2]));

  // Verify no VIDEO_AU frames were queued during backpressure by sending PING and seeing PONG immediately
  const ping = Buffer.alloc(8);
  ping.writeBigUInt64BE(777n, 0);
  client.socket.write(encodeFrame(MSG.PING, ping));
  const pong = await client.nextFrame();
  assert.equal(pong.type, MSG.PONG, "keyframes while backpressured must be skipped");
  assert.equal(pong.payload.readBigUInt64BE(0), 777n);

  // Once buffer drains, next live keyframe recovers cleanly
  fakeWritableLength = 0;
  encoders[0].stdout.write(Buffer.concat([SC4, IDR2, SC4, P3]));
  const recovered = parseVideoAu((await client.nextFrame()).payload);
  assert.equal(recovered.isKeyframe, true);
  assert.deepEqual(recovered.annexB, Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR2]));

  // Exceed hard cap maxStalledBytes -> stalled socket is destroyed cleanly
  const closedPromise = new Promise((resolve) => client.socket.once("close", resolve));
  fakeWritableLength = MAX_STALLED_BYTES + 1;
  encoders[0].stdout.write(Buffer.concat([SC4, IDR1, SC4, P1]));
  await closedPromise;
  assert.equal(serverSocket.destroyed, true);
});

test("legacy RFB 3.8 clipboard converts cleanly between UTF-8 and Latin-1", async (t) => {
  const rfb = await startMockRfbServer({ extendedClipboard: false });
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

  await waitFor(() => rfb.events.encodings.length === 1);
  assert.ok(rfb.events.encodings[0].includes(RFB_PSEUDO_EXTENDED_CLIPBOARD));

  const controller = connectClient(bridge.controlPort);
  t.after(() => controller.socket.destroy());
  assert.equal((await controller.nextFrame()).type, MSG.META);

  // Client -> Server: UTF-8 converted to ISO 8859-1 (Latin-1), non-Latin-1 replaced with '?'
  controller.socket.write(encodeFrame(MSG.CLIPBOARD_IN, Buffer.from("café naïve 日本", "utf8")));
  await waitFor(() => rfb.events.cutTextBuffers.length === 1);
  assert.deepEqual(rfb.events.cutTextBuffers[0], Buffer.from("caf\xe9 na\xefve ??", "latin1"));

  // Server -> Client: Latin-1 bytes converted to valid UTF-8
  rfb.sendServerCutText(Buffer.from("Gr\xfc\xdfe caf\xe9", "latin1"));
  const clipFrame = await controller.nextFrame();
  assert.equal(clipFrame.type, MSG.CLIPBOARD_OUT);
  assert.equal(clipFrame.payload.toString("utf8"), "Grüße café");
  assert.equal(rfb.events.framebufferRequests, 0);
});

test("RFB ExtendedClipboard negotiates UTF-8 and round-trips emoji, CJK, and newlines", async (t) => {
  const rfb = await startMockRfbServer({ extendedClipboard: true });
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

  await waitFor(() => rfb.events.extCapsReceived === 1);
  assert.ok(rfb.events.encodings[0].includes(RFB_PSEUDO_EXTENDED_CLIPBOARD));

  const controller = connectClient(bridge.controlPort);
  t.after(() => controller.socket.destroy());
  assert.equal((await controller.nextFrame()).type, MSG.META);

  // Client -> Server over ExtendedClipboard (Notify -> Request -> Provide with zlib UTF-8 + CRLF + NUL)
  const clientText = "Hello 🌍 日本語 café\nline2";
  controller.socket.write(encodeFrame(MSG.CLIPBOARD_IN, Buffer.from(clientText, "utf8")));
  await waitFor(() => rfb.events.extProvides.length === 1);
  assert.deepEqual(rfb.events.extNotifies, [EXT_CLIP_FORMAT_TEXT]);
  assert.equal(rfb.events.extProvides[0], "Hello 🌍 日本語 café\r\nline2\0");

  // Server -> Client over ExtendedClipboard (Notify -> Request -> Provide)
  rfb.sendServerExtNotify(EXT_CLIP_FORMAT_TEXT);
  await waitFor(() => rfb.events.extRequests.length === 1);
  assert.deepEqual(rfb.events.extRequests, [EXT_CLIP_FORMAT_TEXT]);

  rfb.sendServerExtProvide("Server 🚀 東京\r\nüber\0");
  const clipFrame = await controller.nextFrame();
  assert.equal(clipFrame.type, MSG.CLIPBOARD_OUT);
  assert.equal(clipFrame.payload.toString("utf8"), "Server 🚀 東京\nüber");
  assert.equal(rfb.events.framebufferRequests, 0);
});

test("close() waits for hung encoder that ignores SIGTERM and sends SIGKILL before resolving", async (t) => {
  const encoders = [];
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    killTimeoutMs: 500,
    closeKillTimeoutMs: 40,
    spawnEncoder: () => {
      const proc = createFakeEncoder();
      proc.autoExitOnTerm = false;
      encoders.push(proc);
      return proc;
    },
  });
  await bridge.start();

  const viewer = connectClient(bridge.viewPort);
  t.after(() => viewer.socket.destroy());
  assert.equal((await viewer.nextFrame()).type, MSG.META);
  await waitFor(() => encoders.length === 1);

  await bridge.close();
  assert.deepEqual(encoders[0].signals, ["SIGTERM", "SIGKILL"]);
  assert.equal(bridge.hasEncoder(), false);
});

test("ptsUs stays monotonically non-decreasing across pause/resume and encoder restart", async (t) => {
  const encoders = [];
  let fakeClockUs = 10_000_000n;
  const bridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    restartDelayMs: 20,
    nowUs: () => fakeClockUs,
    spawnEncoder: () => {
      const proc = createFakeEncoder();
      encoders.push(proc);
      return proc;
    },
  });
  await bridge.start();
  t.after(() => bridge.close());

  const viewer = connectClient(bridge.viewPort);
  t.after(() => viewer.socket.destroy());
  assert.equal((await viewer.nextFrame()).type, MSG.META);
  await waitFor(() => encoders.length === 1);

  fakeClockUs = 10_050_000n;
  encoders[0].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1, SC4, P1]));
  const au1 = parseVideoAu((await viewer.nextFrame()).payload);
  assert.equal(au1.ptsUs, 50_000n);

  // Pause -> encoder 0 stops; advance clock and resume -> encoder 1 starts without resetting ptsUs to 0
  viewer.socket.write(encodeFrame(MSG.PAUSE, Buffer.from([1])));
  await waitFor(() => !bridge.hasEncoder());
  fakeClockUs = 10_200_000n;
  viewer.socket.write(encodeFrame(MSG.PAUSE, Buffer.from([0])));
  await waitFor(() => encoders.length === 2);

  fakeClockUs = 10_250_000n;
  encoders[1].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR1, SC4, P1]));
  const au2 = parseVideoAu((await viewer.nextFrame()).payload);
  assert.equal(au2.ptsUs, 250_000n);
  assert.ok(au2.ptsUs > au1.ptsUs);

  // Simulate encoder crash -> assembler flushes trailing P1, then auto-restart spawns encoder 2
  encoders[1].emit("exit", 1, null);
  const flushedP1 = parseVideoAu((await viewer.nextFrame()).payload);
  assert.equal(flushedP1.isKeyframe, false);
  assert.ok(flushedP1.ptsUs >= au2.ptsUs);
  await waitFor(() => encoders.length === 3);

  fakeClockUs = 10_400_000n;
  encoders[2].stdout.write(Buffer.concat([SC4, SPS, SC4, PPS, SC4, IDR2, SC4, P1]));
  const au3 = parseVideoAu((await viewer.nextFrame()).payload);
  assert.equal(au3.isKeyframe, true);
  assert.equal(au3.ptsUs, 400_000n);
  assert.ok(au3.ptsUs > au2.ptsUs);

  // Even if underlying clock steps backwards, ptsUs never decreases
  fakeClockUs = 10_300_000n;
  encoders[2].stdout.write(Buffer.concat([SC4, P2]));
  const au4 = parseVideoAu((await viewer.nextFrame()).payload);
  assert.equal(au4.ptsUs, 400_000n);
  assert.ok(au4.ptsUs >= au3.ptsUs);
});

test("start() removes startup error listeners and closes viewServer on partial bind failure", async (t) => {
  // Occupy a local port so controlServer bind fails after viewServer succeeds
  const blocker = net.createServer();
  await new Promise((resolve) => blocker.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve) => blocker.close(() => resolve())));
  const occupiedPort = blocker.address().port;

  const failingBridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: occupiedPort,
    rfbPort: null,
    spawnEncoder: () => createFakeEncoder(),
  });

  await assert.rejects(() => failingBridge.start(), { code: "EADDRINUSE" });
  assert.equal(failingBridge.viewServer.listening, false, "viewServer must be closed on partial bind failure");
  assert.equal(failingBridge.controlServer.listening, false);

  // Normal start attaches runtime error handlers (replacing temporary startup ones)
  const okBridge = createStreamBridge({
    boxIp: "127.0.0.1",
    doorIp: "127.0.0.1",
    viewPort: 0,
    controlPort: 0,
    rfbPort: null,
    spawnEncoder: () => createFakeEncoder(),
  });
  await okBridge.start();
  t.after(() => okBridge.close());

  assert.equal(okBridge.viewServer.listenerCount("error"), 1);
  assert.equal(okBridge.controlServer.listenerCount("error"), 1);

  // Emitting multiple runtime errors must be caught by the persistent runtime handler (not crash)
  const origErr = console.error;
  const logged = [];
  console.error = (...args) => logged.push(args.join(" "));
  try {
    okBridge.viewServer.emit("error", new Error("transient-1"));
    okBridge.viewServer.emit("error", new Error("transient-2"));
  } finally {
    console.error = origErr;
  }
  assert.equal(logged.length, 2);
});
