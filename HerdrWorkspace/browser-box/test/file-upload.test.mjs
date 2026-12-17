import test from "node:test";
import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

import {
  buildUploadInterceptorScript,
  executeCdpFileUpload,
  formatFileUploadFallbackResult,
  resolveBoxFilePaths,
} from "../file-upload.mjs";
import {
  WsStreamParser,
  buildOverlayBootstrapScript,
  encodeWsFrame,
  startVisualProxy,
} from "../cdp-visual.mjs";
import { startMcpProxy } from "../mcp-proxy.mjs";

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const HERE = path.dirname(fileURLToPath(import.meta.url));
const BOX_DIR = path.resolve(HERE, "..");

function makeTempFilesEnv() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "swarmhub-upload-test-"));
  const filesDir = path.join(root, "files");
  const secretDir = path.join(root, "profile");
  fs.mkdirSync(filesDir);
  fs.mkdirSync(secretDir);
  fs.writeFileSync(path.join(secretDir, "Login Data"), "top-secret-db");
  const clip = path.join(filesDir, "clip.mp4");
  const voice = path.join(filesDir, "voice.mp3");
  const avatar = path.join(filesDir, "avatar.png");
  fs.writeFileSync(clip, "mp4-video-bytes");
  fs.writeFileSync(voice, "mp3-audio-bytes");
  fs.writeFileSync(avatar, "png-image-bytes");
  fs.symlinkSync(path.join(secretDir, "Login Data"), path.join(filesDir, "escape.db"));
  fs.mkdirSync(path.join(filesDir, "subdir"));
  return { root, filesDir, secretDir, clip, voice, avatar };
}

/**
 * Lightweight realistic DOM + ShadowRoot + DataTransfer + FileSystemFileHandle sandbox in node:vm
 * so unit tests execute the actual `buildUploadInterceptorScript()` code path.
 */
function createDomSandbox({ withShowOpenFilePicker = true } = {}) {
  class MockEvent {
    constructor(type, init = {}) {
      this.type = type;
      this.bubbles = Boolean(init.bubbles);
      this.cancelable = Boolean(init.cancelable);
      this.composed = Boolean(init.composed);
      this.target = null;
      this._stopped = false;
      this._path = [];
    }
    stopPropagation() {
      this._stopped = true;
    }
    composedPath() {
      return this._path.length > 0 ? this._path : this.target ? [this.target] : [];
    }
  }

  class MockDragEvent extends MockEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.dataTransfer = init.dataTransfer || null;
    }
  }

  class MockFile {
    constructor(parts, name, opts = {}) {
      this.name = name;
      this.type = opts.type || "";
      this.size = parts.reduce((n, p) => n + String(p).length, 0);
      this.lastModified = Date.now();
    }
  }

  class MockDataTransfer {
    constructor() {
      this._files = [];
      this.items = {
        add: (file) => {
          this._files.push(file);
        },
      };
    }
    get files() {
      return this._files.slice();
    }
  }

  class MockFileSystemFileHandle {
    get kind() {
      throw new TypeError("Illegal invocation");
    }
    get name() {
      throw new TypeError("Illegal invocation");
    }
    getFile() {
      throw new TypeError("Illegal invocation");
    }
  }

  class MockNode {
    constructor(nodeType) {
      this.nodeType = nodeType;
      this.parentNode = null;
      this.children = [];
      this._listeners = new Map();
    }
    get isConnected() {
      let cur = this;
      while (cur) {
        if (cur === doc) return true;
        cur = cur.parentNode || cur.host || null;
      }
      return false;
    }
    getRootNode() {
      let cur = this;
      while (cur.parentNode) cur = cur.parentNode;
      return cur;
    }
    appendChild(child) {
      if (child.parentNode) {
        const idx = child.parentNode.children.indexOf(child);
        if (idx >= 0) child.parentNode.children.splice(idx, 1);
      }
      child.parentNode = this;
      this.children.push(child);
      return child;
    }
    append(...nodes) {
      for (const node of nodes) {
        if (node && typeof node === "object") this.appendChild(node);
      }
    }
    addEventListener(type, fn, capture = false) {
      const key = `${type}:${capture ? "cap" : "bub"}`;
      if (!this._listeners.has(key)) this._listeners.set(key, []);
      this._listeners.get(key).push(fn);
    }
    dispatchEvent(ev) {
      ev.target = this;
      const chain = [];
      let cur = this;
      while (cur) {
        chain.push(cur);
        if (cur.parentNode) {
          cur = cur.parentNode;
        } else if (cur.host && (ev.composed || cur._mode === "open")) {
          cur = cur.host;
        } else {
          cur = null;
        }
      }
      ev._path = chain.slice();
      // Capture phase (window -> target)
      for (const fn of windowListeners.get(`${ev.type}:cap`) || []) {
        fn.call(win, ev);
      }
      for (let i = chain.length - 1; i >= 0 && !ev._stopped; i--) {
        const node = chain[i];
        for (const fn of node._listeners.get(`${ev.type}:cap`) || []) {
          fn.call(node, ev);
        }
      }
      // Target + bubble phase
      for (let i = 0; i < chain.length && !ev._stopped; i++) {
        const node = chain[i];
        for (const fn of node._listeners.get(`${ev.type}:bub`) || []) {
          fn.call(node, ev);
        }
        const propHandler = node[`on${ev.type}`];
        if (typeof propHandler === "function") {
          propHandler.call(node, ev);
        }
        if (!ev.bubbles) break;
      }
      if (ev.bubbles && !ev._stopped) {
        for (const fn of windowListeners.get(`${ev.type}:bub`) || []) {
          fn.call(win, ev);
        }
      }
      return true;
    }
    querySelectorAll(sel) {
      const out = [];
      const walk = (n) => {
        for (const c of n.children) {
          if (sel === "*" || (c.tagName && c.tagName.toLowerCase() === sel.toLowerCase())) {
            out.push(c);
          }
          walk(c);
        }
      };
      walk(this);
      return out;
    }
  }

  class MockShadowRoot extends MockNode {
    constructor(host, mode) {
      super(11);
      this.host = host;
      this._mode = mode;
    }
  }

  class MockElement extends MockNode {
    constructor(tagName) {
      super(1);
      this.tagName = tagName.toUpperCase();
      this.attrs = new Map();
      this.style = { cssText: "" };
      this.className = "";
      this.shadowRoot = null;
      this._closedShadow = null;
      this.disabled = false;
      this._visible = true;
    }
    setAttribute(k, v) {
      this.attrs.set(k, String(v));
      if (k === "class") this.className = String(v);
    }
    getAttribute(k) {
      return this.attrs.has(k) ? this.attrs.get(k) : null;
    }
    hasAttribute(k) {
      return this.attrs.has(k);
    }
    attachShadow({ mode }) {
      const sr = new MockShadowRoot(this, mode);
      if (mode === "open") this.shadowRoot = sr;
      else this._closedShadow = sr;
      return sr;
    }
    getBoundingClientRect() {
      return this._visible ? { left: 10, top: 10, width: 100, height: 40 } : { left: 0, top: 0, width: 0, height: 0 };
    }
  }

  class MockHTMLInputElement extends MockElement {
    constructor() {
      super("input");
      this.type = "text";
      this.multiple = false;
      this.accept = "";
      this.files = [];
      this.value = "";
      this.nativeClicks = 0;
      this.nativeShowPickers = 0;
    }
    click() {
      this.nativeClicks += 1;
    }
    showPicker() {
      this.nativeShowPickers += 1;
    }
  }

  const windowListeners = new Map();
  const doc = new MockNode(9);
  const htmlEl = new MockElement("html");
  const bodyEl = new MockElement("body");
  doc.appendChild(htmlEl);
  htmlEl.appendChild(bodyEl);
  doc.documentElement = htmlEl;
  doc.body = bodyEl;
  doc.createElement = (tag) => {
    if (String(tag).toLowerCase() === "input") return new MockHTMLInputElement();
    return new MockElement(tag);
  };

  let nativePickerCalls = 0;
  const win = {
    document: doc,
    HTMLInputElement: MockHTMLInputElement,
    ShadowRoot: MockShadowRoot,
    Event: MockEvent,
    DragEvent: MockDragEvent,
    DataTransfer: MockDataTransfer,
    File: MockFile,
    FileSystemFileHandle: MockFileSystemFileHandle,
    DOMException,
    getComputedStyle: (el) => ({
      display: el._visible ? "block" : "none",
      visibility: el._visible ? "visible" : "hidden",
      opacity: el._visible ? "1" : "0",
    }),
    addEventListener(type, fn, capture = false) {
      const key = `${type}:${capture ? "cap" : "bub"}`;
      if (!windowListeners.has(key)) windowListeners.set(key, []);
      windowListeners.get(key).push(fn);
    },
  };
  if (withShowOpenFilePicker) {
    win.showOpenFilePicker = async () => {
      nativePickerCalls += 1;
      throw new Error("Native OS picker must never be invoked when shimmed");
    };
  }
  win.window = win;

  const ctx = vm.createContext(win);
  vm.runInContext(buildUploadInterceptorScript(), ctx);

  return {
    ctx,
    win,
    doc,
    bodyEl,
    MockFile,
    MockEvent,
    MockHTMLInputElement,
    getNativePickerCalls: () => nativePickerCalls,
  };
}

