// H.264 Annex-B 20fps stream bridge & RFB-backed control input endpoint for a browser box.
//  - :5903 (view-only): streams framed H.264 Annex-B Access Units, META, PONG; accepts PAUSE, KEYFRAME_REQ, PING.
//    Hard-drops all input/clipboard frames (0x20/0x21/0x22) and never sends server clipboard (0x02).
//  - :5904 (control): same video/control frames plus POINTER/KEY/CLIPBOARD relayed over one persistent
//    local RFB 3.8 connection to Xvnc (:5901) without ever requesting framebuffer pixels.
// Node built-ins only.
import net from "node:net";
import { spawn } from "node:child_process";
import dns from "node:dns/promises";
import { networkInterfaces } from "node:os";
import { pathToFileURL } from "node:url";
import zlib from "node:zlib";

export const MSG = Object.freeze({
  // Server -> Client
  VIDEO_AU: 0x01,
  CLIPBOARD_OUT: 0x02,
  META: 0x03,
  PONG: 0x04,
  // Client -> Server
  PAUSE: 0x10,
  KEYFRAME_REQ: 0x11,
  PING: 0x12,
  POINTER: 0x20,
  KEY: 0x21,
  CLIPBOARD_IN: 0x22,
});

export const HEADER_LEN = 5;
export const MAX_CLIPBOARD_BYTES = 512 * 1024;
export const BACKPRESSURE_BYTES = 256 * 1024;
export const MAX_STALLED_BYTES = 4 * BACKPRESSURE_BYTES;
export const RFB_PSEUDO_EXTENDED_CLIPBOARD = -1063131698; // 0xC0A1E5CE
export const EXT_CLIP_FORMAT_TEXT = 1 << 0;
export const EXT_CLIP_ACTION_CAPS = 1 << 24;
export const EXT_CLIP_ACTION_REQUEST = 1 << 25;
export const EXT_CLIP_ACTION_PEEK = 1 << 26;
export const EXT_CLIP_ACTION_NOTIFY = 1 << 27;
export const EXT_CLIP_ACTION_PROVIDE = 1 << 28;
const MAX_RFB_CUT_TEXT_BYTES = 4 * 1024 * 1024;
const START_CODE_4 = Buffer.from([0x00, 0x00, 0x00, 0x01]);

export function truncateUtf8(buf, maxBytes) {
  if (buf.length <= maxBytes) return buf;
  let end = maxBytes;
  // Walk back past UTF-8 continuation bytes (10xxxxxx) to avoid splitting a multi-byte code point.
  while (end > 0 && (buf[end] & 0xc0) === 0x80) end--;
  if (end < maxBytes) {
    // Check if the leading byte at `end` starts a sequence that extends past `maxBytes`.
    const lead = buf[end];
    let seqLen = 1;
    if ((lead & 0xe0) === 0xc0) seqLen = 2;
    else if ((lead & 0xf0) === 0xe0) seqLen = 3;
    else if ((lead & 0xf8) === 0xf0) seqLen = 4;
    if (end + seqLen <= maxBytes) end += seqLen;
  }
  return buf.subarray(0, end);
}

export function encodeFrame(type, payload = Buffer.alloc(0)) {
  const buf = Buffer.allocUnsafe(HEADER_LEN + payload.length);
  buf[0] = type & 0xff;
  buf.writeUInt32BE(payload.length, 1);
  if (payload.length > 0) payload.copy(buf, HEADER_LEN);
  return buf;
}

export function encodeVideoAu({ ptsUs, isKeyframe, width, height, annexB }) {
  const payload = Buffer.allocUnsafe(13 + annexB.length);
  payload.writeBigUInt64BE(BigInt(ptsUs), 0);
  payload[8] = isKeyframe ? 0x01 : 0x00;
  payload.writeUInt16BE(width, 9);
  payload.writeUInt16BE(height, 11);
  annexB.copy(payload, 13);
  return encodeFrame(MSG.VIDEO_AU, payload);
}

// Capture and x264 share the box's CPUs with Chrome's software drawing; 60 fps took more than half a CPU.
export const STREAM_FPS = 20;

export function encodeMeta({ width = 1280, height = 800, fps = STREAM_FPS, codec = "h264", control = false }) {
  const payload = Buffer.from(JSON.stringify({ width, height, fps, codec, control }), "utf8");
  return encodeFrame(MSG.META, payload);
}

export function encodePong(clientTsUs) {
  const payload = Buffer.allocUnsafe(8);
  payload.writeBigUInt64BE(BigInt(clientTsUs), 0);
  return encodeFrame(MSG.PONG, payload);
}

export function encodeClipboard(data) {
  const raw = Buffer.isBuffer(data) ? data : Buffer.from(String(data), "utf8");
  const capped = raw.length > MAX_CLIPBOARD_BYTES ? truncateUtf8(raw, MAX_CLIPBOARD_BYTES) : raw;
  return encodeFrame(MSG.CLIPBOARD_OUT, capped);
}

export class FrameDecoder {
  constructor(onFrame, { maxPayloadBytes = MAX_CLIPBOARD_BYTES, onError = null } = {}) {
    this.onFrame = onFrame;
    this.maxPayloadBytes = maxPayloadBytes;
    this.onError = onError;
    this.buffer = Buffer.alloc(0);
    this.failed = false;
  }

