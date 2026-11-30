"use strict";

// A detached worker writes to a log file, not a terminal. The app reads the log's tail and passes it here,
// where it is drawn as a terminal draws it: the terminal's font and colours, its escape codes, scrollback,
// and following new output unless the person scrolled up to read.
(() => {
  let term;
  let fit;
  let shown = "";

  function start() {
    term = new window.Terminal({
      scrollback: 5000, fontSize: 13, fontFamily: "ui-monospace, monospace", cursorBlink: false,
      disableStdin: true, convertEol: true, screenReaderMode: true,
      theme: { background: "#111318", foreground: "#e2e4ef" },
      linkHandler: { activate() {}, allowNonHttpProtocols: false }
    });
    fit = new window.FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open(document.getElementById("log"));
    fit.fit();
    new ResizeObserver(() => fit.fit()).observe(document.getElementById("log"));
    term.write("\x1b[?25l");
  }

  // The tail is a moving window: new text either extends what is shown, or the window moved and it is redrawn.
  window.showJobLog = text => {
    if (!term) start();
    if (text === shown) return;
    const buffer = term.buffer.active;
    const following = buffer.viewportY >= buffer.baseY;
    if (shown && text.startsWith(shown)) {
      term.write(text.slice(shown.length));
    } else {
      term.reset();
      term.write("\x1b[?25l" + text);
    }
    shown = text;
    if (following) term.scrollToBottom();
  };
})();