// ---------------------------------------------------------------------------
// 1. In-page interceptor unit tests
// ---------------------------------------------------------------------------

test("showOpenFilePicker shim resolves handles with real File objects, respects multiple, and supports cancel", async () => {
  const { win, MockFile, getNativePickerCalls } = createDomSandbox({ withShowOpenFilePicker: true });

  // Single-file picker
  const promiseSingle = win.showOpenFilePicker({ multiple: false });
  assert.equal(getNativePickerCalls(), 0, "native showOpenFilePicker must not be invoked");
  assert.equal(win.__swarmhubUpload.inspect().hasPendingPicker, true);

  const staging = win.__swarmhubUpload.prepareStagingInput();
  staging.files = [new MockFile(["abc"], "clip.mp4", { type: "video/mp4" }), new MockFile(["def"], "extra.mp4")];

  const resSingle = win.__swarmhubUpload.fulfillPendingPickerFromStaging();
  assert.equal(resSingle.ok, true);
  assert.equal(resSingle.method, "showOpenFilePicker");
  assert.deepEqual(Array.from(resSingle.fileNames), ["clip.mp4"]);

  const handles = await promiseSingle;
  assert.equal(handles.length, 1);
  assert.ok(handles[0] instanceof win.FileSystemFileHandle);
  assert.equal(handles[0].kind, "file");
  assert.equal(handles[0].name, "clip.mp4");
  assert.equal(await handles[0].queryPermission(), "granted");
  assert.equal(await handles[0].isSameEntry(handles[0]), true);
  const file = await handles[0].getFile();
  assert.equal(file.name, "clip.mp4");
  assert.equal(file.type, "video/mp4");
  await assert.rejects(() => handles[0].createWritable(), (e) => e.name === "NotAllowedError");

  // Multi-file picker
  const promiseMulti = win.showOpenFilePicker({ multiple: true });
  const staging2 = win.__swarmhubUpload.prepareStagingInput();
  staging2.files = [new MockFile(["1"], "a.png"), new MockFile(["2"], "b.png")];
  const resMulti = win.__swarmhubUpload.fulfillPendingPickerFromStaging();
  assert.equal(resMulti.ok, true);
  assert.deepEqual(Array.from(resMulti.fileNames), ["a.png", "b.png"]);
  const multiHandles = await promiseMulti;
  assert.deepEqual(Array.from(multiHandles, (h) => h.name), ["a.png", "b.png"]);

  // Cancel rejects with AbortError
  const promiseCancel = win.showOpenFilePicker({});
  const cancelRes = win.__swarmhubUpload.cancelPendingPicker();
  assert.equal(cancelRes.hadPendingPicker, true);
  await assert.rejects(() => promiseCancel, (e) => e.name === "AbortError");
});

test("interceptor does not invent showOpenFilePicker on insecure origins where browser omits it", () => {
  const { win } = createDomSandbox({ withShowOpenFilePicker: false });
  assert.equal("showOpenFilePicker" in win, false);
});