  push(chunk) {
    if (this.failed || !chunk || chunk.length === 0) return;
    this.buffer = this.buffer.length === 0 ? Buffer.from(chunk) : Buffer.concat([this.buffer, chunk]);
    let offset = 0;
    while (this.buffer.length - offset >= HEADER_LEN) {
      const type = this.buffer[offset];
      const payloadLen = this.buffer.readUInt32BE(offset + 1);
      if (payloadLen > this.maxPayloadBytes) {
        this.failed = true;
        this.buffer = Buffer.alloc(0);
        const err = new Error(`frame payload ${payloadLen} exceeds limit ${this.maxPayloadBytes}`);
        if (this.onError) this.onError(err);
        else throw err;
        return;
      }
      const total = HEADER_LEN + payloadLen;
      if (this.buffer.length - offset < total) break;
      const payload = Buffer.from(this.buffer.subarray(offset + HEADER_LEN, offset + total));
      offset += total;
      this.onFrame({ type, payload });
      if (this.failed) return;
    }
    if (offset > 0) {
      this.buffer = offset === this.buffer.length ? Buffer.alloc(0) : Buffer.from(this.buffer.subarray(offset));
    }
  }
}

/**
 * Splits an arbitrary H.264 Annex-B byte stream (`00 00 00 01` and `00 00 01` start codes)
 * into individual NAL unit payloads (without start codes) across any chunk boundary.
 */
export class AnnexBParser {
  constructor(onNal, onNextPrefix = null) {
    this.onNal = onNal;
    this.onNextPrefix = onNextPrefix;
    this.pending = Buffer.alloc(0);
    this.started = false;
    this.scanPos = 0;
  }

  push(chunk) {
    if (!chunk || chunk.length === 0) return;
    this.pending = this.pending.length === 0 ? Buffer.from(chunk) : Buffer.concat([this.pending, chunk]);
    while (true) {
      const len = this.pending.length;
      if (len < 3) {
        this.scanPos = 0;
        break;
      }
      let foundStart = -1;
      let foundLen = 0;
      let waitMore = false;
      const limit = len - 2;
      for (let i = this.scanPos; i < limit; i++) {
        if (this.pending[i] === 0 && this.pending[i + 1] === 0) {
          const b2 = this.pending[i + 2];
          if (b2 === 1) {
            foundStart = i;
            foundLen = 3;
            break;
          }
          if (b2 === 0) {
            if (i + 3 >= len) {
              // Could be a split 4-byte start code (`00 00 00 | 01`).
              this.scanPos = i;
              waitMore = true;
              break;
            }
            if (this.pending[i + 3] === 1) {
              foundStart = i;
              foundLen = 4;
              break;
            }
          }
        }
      }
      if (foundStart >= 0) {
        const prevNal = this.started && foundStart > 0 ? Buffer.from(this.pending.subarray(0, foundStart)) : null;
        this.started = true;
        this.pending =
          foundStart + foundLen === len
            ? Buffer.alloc(0)
            : Buffer.from(this.pending.subarray(foundStart + foundLen));
        this.scanPos = 0;
        if (prevNal) {
          this.onNal(prevNal);
        }
      } else {
        if (!waitMore) {
          this.scanPos = Math.max(0, len - 3);
        }
        break;
      }
    }
    if (this.onNextPrefix && this.started && this.pending.length >= 1) {
      this.onNextPrefix(this.pending.subarray(0, Math.min(2, this.pending.length)));
    }
  }

  flush() {
    if (this.started && this.pending.length > 0) {
      this.onNal(Buffer.from(this.pending));
    }
    this.pending = Buffer.alloc(0);
    this.started = false;
    this.scanPos = 0;
  }

  reset() {
    this.pending = Buffer.alloc(0);
    this.started = false;
    this.scanPos = 0;
  }
}

/**
 * Assembles Annex-B NALUs into H.264 Access Units with canonical `00 00 00 01` start codes.
 * Caches the latest SPS (NAL 7) and PPS (NAL 8), prepends SPS+PPS to every IDR (NAL 5),
 * and caches the latest complete IDR Access Unit for immediate delivery on new subscribers / KEYFRAME_REQ.
 */
export class AccessUnitAssembler {
  constructor(onAu) {
    this.onAu = onAu;
    this.sps = null;
    this.pps = null;
    this.lastKeyframeAu = null;
    this.hasNonKeyframeSinceIdr = false;
    this.currentNals = [];
    this.currentHasVcl = false;
    this.currentIsIdr = false;
    this.currentVclType = 0;
    this.parser = new AnnexBParser(
      (nal) => this.pushNal(nal),
      (prefix) => this.maybeFlushBeforeNext(prefix),
    );
  }

  pushChunk(chunk) {
    this.parser.push(chunk);
  }

  maybeFlushBeforeNext(nextPrefix) {
    if (!this.currentHasVcl || !nextPrefix || nextPrefix.length === 0) return;
    const nextType = nextPrefix[0] & 0x1f;
    if (nextType === 7 || nextType === 8 || nextType === 9 || nextType === 6) {
      this.emitCurrentAu();
      return;
    }
    if (nextType === 5 || nextType === 1) {
      if (nextType !== this.currentVclType) {
        this.emitCurrentAu();
      } else if (nextPrefix.length >= 2 && (nextPrefix[1] & 0x80) !== 0) {
        this.emitCurrentAu();
      }
    }
  }

