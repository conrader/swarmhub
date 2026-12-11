(() => {
  const launchButton = document.getElementById("desktop-open");
  if (!launchButton) return;
  const dialog = document.createElement("dialog");
  dialog.id = "desktop-dialog";
  dialog.setAttribute("aria-labelledby", "desktop-title");
  dialog.innerHTML = `<div class="details-header"><h2 id="desktop-title">Agent desktop</h2><button type="button" id="desktop-close">Detach</button></div>
    <p id="desktop-status" role="status"></p>
    <div id="desktop-screen" aria-label="Agent desktop screen"></div>
    <div class="dialog-actions"><button type="button" id="desktop-watch" hidden>Return to watching</button><button type="button" id="desktop-control" disabled>Take over desktop</button></div>`;
  document.body.append(dialog);
  const get = (id) => document.getElementById(id);
  const screen = get("desktop-screen");
  const status = get("desktop-status");
  const watch = get("desktop-watch");
  const control = get("desktop-control");
  if (!document.getElementById("desktop-ripple-style")) {
    const style = document.createElement("style");
    style.id = "desktop-ripple-style";
    style.textContent = `.desktop-click-ripple{position:fixed;top:0;left:0;width:14px;height:14px;margin:-7px 0 0 -7px;border-radius:9999px;border:2px solid #38bdf8;background:rgba(56,189,248,.22);pointer-events:none;z-index:99999;animation:desktop-ripple 420ms cubic-bezier(.16,1,.3,1) forwards}.desktop-click-ripple.right{border-color:#f59e0b;background:rgba(245,158,11,.22)}@keyframes desktop-ripple{0%{transform:translate3d(var(--x),var(--y),0) scale(.55);opacity:.95}100%{transform:translate3d(var(--x),var(--y),0) scale(3.1);opacity:0}}`;
    document.head.append(style);
  }
  screen.addEventListener("pointerdown", (e) => {
    if (!stream || stream.viewOnly) return;
    const ring = document.createElement("span");
    ring.className = e.button === 2 ? "desktop-click-ripple right" : "desktop-click-ripple";
    ring.style.setProperty("--x", `${e.clientX}px`);
    ring.style.setProperty("--y", `${e.clientY}px`);
    dialog.append(ring);
    setTimeout(() => ring.remove(), 460);
  }, { passive: true });
  let current = null;
  let previous = "";
  let checked = 0;
  let checking = false;
  let stream = null;
  let paintedFrame = null;
  let sequence = 0;
  let reconnectOnReturn = false;
  // The bot whose browser box the button opens, when the active agent is a bot with its box on.
  let boxBot = null;
  const teaching = window.desktopTeaching?.create(dialog,screen,detach);

  function desktopKey() {
    const agent = active();
    return app.authorized && app.online && agent && (agent.bot || live(agent)) ? `${app.core}:${idOf(agent)}` : "";
  }

  // A bot's browser box outlives its agent; the agent's own desktop goes when the agent stops.
  function targetMatches(target) {
    return Boolean(target && app.token === target.token && desktopKey() === `${target.core}:${target.id}`
      && (target.bot || live(active())));
  }

  async function render() {
    window.workspaceSkills?.renderDemonstration?.();
    if (dialog.open && current && !targetMatches(current)) detach();
    const key = desktopKey();
    if (key !== previous) {
      previous = key;
      checked = 0;
      boxBot = null;
      launchButton.hidden = true;
    }
    if (!key || checking || (Date.now() - checked < 4000)) return;
    checking = true;
    checked = Date.now();
    const agent = active();
    try {
      let bot = null;
      if (agent.bot) {
        // A box status that cannot be read leaves the agent's own desktop.
        const box = await api(`/api/browser-boxes/${encodeURIComponent(agent.bot)}`).catch(() => null);
        if (box && box.state !== "off") bot = agent.bot;
      }
      const available = Boolean(bot) || (live(agent) && (await api(`/api/desktops/${idOf(agent)}`)).available);
      if (key === desktopKey()) {
        boxBot = bot;
        launchButton.hidden = !available;
      }
    } catch {
      if (key === desktopKey()) launchButton.hidden = true;
    } finally { checking = false; }
  }

  function disconnect() {
    ++sequence;
    reconnectOnReturn = false;
    teaching?.bind();
    const previousStream = stream;
    stream = null;
    previousStream?.disconnect();
    clearScreen();
  }

  function clearScreen() {
    paintedFrame = null;
    screen.replaceChildren();
  }

  function detach() {
    disconnect();
    current = null;
    if (dialog.open) dialog.close();
  }

  async function connect(takeover = false) {
    const previousFrame = paintedFrame;
    disconnect();
    if (!current || !dialog.open) return;
    if (previousFrame) {
      previousFrame.classList.add("desktop-previous-frame");
      screen.append(previousFrame);
      paintedFrame = previousFrame;
    }
    const attempt = sequence;
    const target = current;
    control.disabled = watch.disabled = true;
    status.textContent = takeover ? "Requesting desktop control…" : "Opening a read-only desktop view…";
    const attached = () => attempt === sequence && dialog.open && targetMatches(target);
    try {
      const [{default:RFB}, {path}] = await Promise.all([
        import("/vendor/novnc.js"),
        target.bot ? api(`/api/browser-boxes/${encodeURIComponent(target.bot)}`, {control:takeover})
          : api(`/api/desktops/${target.id}`, {core:target.core,control:takeover}),
      ]);
      if (!attached()) return;
      if (typeof path !== "string" || !/^\/desktop\/session\/[A-Za-z0-9_-]{43}$/.test(path)) throw new Error("The desktop link was invalid.");
      const url = new URL(path,location.origin);
      url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
      const rfb = stream = new RFB(screen,url.href,{shared:true});
      // Keep the local pointer visible, including when noVNC copies it to the drag overlay.
      const useLocalCursor = () => { rfb._canvas.style.cursor = "default"; };
      rfb._cursor.clear = rfb._cursor.change = useLocalCursor;
      useLocalCursor();
      const display = rfb._display;
      const flip = display.flip.bind(display);
      display.flip = (fromQueue) => {
        const {left, top, right, bottom} = display._damageBounds;
        const paints = (fromQueue || !display.pending()) && right > left && bottom > top;
        flip(fromQueue);
        if (paints && attached() && stream === rfb && rfb._rfbConnectionState === "connected") {
          previousFrame?.remove();
          paintedFrame = rfb._canvas;
        }
      };
      rfb.viewOnly = !takeover;
      rfb.scaleViewport = true;
      rfb.resizeSession = false;
      rfb.focusOnClick = takeover;
      rfb.qualityLevel = 5;
      rfb.compressionLevel = 1;
      rfb.setUpdatesPaused(document.hidden);
      rfb.addEventListener("connect", () => {
        if (!attached() || stream !== rfb) return;
        rfb.refit();
        control.hidden = takeover;
        control.disabled = takeover;
        watch.hidden = !takeover;
        watch.disabled = false;
        status.textContent = takeover ? "You have control. Click the desktop to use its keyboard and pointer."
          : "Watching the desktop. Take over when you need to use the keyboard or pointer.";
        if (takeover) teaching?.bind(rfb._canvas,
          () => attached() && stream === rfb && !rfb.viewOnly, () => targetMatches(target));
      });
      rfb.addEventListener("disconnect", () => {
        if (!attached() || stream !== rfb) return;
        stream = null;
        clearScreen();
        teaching?.bind();
        reconnectOnReturn = document.hidden && !takeover;
        control.hidden = true;
        watch.hidden = watch.disabled = false;
        watch.textContent = "Reconnect as viewer";
        status.textContent = "The desktop connection ended.";
      });
    } catch (error) {
      if (!attached()) return;
      disconnect();
      control.hidden = true;
      watch.hidden = watch.disabled = false;
      watch.textContent = "Reconnect as viewer";
      status.textContent = error.message;
    }
  }

  launchButton.addEventListener("click", () => {
    const agent = active();
    if (!desktopKey() || dialog.open) return;
    current = {core:app.core,id:idOf(agent),token:app.token,bot:boxBot};
    get("desktop-title").textContent = `${agent.name || "Agent"} desktop`;
    control.hidden = false;
    watch.hidden = true;
    watch.textContent = "Return to watching";
    dialog.showModal();
    void connect();
  });
  control.addEventListener("click", () => void connect(true));
  watch.addEventListener("click", () => {
    watch.textContent = "Return to watching";
    void connect();
  });
  get("desktop-close").addEventListener("click", detach);
  dialog.addEventListener("close", () => {
    if (!dialog.open && current) detach();
  });
  document.addEventListener("visibilitychange", () => {
    if (!dialog.open || !targetMatches(current)) return;
    if (stream) {
      stream.setUpdatesPaused(document.hidden);
    } else if (!document.hidden && reconnectOnReturn) {
      watch.textContent = "Return to watching";
      void connect();
    }
  });
  window.addEventListener("pageshow", (event) => {
    if (event.persisted && dialog.open && targetMatches(current)) stream?.refresh();
  });
  window.swarmDesktop = {render};
})();