test("detached dynamic <input type='file'> and showPicker() are tracked and receive input/change events", () => {
  const { win, doc, MockFile } = createDomSandbox();

  // Detached input created dynamically via document.createElement('input') and never appended
  const detached = doc.createElement("input");
  detached.type = "file";
  const events = [];
  detached.addEventListener("input", () => events.push("input"));
  detached.onchange = (e) => events.push(`change:${e.target.files.map((f) => f.name).join(",")}`);

  detached.click();
  assert.equal(detached.nativeClicks, 1, "original click() must still run so native choosers are unbroken");

  const info = win.__swarmhubUpload.inspect();
  assert.equal(info.hasTrackedInput, true);
  assert.equal(info.trackedInputConnected, false);
  assert.equal(info.trackedInputSource, "click");
  assert.equal(win.__swarmhubUpload.getTrackedInput(), detached);

  const staging = win.__swarmhubUpload.prepareStagingInput();
  staging.files = [new MockFile(["vid"], "clip.mp4", { type: "video/mp4" })];
  const transferred = win.__swarmhubUpload.transferStagingToInput(detached);
  assert.equal(transferred.ok, true);
  assert.deepEqual(events, ["input", "change:clip.mp4"]);

  // showPicker() tracking
  const pickerInput = doc.createElement("input");
  pickerInput.type = "file";
  pickerInput.showPicker();
  assert.equal(pickerInput.nativeShowPickers, 1);
  assert.equal(win.__swarmhubUpload.inspect().trackedInputSource, "showPicker");
  assert.equal(win.__swarmhubUpload.getTrackedInput(), pickerInput);
});

test("Shadow DOM inputs (closed + open) and multi-slot accept/click disambiguation work cleanly", () => {
  const { win, doc, bodyEl, MockEvent } = createDomSandbox();

  // 1. Closed Shadow DOM input captured via prototype.click()
  const closedHost = doc.createElement("div");
  const closedShadow = closedHost.attachShadow({ mode: "closed" });
  const closedInput = doc.createElement("input");
  closedInput.type = "file";
  closedShadow.appendChild(closedInput);
  bodyEl.appendChild(closedHost);

  closedInput.click();
  const closedInfo = win.__swarmhubUpload.inspect();
  assert.equal(closedInfo.hasTrackedInput, true);
  assert.equal(closedInfo.trackedInputInShadowDom, true);
  assert.equal(win.__swarmhubUpload.getTrackedInput(), closedInput);
  win.__swarmhubUpload.clearTrackedInput();

  // 2. Open Shadow DOM + multi-slot page (like Higgsfield Intone: image slot + audio slot)
  const imageCard = doc.createElement("div");
  const imgBtn = doc.createElement("button");
  const imgInput = doc.createElement("input");
  imgInput.type = "file";
  imgInput.accept = "image/*,.png,.jpg";
  imageCard.appendChild(imgBtn);
  imageCard.appendChild(imgInput);
  bodyEl.appendChild(imageCard);

  const audioHost = doc.createElement("div");
  const audioShadow = audioHost.attachShadow({ mode: "open" });
  const audioBtn = doc.createElement("button");
  const audioInput = doc.createElement("input");
  audioInput.type = "file";
  audioInput.accept = "audio/*,.mp3,.wav";
  audioShadow.appendChild(audioBtn);
  audioShadow.appendChild(audioInput);
  bodyEl.appendChild(audioHost);

  // Without any click, accept matching picks the exact right slot by filename extension
  const mp3Match = win.__swarmhubUpload.selectBestFileInput(["voice.mp3"]);
  assert.equal(mp3Match.found, true);
  assert.equal(mp3Match.inShadowDom, true);
  assert.equal(win.__swarmhubUpload.getSelectedInput(), audioInput);

  const pngMatch = win.__swarmhubUpload.selectBestFileInput(["avatar.png"]);
  assert.equal(pngMatch.found, true);
  assert.equal(pngMatch.inShadowDom, false);
  assert.equal(win.__swarmhubUpload.getSelectedInput(), imgInput);

  // Clicking a button inside the audio Shadow DOM slot prioritizes that slot even for generic filenames
  audioBtn.dispatchEvent(new MockEvent("click", { bubbles: true, composed: true }));
  const clickMatch = win.__swarmhubUpload.selectBestFileInput(["upload.bin"]);
  assert.equal(clickMatch.found, true);
  assert.equal(clickMatch.inShadowDom, true);
  assert.equal(win.__swarmhubUpload.getSelectedInput(), audioInput);

  // Internal staging input inside closed shadow host must NEVER leak events to window or DOM scan
  let windowSawInput = false;
  win.addEventListener("input", () => { windowSawInput = true; });
  const staging = win.__swarmhubUpload.prepareStagingInput();
  staging.dispatchEvent(new MockEvent("input", { bubbles: true, composed: true }));
  assert.equal(windowSawInput, false, "internal staging input events must not leak to the page");
});

test("dropzone fallback dispatches dragenter, dragover, and drop with DataTransfer files", () => {
  const { win, doc, bodyEl, MockFile } = createDomSandbox();

  const dropzone = doc.createElement("div");
  dropzone.setAttribute("data-dropzone", "true");
  bodyEl.appendChild(dropzone);

  const received = [];
  for (const type of ["dragenter", "dragover", "drop"]) {
    dropzone.addEventListener(type, (e) => {
      received.push({
        type,
        files: e.dataTransfer ? e.dataTransfer.files.map((f) => f.name) : [],
      });
    });
  }

  const staging = win.__swarmhubUpload.prepareStagingInput();
  staging.files = [new MockFile(["vid"], "clip.mp4", { type: "video/mp4" })];
  const res = win.__swarmhubUpload.dropFromStaging();
  assert.equal(res.ok, true);
  assert.equal(res.method, "dropzone");
  assert.deepEqual(Array.from(res.fileNames), ["clip.mp4"]);
  assert.deepEqual(received, [
    { type: "dragenter", files: ["clip.mp4"] },
    { type: "dragover", files: ["clip.mp4"] },
    { type: "drop", files: ["clip.mp4"] },
  ]);
});