  pushNal(nal) {
    if (!nal || nal.length === 0) return;
    const nalType = nal[0] & 0x1f;
    if (nalType === 7) {
      if (this.currentHasVcl) this.emitCurrentAu();
      this.sps = Buffer.from(nal);
      return;
    }
    if (nalType === 8) {
      if (this.currentHasVcl) this.emitCurrentAu();
      this.pps = Buffer.from(nal);
      return;
    }
    if (nalType === 9) {
      if (this.currentHasVcl) this.emitCurrentAu();
      return;
    }
    if (nalType === 6) {
      if (this.currentHasVcl) this.emitCurrentAu();
      this.currentNals.push(nal);
      return;
    }
    if (nalType === 5 || nalType === 1) {
      // ITU-T H.264 7.4.1.2.4: first_mb_in_slice == 0 encodes as MSB=1 in slice header byte 0 (`nal[1]`).
      const isFirstSlice = nal.length < 2 || (nal[1] & 0x80) !== 0;
      if (this.currentHasVcl && (isFirstSlice || nalType !== this.currentVclType)) {
        this.emitCurrentAu();
      }
      this.currentNals.push(nal);
      this.currentHasVcl = true;
      this.currentVclType = nalType;
      if (nalType === 5) this.currentIsIdr = true;
      return;
    }
  }

  emitCurrentAu() {
    if (!this.currentHasVcl) {
      this.currentNals = [];
      return;
    }
    const parts = [];
    if (this.currentIsIdr) {
      if (this.sps) {
        parts.push(START_CODE_4, this.sps);
      }
      if (this.pps) {
        parts.push(START_CODE_4, this.pps);
      }
    }
    for (const nal of this.currentNals) {
      parts.push(START_CODE_4, nal);
    }
    const data = Buffer.concat(parts);
    const isKeyframe = this.currentIsIdr;
    if (isKeyframe) {
      this.lastKeyframeAu = data;
      this.hasNonKeyframeSinceIdr = false;
    } else if (this.lastKeyframeAu) {
      this.hasNonKeyframeSinceIdr = true;
    }
    this.currentNals = [];
    this.currentHasVcl = false;
    this.currentIsIdr = false;
    this.currentVclType = 0;
    this.onAu({ data, isKeyframe });
  }

  flush() {
    this.parser.flush();
    this.emitCurrentAu();
  }

  reset() {
    this.parser.reset();
    this.sps = null;
    this.pps = null;
    this.lastKeyframeAu = null;
    this.hasNonKeyframeSinceIdr = false;
    this.currentNals = [];
    this.currentHasVcl = false;
    this.currentIsIdr = false;
    this.currentVclType = 0;
  }
}

export function buildFfmpegArgs({ display = ":1.0", width = 1280, height = 800, fps = STREAM_FPS } = {}) {
  return [
    "-f", "x11grab",
    "-framerate", String(fps),
    "-video_size", `${width}x${height}`,
    "-i", display,
    "-c:v", "libx264",
    "-preset", "ultrafast",
    "-tune", "zerolatency",
    "-profile:v", "main",
    "-pix_fmt", "yuv420p",
    "-bf", "0",
    "-g", String(fps * 2), // A keyframe every two seconds: a viewer that joins waits for the next one.
    "-b:v", "4M",
    "-maxrate", "6M",
    "-bufsize", "1M",
    "-f", "h264",
    "pipe:1",
  ];
}

// RFB 3.8 Client-to-Server message encoders (RFC 6143)
export function encodeRfbKey(down, keysym) {
  const buf = Buffer.allocUnsafe(8);
  buf[0] = 4; // KeyEvent
  buf[1] = down ? 1 : 0;
  buf[2] = 0;
  buf[3] = 0;
  buf.writeUInt32BE(keysym >>> 0, 4);
  return buf;
}

export function encodeRfbPointer(x, y, buttonMask) {
  const buf = Buffer.allocUnsafe(6);
  buf[0] = 5; // PointerEvent
  buf[1] = buttonMask & 0xff;
  buf.writeUInt16BE(x & 0xffff, 2);
  buf.writeUInt16BE(y & 0xffff, 4);
  return buf;
}

export function utf8ToLatin1(data, maxBytes = MAX_CLIPBOARD_BYTES) {
  const str = Buffer.isBuffer(data) ? data.toString("utf8") : String(data);
  const bytes = [];
  for (const ch of str) {
    if (bytes.length >= maxBytes) break;
    const code = ch.codePointAt(0);
    bytes.push(code <= 0xff ? code : 0x3f);
  }
  return Buffer.from(bytes);
}

export function latin1ToUtf8(buf, maxBytes = MAX_CLIPBOARD_BYTES) {
  const utf8 = Buffer.from(buf.toString("latin1"), "utf8");
  return utf8.length > maxBytes ? truncateUtf8(utf8, maxBytes) : utf8;
}

export function encodeRfbSetEncodings(encodings) {
  const buf = Buffer.allocUnsafe(4 + encodings.length * 4);
  buf[0] = 2; // SetEncodings
  buf[1] = 0;
  buf.writeUInt16BE(encodings.length, 2);
  for (let i = 0; i < encodings.length; i++) {
    buf.writeInt32BE(encodings[i], 4 + i * 4);
  }
  return buf;
}

export function encodeRfbClientCutText(data) {
  const latin1 = utf8ToLatin1(data, MAX_CLIPBOARD_BYTES);
  const buf = Buffer.allocUnsafe(8 + latin1.length);
  buf[0] = 6; // ClientCutText
  buf[1] = 0;
  buf[2] = 0;
  buf[3] = 0;
  buf.writeUInt32BE(latin1.length, 4);
  if (latin1.length > 0) latin1.copy(buf, 8);
  return buf;
}

export function encodeRfbExtendedClipboard(body) {
  const buf = Buffer.allocUnsafe(8 + body.length);
  buf[0] = 6; // ClientCutText (extended when length < 0)
  buf[1] = 0;
  buf[2] = 0;
  buf[3] = 0;
  buf.writeInt32BE(-body.length, 4);
  if (body.length > 0) body.copy(buf, 8);
  return buf;
}

