import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

function canvas() {
  const calls = [];
  return {
    width: 4, height: 4, style: {}, calls,
    getContext: () => ({drawImage: (...args) => calls.push(args), fillRect() {}})
  };
}

async function loadBundle(clock = {}) {
  const source = await readFile(new URL("../web/vendor/novnc.js", import.meta.url), "utf8");
  const mac = await readFile(new URL("../../Resources/BrowserBox/novnc.js", import.meta.url), "utf8");
  assert.equal(mac, source);
  const window = {addEventListener() {}};
  const document = {
    documentElement: {},
    body: {appendChild(element) { element.parentNode = {removeChild() {}}; }},
    createElement: () => ({...canvas(), appendChild() {}})
  };
  return vm.runInNewContext(`(async () => {
    ${source.replace(/export\s*\{\s*RFB as default\s*\};\s*$/, "")}
    return {Display, RFB};
  })()`, {window, document, navigator: {}, Blob, URL, EventTarget, console, CustomEvent, WebSocket, MutationObserver: class {}, setTimeout, clearTimeout, ...clock});
}

test("a failed decode behind another image drains ordered framebuffer updates", async () => {
  const {Display} = await loadBundle();
  const target = canvas();
  const display = new Display(target);
  display.resize(4, 4);
  target.calls.length = 0;
  let finishFirst, rejectSecond;
  const first = new Promise((resolve) => { finishFirst = resolve; });
  const second = new Promise((_, reject) => { rejectSecond = reject; });
  const last = {width: 1, height: 1, close() {}};
  const decodes = [first, second, Promise.resolve(last)];
  display._decodeImage = () => decodes.shift();
  const bytes = new Uint8Array([0]);
  display.imageRect(0, 0, 1, 1, "image/png", bytes);
  display.imageRect(1, 0, 1, 1, "image/png", bytes);
  display.imageRect(2, 0, 1, 1, "image/png", bytes);
  display.flip();
  assert.equal(display.pending(), true);
  rejectSecond(new Error("bad image"));
  let closed = false;
  const image = {width: 1, height: 1, close() { closed = true; }};
  finishFirst(image);
  await display.flush();
  assert.equal(closed, true);
  assert.equal(display.pending(), false);
  assert.deepEqual(display._backbuffer.calls.slice(-2).map(([source]) => source), [image, last]);
  assert.equal(target.calls.length, 1);
});

test("replacing a display releases queued images after decoding", async () => {
  const {Display} = await loadBundle();
  const display = new Display(canvas());
  let finish;
  display._decodeImage = () => new Promise((resolve) => { finish = resolve; });
  display.imageRect(0, 0, 1, 1, "image/png", new Uint8Array([0]));
  const flushed = display.flush();
  const closed = new Promise((resolve) => finish({width: 1, height: 1, close: resolve}));
  display.dispose();
  await Promise.all([flushed, closed]);
  assert.equal(display.pending(), false);
});

test("drag moves use 8 ms and pausing discards pending hover and wheel input", async () => {
  const timers = new Map();
  const {RFB} = await loadBundle({
    Date: {now: () => 108},
    setTimeout(callback, delay) { timers.set(callback, delay); return callback; },
    clearTimeout(callback) { timers.delete(callback); }
  });
  const sent = [];
  const viewer = Object.assign(Object.create(RFB.prototype), {
    _mouseLastMoveTime: 100, _mouseButtonMask: 1,
    _accumulatedWheelDeltaX: 3, _accumulatedWheelDeltaY: -4,
    _sendMouse: (...args) => sent.push(args)
  });
  viewer._handleMouseMove(5, 6);
  assert.deepEqual(sent, [[5, 6, 1]]);
  viewer._mouseButtonMask = 0;
  viewer._handleMouseMove(7, 8);
  assert.equal(timers.get(viewer._mouseMoveTimer), 17);
  viewer.setUpdatesPaused(true);
  assert.equal(timers.size, 0);
  assert.equal(viewer._mouseMoveTimer, null);
  assert.equal(viewer._accumulatedWheelDeltaX, 0);
  assert.equal(viewer._accumulatedWheelDeltaY, 0);
});

test("resume requests a full frame and ignores a delayed continuous-update acknowledgement", async () => {
  const {RFB} = await loadBundle();
  const messages = [];
  RFB.messages.enableContinuousUpdates = (_sock, ...args) => messages.push(["continuous", ...args]);
  RFB.messages.fbUpdateRequest = (_sock, ...args) => messages.push(["frame", ...args]);
  const viewer = Object.assign(Object.create(RFB.prototype), {
    _rfbConnectionState: "connected", _updatesPaused: false,
    _supportsContinuousUpdates: true, _enabledContinuousUpdates: true,
    _fbWidth: 800, _fbHeight: 600, _FBU: {rects: 0}, _sock: {rQshift8: () => 150}
  });
  const refits = [];
  viewer.refit = () => refits.push(true);
  viewer._mouseMoveTimer = setTimeout(() => assert.fail("stale pointer input after pause"), 0);
  viewer._accumulatedWheelDeltaX = 3;
  viewer._accumulatedWheelDeltaY = -2;
  viewer.setUpdatesPaused(true);
  assert.equal(viewer._mouseMoveTimer, null);
  assert.equal(viewer._accumulatedWheelDeltaX, 0);
  assert.equal(viewer._accumulatedWheelDeltaY, 0);
  viewer.setUpdatesPaused(false);
  assert.equal(viewer._normalMsg(), true);
  assert.equal(viewer._enabledContinuousUpdates, true);
  assert.deepEqual(messages, [
    ["continuous", false, 0, 0, 800, 600],
    ["continuous", true, 0, 0, 800, 600],
    ["frame", false, 0, 0, 800, 600]
  ]);
  assert.equal(refits.length, 1);

  messages.length = 0;
  viewer._supportsContinuousUpdates = viewer._enabledContinuousUpdates = false;
  viewer.setUpdatesPaused(true);
  viewer._sock.rQshift8 = () => 0;
  viewer._framebufferUpdate = () => true;
  viewer._normalMsg();
  assert.deepEqual(messages, []);
  viewer.setUpdatesPaused(false);
  assert.deepEqual(messages, [["frame", false, 0, 0, 800, 600]]);
});