// ---------------------------------------------------------------------------
// 2. End-to-end CDP + Visual Proxy + MCP Proxy integration tests
// ---------------------------------------------------------------------------

/**
 * Starts a mock Chrome DevTools server backed by a real `createDomSandbox()` VM so CDP calls
 * (`Runtime.evaluate`, `Runtime.callFunctionOn`, `DOM.setFileInputFiles`, `Page.fileChooserOpened`)
 * execute against actual `window.__swarmhubUpload` code.
 */
async function createUploadMockChrome({ withShowOpenFilePicker = true, rejectDetachedSetFiles = false } = {}) {
  const dom = createDomSandbox({ withShowOpenFilePicker });
  const remoteObjects = new Map();
  let nextObjId = 1;
  const cdpCalls = [];
  const sockets = new Set();

  function wrapRemote(val, returnByValue) {
    if (returnByValue) {
      return { result: { value: val } };
    }
    if (val && (typeof val === "object" || typeof val === "function")) {
      const objectId = `obj-${nextObjId++}`;
      remoteObjects.set(objectId, val);
      return { result: { type: "object", objectId } };
    }
    return { result: { value: val } };
  }

  const server = http.createServer((req, res) => {
    const port = server.address().port;
    if (req.url === "/json/list") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify([
          {
            id: "PAGE1",
            type: "page",
            url: "https://higgsfield.ai/ai/video?model=intone",
            webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/page/PAGE1`,
          },
        ]),
      );
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/browser/B1` }));
  });

  server.on("upgrade", (req, socket, head) => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
    const accept = crypto.createHash("sha1").update(req.headers["sec-websocket-key"] + WS_GUID).digest("base64");
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    const parser = new WsStreamParser(({ opcode, payload }) => {
      if (opcode !== 0x1) return;
      const msg = JSON.parse(payload.toString("utf8"));
      cdpCalls.push(msg);

      let result = {};
      let error = null;

      try {
        if (msg.method === "Runtime.evaluate") {
          const expr = msg.params?.expression || "";
          const val = vm.runInContext(expr, dom.ctx);
          result = wrapRemote(val, Boolean(msg.params?.returnByValue));
        } else if (msg.method === "Runtime.callFunctionOn") {
          const obj = remoteObjects.get(msg.params?.objectId);
          const fn = vm.runInContext(`(${msg.params.functionDeclaration})`, dom.ctx);
          const val = fn.apply(obj, []);
          result = wrapRemote(val, Boolean(msg.params?.returnByValue));
        } else if (msg.method === "Runtime.releaseObject") {
          remoteObjects.delete(msg.params?.objectId);
        } else if (msg.method === "DOM.setFileInputFiles") {
          const files = (msg.params?.files || []).map((p) => {
            const bytes = fs.readFileSync(p, "utf8");
            return new dom.MockFile([bytes], path.basename(p));
          });
          if (msg.params?.objectId) {
            const target = remoteObjects.get(msg.params.objectId);
            if (!target) throw new Error("Unknown objectId");
            if (rejectDetachedSetFiles && !target.isConnected) {
              throw new Error("Node is not connected to document");
            }
            target.files = files;
            target.dispatchEvent(new dom.MockEvent("input", { bubbles: true, composed: true }));
            target.dispatchEvent(new dom.MockEvent("change", { bubbles: true, composed: false }));
          } else if (typeof msg.params?.backendNodeId === "number") {
            // Backend node upload handled natively by Chrome
          } else {
            throw new Error("Missing objectId or backendNodeId");
          }
        }
      } catch (err) {
        error = { code: -32000, message: err instanceof Error ? err.message : String(err) };
      }

      const reply = error ? { id: msg.id, error } : { id: msg.id, result };
      socket.write(encodeWsFrame(JSON.stringify(reply), 0x1, false));
    });
    socket.on("data", (c) => parser.push(c));
    if (head && head.length > 0) parser.push(head);
  });

  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return {
    port: server.address().port,
    dom,
    cdpCalls,
    emitBrowserEvent(eventObj) {
      const frame = encodeWsFrame(JSON.stringify(eventObj), 0x1, false);
      for (const s of sockets) {
        if (!s.destroyed) s.write(frame);
      }
    },
    async close() {
      for (const s of sockets) s.destroy();
      server.closeAllConnections?.();
      await new Promise((r) => server.close(r));
    },
  };
}

function startTestMcpClient(proxyOptions) {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const replies = [];
  const waiters = new Map();
  let buf = "";

  stdout.setEncoding("utf8");
  stdout.on("data", (chunk) => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (!line) continue;
      const obj = JSON.parse(line);
      replies.push(obj);
      const w = waiters.get(obj.id);
      if (w) {
        waiters.delete(obj.id);
        w(obj);
      }
    }
  });

  const child = startMcpProxy({
    ...proxyOptions,
    stdin,
    stdout,
    stderr,
  });

  const rpc = (id, method, params) =>
    new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error(`RPC timeout for ${id}`)), 4000);
      waiters.set(id, (msg) => {
        clearTimeout(t);
        resolve(msg);
      });
      stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });

  return {
    child,
    stdin,
    replies,
    rpc,
    stop() {
      stdin.end();
      child.kill("SIGTERM");
    },
  };
}

function postJson(port, urlPath, body) {
  return new Promise((resolve, reject) => {
    const payload = Buffer.from(JSON.stringify(body), "utf8");
    const req = http.request(
      {
        host: "127.0.0.1",
        port,
        path: urlPath,
        method: "POST",
        headers: { "content-type": "application/json", "content-length": String(payload.length) },
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          resolve({
            statusCode: res.statusCode,
            body: JSON.parse(Buffer.concat(chunks).toString("utf8")),
          });
        });
      },
    );
    req.on("error", reject);
    req.end(payload);
  });
}