export function encodeRfbExtendedClipboardCaps() {
  const body = Buffer.allocUnsafe(8);
  const flags =
    (EXT_CLIP_ACTION_CAPS |
      EXT_CLIP_ACTION_REQUEST |
      EXT_CLIP_ACTION_PEEK |
      EXT_CLIP_ACTION_NOTIFY |
      EXT_CLIP_ACTION_PROVIDE |
      EXT_CLIP_FORMAT_TEXT) >>>
    0;
  body.writeUInt32BE(flags, 0);
  // 0 = request Notify/Request handshake rather than unsolicited Provide
  body.writeUInt32BE(0, 4);
  return encodeRfbExtendedClipboard(body);
}

export function encodeRfbExtendedClipboardNotify(formats) {
  const body = Buffer.allocUnsafe(4);
  body.writeUInt32BE((EXT_CLIP_ACTION_NOTIFY | (formats & 0xffff)) >>> 0, 0);
  return encodeRfbExtendedClipboard(body);
}

export function encodeRfbExtendedClipboardRequest(formats) {
  const body = Buffer.allocUnsafe(4);
  body.writeUInt32BE((EXT_CLIP_ACTION_REQUEST | (formats & 0xffff)) >>> 0, 0);
  return encodeRfbExtendedClipboard(body);
}

export function encodeRfbExtendedClipboardProvide(data) {
  const str = Buffer.isBuffer(data) ? data.toString("utf8") : String(data);
  const normalized = str.replace(/\r\n|\r|\n/g, "\r\n");
  const textBytes = truncateUtf8(Buffer.from(normalized, "utf8"), MAX_CLIPBOARD_BYTES);
  const uncompressed = Buffer.allocUnsafe(4 + textBytes.length + 1);
  uncompressed.writeUInt32BE(textBytes.length + 1, 0);
  textBytes.copy(uncompressed, 4);
  uncompressed[4 + textBytes.length] = 0;
  const deflated = zlib.deflateSync(uncompressed);
  const body = Buffer.allocUnsafe(4 + deflated.length);
  body.writeUInt32BE((EXT_CLIP_ACTION_PROVIDE | EXT_CLIP_FORMAT_TEXT) >>> 0, 0);
  deflated.copy(body, 4);
  return encodeRfbExtendedClipboard(body);
}

/**
 * Persistent local RFB 3.8 client to Xvnc (:5901) used by the control port (:5904).
 * Negotiates SecurityTypes=None, sets ClientInit shared=1, advertises ExtendedClipboard UTF-8
 * (with Latin-1 fallback for legacy RFB 3.8 servers), NEVER sends FramebufferUpdateRequest
 * (so Xvnc sends 0 pixels), forwards PointerEvent/KeyEvent/ClientCutText, and relays ServerCutText.
 */
export class RfbClient {
  constructor({ host, port, onClipboard = () => {}, reconnectDelayMs = 250, maxPending = 64 } = {}) {
    this.host = host;
    this.port = port;
    this.onClipboard = onClipboard;
    this.reconnectDelayMs = reconnectDelayMs;
    this.maxPending = maxPending;
    this.socket = null;
    this.state = "idle";
    this.ready = false;
    this.closed = false;
    this.buf = Buffer.alloc(0);
    this.pending = [];
    this.reconnectTimer = null;
    this.backoff = reconnectDelayMs;
    this.extClipEnabled = false;
    this.extClipServerFormats = 0;
    this.extClipServerActions = 0;
    this.localClipboardText = null;
  }

  start() {
    if (this.closed || this.socket) return;
    this._connect();
  }