test("refitting skips zero dimensions and uses the next real viewport size", async () => {
  const {RFB} = await loadBundle();
  let size = [0, 0];
  const calls = [];
  const viewer = Object.assign(Object.create(RFB.prototype), {
    _currentClientSize: () => size,
    _updateClip: () => calls.push("clip"),
    _updateScale: () => calls.push("scale"),
    _saveExpectedClientSize: () => calls.push("save")
  });
  assert.equal(viewer.refit(), false);
  assert.deepEqual(calls, []);
  size = [1024, 600];
  assert.equal(viewer.refit(), true);
  assert.deepEqual(calls, ["clip", "scale", "save"]);
});

test("the native viewer holds its last frame through negotiation and drops it on paint or disconnect", async () => {
  const page = await readFile(new URL("../../Resources/BrowserBox/viewer.html", import.meta.url), "utf8");
  const frames = [];
  const screen = {
    children: [],
    append(frame) { this.children.push(frame); },
    replaceChildren() { this.children = []; },
    addEventListener() {}
  };
  class RFB extends EventTarget {
    constructor(target) {
      super();
      this._canvas = {style: {}, classList: {add() {}}, remove() {
        target.children = target.children.filter((child) => child !== this);
      }};
      this._cursor = {};
      target.append(this._canvas);
      this._display = {pending: () => false, flip() {}};
      this._rfbConnectionState = "connecting";
      frames.push(this);
    }
    disconnect() { this.dispatchEvent(new Event("disconnect")); }
    setUpdatesPaused() {}
    refit() {}
  }
  const window = {RFB, addEventListener() {}};
  const document = {getElementById: () => screen, addEventListener() {}};
  vm.runInNewContext(page.match(/<script>([\s\S]*)<\/script>/)[1], {
    window, document, URL, location: {origin: "http://localhost", protocol: "http:"},
    setTimeout() { assert.fail("frame retention must not depend on a timer"); }
  });
  const switchMode = () => window.swarmBox.connect("/desktop/session/" + "A".repeat(43), false);
  const paint = (frame) => {
    frame._display._damageBounds = {left: 0, top: 0, right: 4, bottom: 4};
    frame._display.flip();
  };
  switchMode();
  frames[0]._rfbConnectionState = "connected";
  paint(frames[0]);

  switchMode();
  frames[1]._rfbConnectionState = "connected";
  frames[1].dispatchEvent(new Event("connect"));
  assert.ok(screen.children.includes(frames[0]._canvas));

  switchMode();
  assert.ok(screen.children.includes(frames[0]._canvas));
  assert.ok(!screen.children.includes(frames[1]._canvas));
  frames[2]._rfbConnectionState = "connected";
  paint(frames[2]);
  assert.deepEqual(screen.children, [frames[2]._canvas]);

  switchMode();
  assert.ok(screen.children.includes(frames[2]._canvas));
  frames[3].dispatchEvent(new Event("disconnect"));
  assert.deepEqual(screen.children, []);
});

test("the web viewer uses the native cursor while watching and controlling", async () => {
  const page = await readFile(new URL("../web/desktop.js", import.meta.url), "utf8");
  const elements = new Map();
  const document = {
    body: {append() {}},
    createElement: () => ({
      replaceChildren() {},
      setAttribute() {},

      callbacks: {},
      addEventListener(name, callback) { this.callbacks[name] = callback; },
      showModal() { this.open = true; }
    }),
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, this.createElement());
      return elements.get(id);
    },
    addEventListener() {}
  };
  const streams = [];
  class RFB extends EventTarget {
    constructor() {
      super();
      this._canvas = {style: {cursor: "none"}};
      this._cursor = {
        clear: () => { this._canvas.style.cursor = "none"; },
        change: () => { this._canvas.style.cursor = "url(remote.png), default"; }
      };
      this._display = {flip() {}};
      streams.push(this);
    }
    disconnect() {}
    setUpdatesPaused() {}
  }
  const window = {addEventListener() {}};
  vm.runInNewContext(page.replace('import("/vendor/novnc.js")', 'Promise.resolve({default: MockRFB})'), {
    window, document, MockRFB: RFB, URL, location: {origin: "http://localhost", protocol: "http:"},
    app: {authorized: true, online: true, token: "token", core: "core"},
    active: () => ({bot: "bot"}),
    idOf: () => "agent",
    api: async (_path, request) => request ? {path: "/desktop/session/" + "A".repeat(43)} : {state: "running"}
  });
  await window.swarmDesktop.render();
  const modes = [["desktop-open", true], ["desktop-control", false]];
  for (const [button, viewOnly] of modes) {
    document.getElementById(button).callbacks.click();
    await new Promise(setImmediate);
    const rfb = streams.at(-1);
    assert.ok(rfb, document.getElementById("desktop-status").textContent);
    assert.equal(rfb.viewOnly, viewOnly);
    assert.equal(rfb._canvas.style.cursor, "default");
    rfb._cursor.clear();
    assert.equal(rfb._canvas.style.cursor, "default");
    rfb._cursor.change();
    assert.equal(rfb._canvas.style.cursor, "default");
  }
  assert.equal(streams.length, 2);
});