test("end-to-end: standard flow preserved, showOpenFilePicker + detached + Shadow DOM + timeout fallback succeed", async () => {
  const { root, filesDir, clip, voice, avatar } = makeTempFilesEnv();
  const mockChrome = await createUploadMockChrome({ withShowOpenFilePicker: true, rejectDetachedSetFiles: true });
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    filesDir,
    glideDelayMs: 0,
  });

  // Fake Playwright MCP whose behavior is controlled per request id via a small script
  const fakePw = path.join(root, "fake-pw.mjs");
  fs.writeFileSync(
    fakePw,
    `
import readline from "node:readline";
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (msg.method !== "tools/call") return;
  if (msg.id === 1) {
    // Standard Playwright file chooser succeeds
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0",
      id: msg.id,
      result: { content: [{ type: "text", text: "pw-standard:" + JSON.stringify(msg.params.arguments.paths) }] }
    }) + "\\n");
    return;
  }
  if (msg.id === 4) {
    // Simulate Playwright hanging past timeout, then answering late
    setTimeout(() => {
      process.stdout.write(JSON.stringify({
        jsonrpc: "2.0",
        id: msg.id,
        result: { isError: true, content: [{ type: "text", text: "late-pw-timeout" }] }
      }) + "\\n");
    }, 260);
    return;
  }
  // All other IDs simulate Playwright failing with "No file chooser visible"
  process.stdout.write(JSON.stringify({
    jsonrpc: "2.0",
    id: msg.id,
    result: { isError: true, content: [{ type: "text", text: "Error: No file chooser visible" }] }
  }) + "\\n");
});
`,
  );

  const client = startTestMcpClient({
    command: process.execPath,
    args: [fakePw],
    filesDir,
    controlPort: visual.controlPort,
    fileUploadTimeoutMs: 120,
  });

  try {
    // 1. Standard Playwright flow still works untouched
    const std = await client.rpc(1, "tools/call", {
      name: "browser_file_upload",
      arguments: { paths: ["/files/clip.mp4"] },
    });
    assert.equal(std.result.isError, undefined);
    assert.equal(std.result.content[0].text, `pw-standard:${JSON.stringify([fs.realpathSync(clip)])}`);

    // 2. window.showOpenFilePicker() flow (like react-dropzone / Higgsfield Intone)
    const pickerPromise = mockChrome.dom.win.showOpenFilePicker({ multiple: false });
    const fsRes = await client.rpc(2, "tools/call", {
      name: "browser_file_upload",
      arguments: { paths: ["/files/clip.mp4"] },
    });
    assert.equal(fsRes.result.isError, undefined);
    assert.match(fsRes.result.content[0].text, /Uploaded 1 file \(clip\.mp4\) via showOpenFilePicker/);
    const handles = await pickerPromise;
    assert.equal(handles.length, 1);
    assert.equal((await handles[0].getFile()).name, "clip.mp4");

    // 3. Detached dynamic <input type="file"> (even when Chrome rejects DOM.setFileInputFiles on detached nodes,
    //    staging + DataTransfer fallback populates it and fires input/change!)
    const detached = mockChrome.dom.doc.createElement("input");
    detached.type = "file";
    const detachedEvents = [];
    detached.addEventListener("input", () => detachedEvents.push("input"));
    detached.onchange = (e) => detachedEvents.push(`change:${e.target.files.map((f) => f.name).join(",")}`);
    detached.click();

    const detRes = await client.rpc(3, "tools/call", {
      name: "browser_file_upload",
      arguments: { paths: ["voice.mp3"] },
    });
    assert.equal(detRes.result.isError, undefined);
    assert.match(detRes.result.content[0].text, /Uploaded 1 file \(voice\.mp3\) via detached-input/);
    assert.deepEqual(detachedEvents, ["input", "change:voice.mp3"]);

    // 4. Playwright MCP HANG / TIMEOUT triggers fallback AND swallows late duplicate reply!
    const shadowHost = mockChrome.dom.doc.createElement("div");
    const shadowRoot = shadowHost.attachShadow({ mode: "open" });
    const shadowInput = mockChrome.dom.doc.createElement("input");
    shadowInput.type = "file";
    shadowInput.accept = "image/*";
    const shadowChanges = [];
    shadowInput.onchange = (e) => shadowChanges.push(e.target.files.map((f) => f.name));
    shadowRoot.appendChild(shadowInput);
    mockChrome.dom.bodyEl.appendChild(shadowHost);

    const timeoutRes = await client.rpc(4, "tools/call", {
      name: "browser_file_upload",
      arguments: { paths: ["/files/avatar.png"] },
    });
    assert.equal(timeoutRes.result.isError, undefined);
    assert.match(timeoutRes.result.content[0].text, /Uploaded 1 file \(avatar\.png\) via shadow-dom-scan/);
    assert.deepEqual(shadowChanges, [["avatar.png"]]);

    // Wait past fakePw's 260ms late reply and assert NO duplicate reply for id=4 was emitted
    await new Promise((r) => setTimeout(r, 250));
    const repliesFor4 = client.replies.filter((r) => r.id === 4);
    assert.equal(repliesFor4.length, 1, "late Playwright reply after timeout fallback must be swallowed");

    // 5. Cancel flow (paths omitted) rejects pending showOpenFilePicker with AbortError
    const cancelOutcome = mockChrome.dom.win
      .showOpenFilePicker({})
      .then(() => ({ resolved: true }), (err) => ({ aborted: true, name: err?.name }));
    const cancelRes = await client.rpc(5, "tools/call", {
      name: "browser_file_upload",
      arguments: {},
    });
    assert.equal(cancelRes.result.isError, undefined);
    assert.match(cancelRes.result.content[0].text, /Cancelled the pending file picker/);
    assert.deepEqual(await cancelOutcome, { aborted: true, name: "AbortError" });
  } finally {
    client.stop();
    await visual.close();
    await mockChrome.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("end-to-end: intercepted CDP Page.fileChooserOpened backendNodeId fallback works", async () => {
  const { root, filesDir, clip } = makeTempFilesEnv();
  const mockChrome = await createUploadMockChrome({ withShowOpenFilePicker: false });
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    filesDir,
    glideDelayMs: 0,
  });

  // Connect a CDP client through visual proxy so visual proxy observes Target.attachedToTarget + Page.fileChooserOpened
  const cdpClient = await new Promise((resolve, reject) => {
    const key = crypto.randomBytes(16).toString("base64");
    const sock = http.request({
      host: "127.0.0.1",
      port: visual.cdpPort,
      path: "/devtools/browser/B1",
      headers: {
        Connection: "Upgrade",
        Upgrade: "websocket",
        "Sec-WebSocket-Key": key,
        "Sec-WebSocket-Version": "13",
      },
    });
    sock.on("upgrade", (_res, socket) => resolve(socket));
    sock.on("error", reject);
    sock.end();
  });

  try {
    // Emit Target.attachedToTarget + Page.fileChooserOpened from Chrome
    mockChrome.emitBrowserEvent({
      method: "Target.attachedToTarget",
      params: { sessionId: "S1", targetInfo: { targetId: "PAGE1", type: "page", url: "https://higgsfield.ai/ai/video?model=intone" } },
    });
    await new Promise((r) => setTimeout(r, 30));
    mockChrome.emitBrowserEvent({
      sessionId: "S1",
      method: "Page.fileChooserOpened",
      params: { frameId: "F1", mode: "selectSingle", backendNodeId: 777 },
    });
    await new Promise((r) => setTimeout(r, 30));

    // Call /file-upload when page has no pending picker or tracked input -> uses backendNodeId 777!
    const res = await postJson(visual.controlPort, "/file-upload", {
      paths: ["/files/clip.mp4"],
    });
    assert.equal(res.statusCode, 200);
    assert.equal(res.body.ok, true);
    assert.equal(res.body.method, "cdp-file-chooser");

    const setCall = mockChrome.cdpCalls.find(
      (c) => c.method === "DOM.setFileInputFiles" && c.params?.backendNodeId === 777,
    );
    assert.ok(setCall, "expected DOM.setFileInputFiles with intercepted backendNodeId 777");
    assert.deepEqual(setCall.params.files, [fs.realpathSync(clip)]);
  } finally {
    cdpClient.destroy();
    await visual.close();
    await mockChrome.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("security: path validation rejects traversal, symlinks, directories, null bytes, and out-of-box paths in both mcp-proxy and cdp-visual", async () => {
  const { root, filesDir, secretDir } = makeTempFilesEnv();
  const mockChrome = await createUploadMockChrome();
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    filesDir,
    glideDelayMs: 0,
  });

  try {
    const badInputs = [
      ["/etc/passwd"],
      ["/profile/Default/Login Data"],
      [path.join(secretDir, "Login Data")],
      ["../profile/Login Data"],
      ["/files/../profile/Login Data"],
      ["escape.db"],
      ["/files/escape.db"],
      ["subdir"],
      ["/files/subdir"],
      ["/files"],
      ["/files/"],
      ["clip.mp4\0.txt"],
      [""],
      ["   "],
      ["missing.mp4"],
      "not-an-array",
    ];

    for (const bad of badInputs) {
      const check = resolveBoxFilePaths(filesDir, bad);
      assert.equal(check.ok, false, `resolveBoxFilePaths must reject ${JSON.stringify(bad)}`);

      const httpRes = await postJson(visual.controlPort, "/file-upload", { paths: bad });
      assert.equal(httpRes.statusCode, 400, `/file-upload must return 400 for ${JSON.stringify(bad)}`);
      assert.equal(httpRes.body.ok, false);
    }

    const anySetFiles = mockChrome.cdpCalls.filter((c) => c.method === "DOM.setFileInputFiles");
    assert.equal(anySetFiles.length, 0, "DOM.setFileInputFiles must NEVER be called for invalid paths");
  } finally {
    await visual.close();
    await mockChrome.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("formatFileUploadFallbackResult and Dockerfile wiring are valid", () => {
  assert.deepEqual(
    formatFileUploadFallbackResult({ ok: true, method: "showOpenFilePicker", fileCount: 2, fileNames: ["a.png", "b.mp3"] }),
    { isError: false, text: "Uploaded 2 files (a.png, b.mp3) via showOpenFilePicker." },
  );
  assert.deepEqual(
    formatFileUploadFallbackResult({ ok: true, cancelled: true, hadPendingPicker: true }),
    { isError: false, text: "Cancelled the pending file picker dialog." },
  );
  assert.equal(formatFileUploadFallbackResult({ ok: false, error: "none" }).isError, true);

  const dockerfile = fs.readFileSync(path.join(BOX_DIR, "Dockerfile"), "utf8");
  assert.match(dockerfile, /COPY\s+[^\n]*file-upload\.mjs[^\n]*\/opt\/swarmhub\//);
});

// ---------------------------------------------------------------------------
// 3. Review-29 regression tests
// ---------------------------------------------------------------------------

test("clicking an arbitrary non-dropzone button returns no_upload_target instead of false-positive dropzone success", async () => {
  const { root, filesDir } = makeTempFilesEnv();
  const mockChrome = await createUploadMockChrome({ withShowOpenFilePicker: false });
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    filesDir,
    glideDelayMs: 0,
  });

  try {
    const btn = mockChrome.dom.doc.createElement("button");
    btn.className = "primary-submit-btn";
    mockChrome.dom.bodyEl.appendChild(btn);
    btn.dispatchEvent(new mockChrome.dom.MockEvent("click", { bubbles: true, composed: true }));

    assert.equal(mockChrome.dom.win.__swarmhubUpload.inspect().hasDropzoneCandidate, false);

    const res = await postJson(visual.controlPort, "/file-upload", {
      paths: ["/files/clip.mp4"],
    });
    assert.equal(res.statusCode, 200);
    assert.equal(res.body.ok, false);
    assert.equal(res.body.reason, "no_upload_target");
  } finally {
    await visual.close();
    await mockChrome.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("multi-slot uploads: change/unrelated-click clears trackedInput and DOM.setFileInputFiles clears lastFileChooser", async () => {
  // Part A: trackedInput cleared on change and on unrelated click
  const { win, doc, bodyEl, MockEvent } = createDomSandbox({ withShowOpenFilePicker: false });
  const slot1Input = doc.createElement("input");
  slot1Input.type = "file";
  const slot2Btn = doc.createElement("button");
  bodyEl.appendChild(slot1Input);
  bodyEl.appendChild(slot2Btn);

  slot1Input.click();
  assert.equal(win.__swarmhubUpload.inspect().hasTrackedInput, true);
  slot1Input.dispatchEvent(new MockEvent("change", { bubbles: true }));
  assert.equal(win.__swarmhubUpload.inspect().hasTrackedInput, false);

  slot1Input.click();
  assert.equal(win.__swarmhubUpload.inspect().hasTrackedInput, true);
  slot2Btn.dispatchEvent(new MockEvent("click", { bubbles: true }));
  assert.equal(win.__swarmhubUpload.inspect().hasTrackedInput, false);

  // Part B: CDP DOM.setFileInputFiles by objectId clears state.lastFileChooser
  const { root, filesDir, clip } = makeTempFilesEnv();
  const mockChrome = await createUploadMockChrome({ withShowOpenFilePicker: false });
  const visual = await startVisualProxy({
    upstreamPort: mockChrome.port,
    listenPort: 0,
    controlPort: 0,
    filesDir,
    glideDelayMs: 0,
  });

  const cdpClient = await new Promise((resolve, reject) => {
    const key = crypto.randomBytes(16).toString("base64");
    const sock = http.request({
      host: "127.0.0.1",
      port: visual.cdpPort,
      path: "/devtools/browser/B1",
      headers: {
        Connection: "Upgrade",
        Upgrade: "websocket",
        "Sec-WebSocket-Key": key,
        "Sec-WebSocket-Version": "13",
      },
    });
    sock.on("upgrade", (_res, socket) => resolve(socket));
    sock.on("error", reject);
    sock.end();
  });

  try {
    mockChrome.emitBrowserEvent({
      method: "Target.attachedToTarget",
      params: { sessionId: "S1", targetInfo: { targetId: "PAGE1", type: "page", url: "https://example.com" } },
    });
    await new Promise((r) => setTimeout(r, 30));
    mockChrome.emitBrowserEvent({
      sessionId: "S1",
      method: "Page.fileChooserOpened",
      params: { frameId: "F1", mode: "selectSingle", backendNodeId: 777 },
    });
    await new Promise((r) => setTimeout(r, 30));

    // Standard slot-1 upload uses DOM.setFileInputFiles with objectId (not backendNodeId)
    const slot1 = mockChrome.dom.doc.createElement("input");
    slot1.type = "file";
    mockChrome.dom.bodyEl.appendChild(slot1);
    const evalObj = await new Promise((resolve) => {
      const parser = new WsStreamParser(({ opcode, payload }) => {
        if (opcode === 0x1) {
          const m = JSON.parse(payload.toString("utf8"));
          if (m.id === 101) resolve(m.result?.result?.objectId);
        }
      });
      cdpClient.on("data", (d) => parser.push(d));
      cdpClient.write(
        encodeWsFrame(
          JSON.stringify({
            id: 101,
            sessionId: "S1",
            method: "Runtime.evaluate",
            params: { expression: "document.querySelectorAll('input')[0]", returnByValue: false },
          }),
          0x1,
          true,
        ),
      );
    });

    await new Promise((resolve) => {
      const parser = new WsStreamParser(({ opcode, payload }) => {
        if (opcode === 0x1) {
          const m = JSON.parse(payload.toString("utf8"));
          if (m.id === 102) resolve();
        }
      });
      cdpClient.on("data", (d) => parser.push(d));
      cdpClient.write(
        encodeWsFrame(
          JSON.stringify({
            id: 102,
            sessionId: "S1",
            method: "DOM.setFileInputFiles",
            params: { objectId: evalObj, files: [clip] },
          }),
          0x1,
          true,
        ),
      );
    });

    // Remove slot1 so fallback has no DOM input; stale backendNodeId 777 must NOT be reused
    mockChrome.dom.bodyEl.children = [];
    const res = await postJson(visual.controlPort, "/file-upload", { paths: ["/files/voice.mp3"] });
    assert.equal(res.statusCode, 200);
    assert.equal(res.body.ok, false);
    assert.equal(res.body.reason, "no_upload_target");
  } finally {
    cdpClient.destroy();
    await visual.close();
    await mockChrome.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("same-origin iframe input is aggregated in inspect() and receives top-frame staging files", () => {
  const parent = createDomSandbox();
  const child = createDomSandbox();
  parent.win.top = parent.win;
  child.win.top = parent.win;
  child.doc.defaultView = child.win;

  const iframe = parent.doc.createElement("iframe");
  iframe.contentWindow = child.win;
  parent.bodyEl.appendChild(iframe);

  const throwingIframe = parent.doc.createElement("iframe");
  throwingIframe.contentWindow = {
    __swarmhubUpload: {
      inspect() { throw new Error("cross-origin / detached"); },
      getTrackedInput() { throw new Error("cross-origin / detached"); },
    },
  };
  parent.bodyEl.appendChild(throwingIframe);

  const childInput = child.doc.createElement("input");
  childInput.type = "file";
  childInput.ownerDocument = child.doc;
  child.bodyEl.appendChild(childInput);

  const events = [];
  childInput.addEventListener("input", () => events.push("input"));
  childInput.addEventListener("change", () => events.push("change"));

  childInput.click();
  const info = parent.win.__swarmhubUpload.inspect();
  assert.equal(info.hasTrackedInput, true);
  assert.equal(info.trackedInputSource, "click");
  assert.equal(parent.win.__swarmhubUpload.getTrackedInput(), childInput);

  const staging = parent.win.__swarmhubUpload.prepareStagingInput();
  staging.files = [new parent.MockFile(["img"], "avatar.png", { type: "image/png" })];

  // Simulate Runtime.callFunctionOn executing in child frame's context while files are staged in top frame
  const transferred = child.win.__swarmhubUpload.transferStagingToInput(childInput);
  assert.equal(transferred.ok, true);
  assert.deepEqual(Array.from(transferred.fileNames), ["avatar.png"]);
  assert.equal(childInput.files.length, 1);
  assert.equal(childInput.files[0].name, "avatar.png");
  assert.deepEqual(events, ["input", "change"]);
});

test("concatenated overlay and upload bootstrap scripts parse and execute without ASI TypeError", () => {
  const dom = createDomSandbox();
  const noSemicolonPrev = "(() => { window.__prevLoaded = true; })()";
  const combinedNoSemi = `${noSemicolonPrev}\n${buildUploadInterceptorScript()}`;
  vm.runInContext(combinedNoSemi, dom.ctx);
  assert.equal(dom.win.__prevLoaded, true);
  assert.ok(dom.win.__swarmhubUpload);

  const dom2 = createDomSandbox();
  const combinedOverlay = `${buildOverlayBootstrapScript({})};\n${buildUploadInterceptorScript()}`;
  vm.runInContext(combinedOverlay, dom2.ctx);
  assert.ok(dom2.win.__swarmhubUpload);
});

test("populateInputObject exception in Strategy 2/4 falls through to subsequent strategies", async () => {
  const { root, filesDir } = makeTempFilesEnv();
  try {
    // Strategy 2 throws -> falls through to Strategy 3 (cdp-file-chooser)
    const calls = [];
    const client1 = {
      async send(method, params) {
        calls.push({ method, params });
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.inspect()") {
          return { result: { value: { hasTrackedInput: true, trackedInputConnected: true } } };
        }
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.getTrackedInput()") {
          return { result: { type: "object", objectId: "stale-tracked-1" } };
        }
        if (method === "Runtime.callFunctionOn" && params.objectId === "stale-tracked-1") {
          throw new Error("Execution context was destroyed");
        }
        if (method === "DOM.setFileInputFiles" && params.objectId === "stale-tracked-1") {
          throw new Error("Execution context was destroyed");
        }
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.prepareStagingInput()") {
          throw new Error("Execution context was destroyed");
        }
        return { result: { value: null } };
      },
    };
    const res1 = await executeCdpFileUpload(client1, { id: "PAGE1" }, {
      filesDir,
      paths: ["/files/clip.mp4"],
      lastFileChooser: { backendNodeId: 888, ts: Date.now(), targetId: "PAGE1" },
    });
    assert.equal(res1.ok, true);
    assert.equal(res1.method, "cdp-file-chooser");
    assert.ok(
      calls.some((c) => c.method === "Runtime.releaseObject" && c.params?.objectId === "stale-tracked-1"),
      "stale objectId must be released in finally",
    );

    // Strategy 4 throws -> falls through to Strategy 5 (dropzone)
    const client2 = {
      async send(method, params) {
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.inspect()") {
          return { result: { value: { hasTrackedInput: false, hasDropzoneCandidate: true } } };
        }
        if (method === "Runtime.evaluate" && params.expression.startsWith("window.__swarmhubUpload.selectBestFileInput")) {
          return { result: { value: { found: true, inShadowDom: false } } };
        }
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.getSelectedInput()") {
          return { result: { type: "object", objectId: "stale-scan-2" } };
        }
        if (method === "DOM.setFileInputFiles" && params.objectId === "stale-scan-2") {
          throw new Error("Node detached mid-upload");
        }
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.prepareStagingInput()") {
          return { result: { type: "object", objectId: "staging-obj" } };
        }
        if (method === "Runtime.callFunctionOn" && params.objectId === "stale-scan-2") {
          if (params.functionDeclaration.includes("transferStagingToInput")) {
            throw new Error("Execution context was destroyed");
          }
        }
        if (method === "Runtime.evaluate" && params.expression === "window.__swarmhubUpload.dropFromStaging()") {
          return { result: { value: { ok: true, fileCount: 1, fileNames: ["clip.mp4"] } } };
        }
        return { result: { value: null } };
      },
    };
    const res2 = await executeCdpFileUpload(client2, { id: "PAGE1" }, {
      filesDir,
      paths: ["/files/clip.mp4"],
    });
    assert.equal(res2.ok, true);
    assert.equal(res2.method, "dropzone");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("reused JSON-RPC request IDs in mcp-proxy clear swallowedFileUploadIds and cancel prior timers", async () => {
  const { root, filesDir } = makeTempFilesEnv();
  let mockChrome = null;
  let visual = null;
  let mcp = null;

  try {
    mockChrome = await createUploadMockChrome({ withShowOpenFilePicker: false });
    visual = await startVisualProxy({
      upstreamPort: mockChrome.port,
      listenPort: 0,
      controlPort: 0,
      filesDir,
      glideDelayMs: 0,
    });

    const fakePw = path.join(root, "fake-pw-reused-id.mjs");
    fs.writeFileSync(
      fakePw,
      `
import readline from "node:readline";
let callCount = 0;
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (msg.method === "tools/call" && msg.params?.name === "browser_file_upload") {
    callCount += 1;
    if (callCount === 1) {
      // First call hangs past 40ms timeout -> id 99 gets added to swallowedFileUploadIds
      return;
    }
    // Second call with reused id 99 succeeds quickly before timeout
    setTimeout(() => {
      process.stdout.write(JSON.stringify({
        jsonrpc: "2.0",
        id: msg.id,
        result: { content: [{ type: "text", text: "ok-reused-id" }] },
      }) + "\\n");
    }, 10);
  }
});
`,
    );

    mcp = startTestMcpClient({
      command: process.execPath,
      args: [fakePw],
      filesDir,
      controlPort: visual.controlPort,
      fileUploadTimeoutMs: 40,
    });

    // 1. First request with id 99 times out and triggers fallback (which returns error since no target)
    const firstReply = await mcp.rpc(99, "tools/call", {
      name: "browser_file_upload",
      arguments: { paths: ["/files/clip.mp4"] },
    });
    assert.equal(firstReply.id, 99);
    assert.equal(firstReply.result?.isError, true);

    // 2. Reused id 99 must NOT be swallowed by the earlier timeout
    const secondReply = await mcp.rpc(99, "tools/call", {
      name: "browser_file_upload",
      arguments: { paths: ["/files/clip.mp4"] },
    });
    assert.equal(secondReply.id, 99);
    assert.equal(secondReply.result?.isError, undefined);
    assert.equal(secondReply.result?.content?.[0]?.text, "ok-reused-id");
  } finally {
    mcp?.stop();
    await visual?.close();
    await mockChrome?.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
});