  close() {
    this.closed = true;
    this.ready = false;
    this.extClipEnabled = false;
    this.extClipServerFormats = 0;
    this.extClipServerActions = 0;
    this.localClipboardText = null;
    this.pending = [];
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.socket) {
      this.socket.destroy();
      this.socket = null;
    }
  }

  sendPointer(x, y, buttonMask) {
    this._send(encodeRfbPointer(x, y, buttonMask));
  }

  sendKey(down, keysym) {
    this._send(encodeRfbKey(down, keysym));
  }

  sendClipboard(data) {
    const text = Buffer.isBuffer(data) ? data.toString("utf8") : String(data);
    this.localClipboardText = text;
    if (this.extClipEnabled && (this.extClipServerFormats & EXT_CLIP_FORMAT_TEXT) !== 0) {
      if ((this.extClipServerActions & EXT_CLIP_ACTION_NOTIFY) !== 0) {
        this._send(encodeRfbExtendedClipboardNotify(EXT_CLIP_FORMAT_TEXT));
        return;
      }
      if ((this.extClipServerActions & EXT_CLIP_ACTION_PROVIDE) !== 0) {
        this._send(encodeRfbExtendedClipboardProvide(text));
        return;
      }
    }
    this._send(encodeRfbClientCutText(text));
  }

  _send(msg) {
    if (this.closed) return;
    if (this.ready && this.socket && !this.socket.destroyed) {
      this.socket.write(msg);
      return;
    }
    if (this.pending.length >= this.maxPending) this.pending.shift();
    this.pending.push(msg);
  }

  _connect() {
    if (this.closed) return;
    this.state = "version";
    this.ready = false;
    this.extClipEnabled = false;
    this.extClipServerFormats = 0;
    this.extClipServerActions = 0;
    this.buf = Buffer.alloc(0);
    const sock = net.connect(this.port, this.host);
    this.socket = sock;
    sock.setNoDelay(true);
    sock.on("data", (chunk) => this._onData(sock, chunk));
    sock.on("error", () => {});
    sock.on("close", () => {
      if (this.socket === sock) {
        this.socket = null;
        this.ready = false;
        this.extClipEnabled = false;
        this.extClipServerFormats = 0;
        this.extClipServerActions = 0;
        this.state = "idle";
        this.buf = Buffer.alloc(0);
        this._scheduleReconnect();
      }
    });
  }

  _scheduleReconnect() {
    if (this.closed || this.reconnectTimer) return;
    const delay = this.backoff;
    this.backoff = Math.min(this.backoff * 2, 2000);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      this._connect();
    }, delay);
    if (this.reconnectTimer.unref) this.reconnectTimer.unref();
  }

  _handleExtendedClipboard(sock, body) {
    if (body.length < 4) return;
    const flags = body.readUInt32BE(0);
    const formats = flags & 0xffff;
    const actions = (flags & 0xff000000) >>> 0;

    if ((actions & EXT_CLIP_ACTION_CAPS) !== 0) {
      let formatCount = 0;
      for (let i = 0; i <= 15; i++) {
        if ((formats & (1 << i)) !== 0) formatCount++;
      }
      if (body.length < 4 + formatCount * 4) return;
      this.extClipServerFormats = formats;
      this.extClipServerActions = actions;
      this.extClipEnabled = (formats & EXT_CLIP_FORMAT_TEXT) !== 0;
      if (!sock.destroyed && sock.writable) {
        sock.write(encodeRfbExtendedClipboardCaps());
      }
    } else if (actions === EXT_CLIP_ACTION_REQUEST) {
      if (
        (formats & EXT_CLIP_FORMAT_TEXT) !== 0 &&
        this.localClipboardText !== null &&
        (this.extClipServerActions & EXT_CLIP_ACTION_PROVIDE) !== 0 &&
        !sock.destroyed &&
        sock.writable
      ) {
        sock.write(encodeRfbExtendedClipboardProvide(this.localClipboardText));
      }
    } else if (actions === EXT_CLIP_ACTION_PEEK) {
      if ((this.extClipServerActions & EXT_CLIP_ACTION_NOTIFY) !== 0 && !sock.destroyed && sock.writable) {
        sock.write(
          encodeRfbExtendedClipboardNotify(this.localClipboardText !== null ? EXT_CLIP_FORMAT_TEXT : 0),
        );
      }
    } else if (actions === EXT_CLIP_ACTION_NOTIFY) {
      if (
        (formats & EXT_CLIP_FORMAT_TEXT) !== 0 &&
        (this.extClipServerActions & EXT_CLIP_ACTION_REQUEST) !== 0 &&
        !sock.destroyed &&
        sock.writable
      ) {
        sock.write(encodeRfbExtendedClipboardRequest(EXT_CLIP_FORMAT_TEXT));
      }
    } else if (actions === EXT_CLIP_ACTION_PROVIDE) {
      if ((formats & EXT_CLIP_FORMAT_TEXT) === 0) return;
      let inflated;
      try {
        inflated = zlib.inflateSync(body.subarray(4), { maxOutputLength: MAX_RFB_CUT_TEXT_BYTES });
      } catch {
        return;
      }
      let offset = 0;
      let textSlice = null;
      for (let i = 0; i <= 15; i++) {
        const format = 1 << i;
        if ((formats & format) === 0) continue;
        if (offset + 4 > inflated.length) break;
        const size = inflated.readUInt32BE(offset);
        offset += 4;
        if (offset + size > inflated.length) break;
        if (format === EXT_CLIP_FORMAT_TEXT) {
          textSlice = inflated.subarray(offset, offset + size);
          break;
        }
        offset += size;
      }
      if (textSlice !== null) {
        if (textSlice.length > 0 && textSlice[textSlice.length - 1] === 0) {
          textSlice = textSlice.subarray(0, textSlice.length - 1);
        }
        const text = textSlice.toString("utf8").replace(/\r\n/g, "\n");
        const capped = truncateUtf8(Buffer.from(text, "utf8"), MAX_CLIPBOARD_BYTES);
        this.localClipboardText = null;
        this.onClipboard(capped);
      }
    }
  }

  _onData(sock, chunk) {
    if (this.socket !== sock || this.closed) return;
    this.buf = this.buf.length === 0 ? Buffer.from(chunk) : Buffer.concat([this.buf, chunk]);
    while (this.socket === sock && !this.closed) {
      if (this.state === "version") {
        if (this.buf.length < 12) return;
        const ver = this.buf.subarray(0, 12).toString("latin1");
        this.buf = Buffer.from(this.buf.subarray(12));
        if (!ver.startsWith("RFB ")) {
          sock.destroy();
          return;
        }
        sock.write("RFB 003.008\n");
        this.state = "sec_types";
      } else if (this.state === "sec_types") {
        if (this.buf.length < 1) return;
        const count = this.buf[0];
        if (count === 0) {
          sock.destroy();
          return;
        }
        if (this.buf.length < 1 + count) return;
        const types = this.buf.subarray(1, 1 + count);
        this.buf = Buffer.from(this.buf.subarray(1 + count));
        if (!types.includes(1)) {
          sock.destroy();
          return;
        }
        sock.write(Buffer.from([1])); // SecurityType None (1)
        this.state = "sec_result";
      } else if (this.state === "sec_result") {
        if (this.buf.length < 4) return;
        const status = this.buf.readUInt32BE(0);
        this.buf = Buffer.from(this.buf.subarray(4));
        if (status !== 0) {
          sock.destroy();
          return;
        }
        sock.write(Buffer.from([1])); // ClientInit shared=1
        this.state = "server_init";
      } else if (this.state === "server_init") {
        if (this.buf.length < 24) return;
        const nameLen = this.buf.readUInt32BE(20);
        if (nameLen > 65536) {
          sock.destroy();
          return;
        }
        if (this.buf.length < 24 + nameLen) return;
        this.buf = Buffer.from(this.buf.subarray(24 + nameLen));
        this.state = "ready";
        this.ready = true;
        this.backoff = this.reconnectDelayMs;
        // Advertise ExtendedClipboard (UTF-8) without ever requesting framebuffer updates.
        sock.write(encodeRfbSetEncodings([RFB_PSEUDO_EXTENDED_CLIPBOARD]));
        if (this.pending.length > 0) {
          const queued = this.pending;
          this.pending = [];
          for (const msg of queued) sock.write(msg);
        }
      } else if (this.state === "ready") {
        if (this.buf.length < 1) return;
        const type = this.buf[0];
        if (type === 2) {
          // Bell (1 byte)
          this.buf = Buffer.from(this.buf.subarray(1));
        } else if (type === 3) {
          // ServerCutText: [u8 3][3 pad][i32be length][body]
          // length >= 0: legacy RFB 3.8 Latin-1 text; length < 0: ExtendedClipboard payload.
          if (this.buf.length < 8) return;
          const signedLen = this.buf.readInt32BE(4);
          if (signedLen >= 0) {
            if (signedLen > MAX_RFB_CUT_TEXT_BYTES) {
              sock.destroy();
              return;
            }
            if (this.buf.length < 8 + signedLen) return;
            const raw = Buffer.from(this.buf.subarray(8, 8 + signedLen));
            this.buf = Buffer.from(this.buf.subarray(8 + signedLen));
            this.onClipboard(latin1ToUtf8(raw, MAX_CLIPBOARD_BYTES));
          } else {
            const extLen = -signedLen;
            if (extLen < 4 || extLen > MAX_RFB_CUT_TEXT_BYTES) {
              sock.destroy();
              return;
            }
            if (this.buf.length < 8 + extLen) return;
            const body = Buffer.from(this.buf.subarray(8, 8 + extLen));
            this.buf = Buffer.from(this.buf.subarray(8 + extLen));
            this._handleExtendedClipboard(sock, body);
          }
        } else if (type === 1) {
          // SetColourMapEntries: [u8 1][u8 pad][u16be first][u16be num][num * 6 bytes]
          if (this.buf.length < 6) return;
          const num = this.buf.readUInt16BE(4);
          const total = 6 + num * 6;
          if (this.buf.length < total) return;
          this.buf = Buffer.from(this.buf.subarray(total));
        } else {
          // Unexpected message (we never request FramebufferUpdate). Reset connection cleanly.
          sock.destroy();
          return;
        }
      } else {
        return;
      }
    }
  }
}

