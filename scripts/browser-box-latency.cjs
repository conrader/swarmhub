// Run from the repository root with Playwright available. Optional argument is a baseline git revision.
// No server or network. A synthetic RFB peer echoes pixel damage after 10ms.
// Measures the visible canvas blit, not the compositor, SSH, Xvnc or ticket acquisition.
const { chromium } = require("playwright");
const { execFileSync } = require("node:child_process");
const { readFileSync } = require("node:fs");
const assert = require("node:assert/strict");

async function sample(browser, revision) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const asset = name => {
    const path = "Resources/BrowserBox/" + name;
    return revision ? execFileSync("git", ["show", revision + ":" + path], {encoding:"utf8"}) : readFileSync(path, "utf8");
  };
  const script = 'window.swarmRFB=(async()=>{' +
    asset("novnc.js").split("\nexport {")[0] + '\nwindow.RFB=RFB;})();';
  const body = asset('viewer.html').replace('<script>', () => '<script>' + script + '</script><script>');
  await page.route('**/*', route => route.fulfill({contentType:'text/html', body}));
  await page.goto("http://fixture.invalid/");
  const result = await page.evaluate(async () => {
    await window.swarmRFB;
    let socket, pending, start, sent, packets = 0;
    const samples = {};
    let firstReady = false;
    const screen = document.querySelector("#screen");
    window.WebSocket = class {
      constructor() { socket = this; }
      binaryType = ""; protocol = ""; readyState = "connecting";
      onerror = null; onmessage = null; onopen = null;
      close() { this.readyState = "closed"; this.onclose({code:1000}); }
      receive(bytes) { this.onmessage({data: new Uint8Array(bytes).buffer}); }
      send(bytes) {
        if (![4,5].includes(bytes[0])) return;
        packets++;
        if (!pending || sent !== null) return;
        sent = performance.now();
        setTimeout(() => this.damage(), 10);
      }
      damage(full = false) {
        const [width, height] = full ? [1280,800] : [256,128];
        const bytes = new Uint8Array(16 + width * height * 4);
        bytes.set([0,0,0,1, 0,0,0,0,width >> 8,width & 255,height >> 8,height & 255,0,0,0,0]);
        bytes.fill(packets % 254 + 1, 16);
        this.receive(bytes);
      }
    };
    const draw = CanvasRenderingContext2D.prototype.drawImage;
    CanvasRenderingContext2D.prototype.drawImage = function(...args) {
      draw.apply(this, args);
      if (pending && this.canvas === screen.firstElementChild.querySelector("canvas") && (args[3] === 256 || args[3] === 1280 && firstReady)) {
        firstReady = false;
        const done = pending;
        pending = null;
        done();
      }
    };
    function open(control) {
      swarmBox.connect("/desktop/session/" + "A".repeat(43), control);
      socket.readyState = "open";
      socket.onopen();
      socket.receive(new TextEncoder().encode("RFB 003.008\n"));
      socket.receive([1,1]);
      socket.receive([0,0,0,0]);
      socket.receive([5,0,3,32,32,24,0,1,0,255,0,255,0,255,16,8,0,0,0,0,0,0,0,0]);
      return screen.firstElementChild.querySelector("canvas");
    }
    function measure(kind, action) {
      return new Promise((resolve, reject) => {
        const timeout = setTimeout(() => reject(Error(kind + " timed out")), 1500);
        sent = null;
        pending = () => {
          clearTimeout(timeout);
          (samples[kind] ??= []).push(performance.now() - start);
          if (sent !== null) (samples[kind + "Send"] ??= []).push(sent - start);
          resolve();
        };
        start = performance.now();
        action();
      });
    }
    const load = setInterval(() => {
      const until = performance.now() + 4;
      while (performance.now() < until) { /* fixed main-thread load */ }
    }, 16);
    let canvas;
    const mouse = (type, buttons, x = 50) => canvas.dispatchEvent(new MouseEvent(type,
      {bubbles:true, cancelable:true, buttons, clientX:x, clientY:60}));
    for (let i = 0; i < 24; i++) {
      await measure("first", () => {
        firstReady = false;
        canvas = open(true);
        setTimeout(() => { firstReady = true; socket.damage(true); }, 10);
      });
      for (let j = 0; j < 3; j++) {
        const before = packets;
        await measure("click", () => { mouse("mousedown",1); mouse("mouseup",0); });
        if (packets !== before + 2) throw Error("stationary click");
        await measure("scroll", () => canvas.dispatchEvent(new WheelEvent("wheel", {deltaY:120, bubbles:true})));
        await measure("typing", () => {
          for (const type of ["keydown","keyup"]) canvas.dispatchEvent(new KeyboardEvent(type,
            {key:"a", code:"KeyA", bubbles:true, cancelable:true}));
        });
        mouse("mousedown",1);
        mouse("mousemove",1,65);
        await measure("drag", () => mouse("mousemove",1,85));
        mouse("mouseup",0,85);
      }
      swarmBox.pause(true);
      swarmBox.pause(false);
      canvas = open(false);
      const before = packets;
      mouse("mousedown",1); mouse("mouseup",0);
      if (packets !== before) throw Error("watcher forwarded input");
    }
    const inputCount = packets;
    canvas = open(true);
    swarmBox.pasteAndTrigger("fixture", 35);
    swarmBox.pause(true);
    mouse("mousedown",1); mouse("mouseup",0);
    const hidden = packets - inputCount;
    swarmBox.pause(false);
    await new Promise(resolve => setTimeout(resolve, 65));
    const delayed = packets - hidden - inputCount;
    swarmBox.pasteAndTrigger("fixture", 35);
    canvas = open(false);
    canvas = open(true);
    await new Promise(resolve => setTimeout(resolve, 65));
    const replay = packets - delayed - hidden - inputCount;
    clearInterval(load);
    swarmBox.disconnect();
    return {samples, packets:inputCount, stale:{hidden, delayed, replay}};
  });
  console.log(revision || "worktree", "stale packets", result.stale);
  if (!revision) assert.deepEqual(result.stale, {hidden:0, delayed:0, replay:0});
  await page.close();
  assert.equal(result.samples.click.length, 72);
  for (const [kind, times] of Object.entries(result.samples)) {
    times.sort((a,b) => a-b);
    const quantile = p => times[Math.ceil(times.length*p)-1].toFixed(1);
    console.log(revision || "worktree", kind, times.length, "p50", quantile(.5), "p95", quantile(.95));
  }
  return result.packets;
}
(async () => {
  const browser = await chromium.launch({executablePath:process.env.CHROME});
  try {
    const before = process.argv[2] && await sample(browser, process.argv[2]);
    const after = await sample(browser);
    if (before) assert.equal(after, before);
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