function normalizeDisplay(raw) {
  const value = String(raw || ":1").trim();
  return value.includes(".") ? value : `${value}.0`;
}

export function createStreamBridge(options = {}) {
  const boxIp = options.boxIp ?? process.env.SWARMHUB_BOX_IP ?? process.env.BOX_IP ?? "127.0.0.1";
  const doorIp = options.doorIp ?? process.env.SWARMHUB_DOOR_IP ?? process.env.DOOR_IP ?? "";
  const viewPort = options.viewPort ?? 5903;
  const controlPort = options.controlPort ?? 5904;
  const rfbHost = options.rfbHost ?? boxIp;
  const rfbPort = options.rfbPort === undefined ? 5901 : options.rfbPort;
  const width = options.width ?? 1280;
  const height = options.height ?? 800;
  const fps = options.fps ?? STREAM_FPS;
  const display = normalizeDisplay(options.display ?? process.env.DISPLAY ?? ":1.0");
  const backpressureBytes = options.backpressureBytes ?? BACKPRESSURE_BYTES;
  const maxStalledBytes = options.maxStalledBytes ?? backpressureBytes * 4;
  const killTimeoutMs = options.killTimeoutMs ?? 2000;
  const closeKillTimeoutMs = options.closeKillTimeoutMs ?? Math.min(killTimeoutMs, 1000);
  const restartDelayMs = options.restartDelayMs ?? 500;
  const spawnEncoder =
    options.spawnEncoder ??
    ((args) => spawn("ffmpeg", args, { stdio: ["ignore", "pipe", "pipe"] }));
  const nowUs = options.nowUs ?? (() => process.hrtime.bigint() / 1000n);

  const clients = new Set();
  let closed = false;
  let encoder = null;
  const bridgeBaseUs = nowUs();
  let lastPtsUs = 0n;
  let restartTimer = null;
  const stoppingEntries = new Set();

  const assembler = new AccessUnitAssembler(({ data, isKeyframe }) => {
    broadcastAu(data, isKeyframe);
  });

  const rfb =
    rfbPort !== null
      ? new RfbClient({
          host: rfbHost,
          port: rfbPort,
          reconnectDelayMs: options.rfbReconnectDelayMs ?? 250,
          onClipboard: (utf8Buf) => {
            const frame = encodeClipboard(utf8Buf);
            for (const client of clients) {
              if (client.control && !client.socket.destroyed && client.socket.writable) {
                client.socket.write(frame);
              }
            }
          },
        })
      : null;

  function activeUnpausedCount() {
    let count = 0;
    for (const client of clients) {
      if (!client.paused && !client.socket.destroyed) count++;
    }
    return count;
  }

  function currentPtsUs() {
    const delta = nowUs() - bridgeBaseUs;
    const candidate = delta >= 0n ? delta : 0n;
    if (candidate < lastPtsUs) {
      return lastPtsUs;
    }
    lastPtsUs = candidate;
    return candidate;
  }

  function isClientBackpressured(client) {
    const queued = client.socket.writableLength;
    if (queued > maxStalledBytes) {
      client.socket.destroy();
      return true;
    }
    if (queued > backpressureBytes) {
      client.dropUntilIdr = true;
      return true;
    }
    return false;
  }

  function broadcastAu(annexB, isKeyframe) {
    const ptsUs = currentPtsUs();
    const frame = encodeVideoAu({ ptsUs, isKeyframe, width, height, annexB });
    for (const client of clients) {
      if (client.paused || client.socket.destroyed || !client.socket.writable) continue;
      if (isKeyframe) {
        if (isClientBackpressured(client)) continue;
        client.awaitingKeyframe = false;
        client.dropUntilIdr = false;
        client.socket.write(frame);
      } else {
        if (client.socket.writableLength > maxStalledBytes) {
          client.socket.destroy();
          continue;
        }
        if (client.awaitingKeyframe || client.dropUntilIdr) continue;
        if (isClientBackpressured(client)) continue;
        client.socket.write(frame);
      }
    }
  }

  function sendCachedKeyframe(client) {
    if (!assembler.lastKeyframeAu || client.paused || client.socket.destroyed || !client.socket.writable) {
      return false;
    }
    if (isClientBackpressured(client)) {
      return false;
    }
    const frame = encodeVideoAu({
      ptsUs: currentPtsUs(),
      isKeyframe: true,
      width,
      height,
      annexB: assembler.lastKeyframeAu,
    });
    if (!assembler.hasNonKeyframeSinceIdr) {
      client.awaitingKeyframe = false;
      client.dropUntilIdr = false;
    } else {
      client.awaitingKeyframe = true;
    }
    client.socket.write(frame);
    return true;
  }

  function startEncoder() {
    if (closed || encoder) return;
    if (restartTimer) {
      clearTimeout(restartTimer);
      restartTimer = null;
    }
    assembler.reset();
    const args = buildFfmpegArgs({ display, width, height, fps });
    const proc = spawnEncoder(args);
    encoder = proc;
    if (proc.stdout) {
      proc.stdout.on("data", (chunk) => {
        if (encoder !== proc) return;
        assembler.pushChunk(chunk);
      });
    }
    if (proc.stderr) {
      // Drain stderr so ffmpeg can never block on a full pipe buffer.
      proc.stderr.resume();
    }
    const onEnd = () => {
      if (encoder !== proc) return;
      assembler.flush();
      encoder = null;
      if (!closed && activeUnpausedCount() > 0 && !restartTimer) {
        restartTimer = setTimeout(() => {
          restartTimer = null;
          if (!closed && activeUnpausedCount() > 0) startEncoder();
        }, restartDelayMs);
        if (restartTimer.unref) restartTimer.unref();
      }
    };
    proc.on("exit", onEnd);
    proc.on("error", onEnd);
  }

  function stopEncoder(timeoutMs = killTimeoutMs, { refTimer = false } = {}) {
    if (restartTimer) {
      clearTimeout(restartTimer);
      restartTimer = null;
    }
    const proc = encoder;
    if (!proc) return;
    encoder = null;
    assembler.reset();

    let settled = false;
    let keepRef = refTimer;
    let killTimer = null;
    let resolveDone = null;
    const donePromise = new Promise((resolve) => {
      resolveDone = resolve;
    });

    const cleanup = () => {
      if (settled) return;
      settled = true;
      if (killTimer) {
        clearTimeout(killTimer);
        killTimer = null;
      }
      proc.removeListener("exit", cleanup);
      proc.removeListener("error", cleanup);
      stoppingEntries.delete(entry);
      resolveDone();
    };

    const forceKill = () => {
      if (settled) return;
      if (killTimer) {
        clearTimeout(killTimer);
        killTimer = null;
      }
      try {
        proc.kill("SIGKILL");
      } catch {}
      const finalTimer = setTimeout(cleanup, 50);
      if (!keepRef && finalTimer.unref) finalTimer.unref();
      killTimer = finalTimer;
    };

    const entry = {
      donePromise,
      ensureDeadline(maxMs) {
        if (settled) return;
        keepRef = true;
        if (killTimer) clearTimeout(killTimer);
        killTimer = setTimeout(forceKill, maxMs);
      },
    };
    stoppingEntries.add(entry);

    proc.once("exit", cleanup);
    proc.once("error", cleanup);
    try {
      proc.kill("SIGTERM");
    } catch {
      cleanup();
      return;
    }
    killTimer = setTimeout(forceKill, timeoutMs);
    if (!keepRef && killTimer.unref) killTimer.unref();
  }

  function syncEncoder() {
    if (closed) {
      stopEncoder();
      return;
    }
    if (activeUnpausedCount() > 0) {
      startEncoder();
    } else {
      stopEncoder();
    }
  }

  function handleConnection(socket, control) {
    if (!doorIp || socket.remoteAddress !== doorIp) {
      socket.destroy();
      return;
    }
    socket.setNoDelay(true);
    socket.on("error", () => {});

    const client = {
      socket,
      control,
      paused: false,
      awaitingKeyframe: true,
      dropUntilIdr: false,
    };
    clients.add(client);

    // Send stream metadata immediately upon connect.
    socket.write(encodeMeta({ width, height, fps, codec: "h264", control }));

    // Ensure encoder is running and deliver cached keyframe immediately if available.
    syncEncoder();
    sendCachedKeyframe(client);

    const decoder = new FrameDecoder(
      ({ type, payload }) => {
        if (type === MSG.PAUSE) {
          if (payload.length !== 1) return;
          const nextPaused = payload[0] !== 0;
          if (client.paused !== nextPaused) {
            client.paused = nextPaused;
            syncEncoder();
            if (!client.paused) {
              if (!sendCachedKeyframe(client)) {
                client.awaitingKeyframe = true;
              }
            }
          }
        } else if (type === MSG.KEYFRAME_REQ) {
          if (payload.length !== 0) return;
          if (!client.paused) {
            if (!sendCachedKeyframe(client)) {
              client.awaitingKeyframe = true;
              syncEncoder();
            }
          }
        } else if (type === MSG.PING) {
          if (payload.length !== 8) return;
          const ts = payload.readBigUInt64BE(0);
          if (!socket.destroyed && socket.writable) {
            socket.write(encodePong(ts));
          }
        } else if (type === MSG.POINTER) {
          if (!client.control || payload.length !== 5) return;
          const x = payload.readUInt16BE(0);
          const y = payload.readUInt16BE(2);
          const buttonMask = payload[4];
          rfb?.sendPointer(x, y, buttonMask);
        } else if (type === MSG.KEY) {
          if (!client.control || payload.length !== 5) return;
          const down = payload[0] !== 0 ? 1 : 0;
          const keysym = payload.readUInt32BE(1);
          rfb?.sendKey(down, keysym);
        } else if (type === MSG.CLIPBOARD_IN) {
          if (!client.control) return;
          rfb?.sendClipboard(payload);
        }
      },
      {
        maxPayloadBytes: MAX_CLIPBOARD_BYTES,
        onError: () => socket.destroy(),
      },
    );

    socket.on("data", (chunk) => decoder.push(chunk));
    socket.on("close", () => {
      clients.delete(client);
      syncEncoder();
    });
  }

  const viewServer = net.createServer((socket) => handleConnection(socket, false));
  const controlServer = net.createServer((socket) => handleConnection(socket, true));

  function listenServer(server, port, host, label) {
    return new Promise((resolve, reject) => {
      const onError = (err) => {
        server.removeListener("listening", onListening);
        reject(err);
      };
      const onListening = () => {
        server.removeListener("error", onError);
        server.on("error", (err) => {
          console.error(`stream-bridge: ${label} server error:`, err?.message || err);
        });
        resolve();
      };
      server.once("error", onError);
      server.once("listening", onListening);
      server.listen(port, host);
    });
  }

  function closeServerIfListening(server) {
    return server.listening
      ? new Promise((resolve) => server.close(() => resolve()))
      : Promise.resolve();
  }

  return {
    viewServer,
    controlServer,
    assembler,
    rfb,
    get viewPort() {
      return viewServer.address()?.port ?? viewPort;
    },
    get controlPort() {
      return controlServer.address()?.port ?? controlPort;
    },
    activeUnpausedCount,
    hasEncoder: () => encoder !== null,
    async start() {
      if (!doorIp) {
        throw new Error("stream-bridge: DOOR_IP must be configured");
      }
      const results = await Promise.allSettled([
        listenServer(viewServer, viewPort, boxIp, "view"),
        listenServer(controlServer, controlPort, boxIp, "control"),
      ]);
      const failed = results.find((r) => r.status === "rejected");
      if (failed) {
        await Promise.all([
          closeServerIfListening(viewServer),
          closeServerIfListening(controlServer),
        ]);
        throw failed.reason;
      }
      rfb?.start();
    },
    async close() {
      closed = true;
      stopEncoder(closeKillTimeoutMs, { refTimer: true });
      for (const entry of stoppingEntries) {
        entry.ensureDeadline(closeKillTimeoutMs);
      }
      rfb?.close();
      for (const client of clients) client.socket.destroy();
      clients.clear();
      const pendingStops = Array.from(stoppingEntries, (e) => e.donePromise);
      await Promise.all([
        ...pendingStops,
        closeServerIfListening(viewServer),
        closeServerIfListening(controlServer),
      ]);
    },
  };
}

function detectBoxIp() {
  const fromEnv = process.env.SWARMHUB_BOX_IP || process.env.BOX_IP;
  if (fromEnv && net.isIPv4(fromEnv)) return fromEnv;
  for (const entries of Object.values(networkInterfaces())) {
    for (const entry of entries ?? []) {
      if (entry.family === "IPv4" && !entry.internal) return entry.address;
    }
  }
  return null;
}

async function detectDoorIp() {
  const fromEnv = process.env.SWARMHUB_DOOR_IP || process.env.DOOR_IP;
  if (fromEnv && net.isIPv4(fromEnv)) return fromEnv;
  try {
    const res = await dns.lookup("door", { family: 4 });
    if (res?.address && net.isIPv4(res.address)) return res.address;
  } catch {}
  return null;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const boxIp = detectBoxIp();
  const doorIp = await detectDoorIp();
  if (!boxIp || !doorIp) {
    console.error("stream-bridge: BOX_IP and DOOR_IP must be resolvable IPv4 addresses");
    process.exit(1);
  }
  const bridge = createStreamBridge({ boxIp, doorIp });
  await bridge.start();
  const shutdown = async () => {
    await bridge.close();
    process.exit(0);
  };
  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);
}
