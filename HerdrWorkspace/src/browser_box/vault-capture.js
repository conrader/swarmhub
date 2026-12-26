// Runs in the page through CDP for `browser_vault_capture`; its answer goes to the server only, never to a bot.
// `(<this file>)(<JSON args>)`; every answer is plain data and no error text of the page is passed on.
(args) => {
  const KEY = Symbol.for('swarmhub.vault.capture');
  const LONGEST = 4096;
  const MOST = 2000;
  const PRESSABLE = 'button,a,summary,[role="button"],[role="menuitem"],input[type="submit"],input[type="button"]';
  try {
    // The page, its open shadow roots and its same-origin frames.
    const roots = [];
    const collect = (root) => {
      roots.push(root);
      for (const el of root.querySelectorAll('*')) {
        if (el.shadowRoot) collect(el.shadowRoot);
        if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {
          let inner = null;
          try { inner = el.contentDocument; } catch {}
          if (inner && inner.documentElement) collect(inner);
        }
      }
    };
    collect(document);
    const every = (selector) => roots.flatMap((root) => Array.from(root.querySelectorAll(selector)));
    const visible = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const view = el.ownerDocument.defaultView || window;
      for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement || (cur.getRootNode() || {}).host) {
        const style = view.getComputedStyle(cur);
        if (cur.hidden || !style || style.display === 'none' || style.visibility === 'hidden'
          || parseFloat(style.opacity || '1') === 0) return false;
      }
      const box = el.getBoundingClientRect();
      return box.width > 2 && box.height > 2;
    };
    const isField = (el) => el.tagName === 'TEXTAREA'
      || (el.tagName === 'INPUT' && !/^(hidden|checkbox|radio|button|submit|reset|image|file|range|color)$/i.test(el.type || ''));
    const read = (el) => String(isField(el) ? el.value || '' : el.textContent || '').trim();
    // Every visible run of text without a space, at each level of nesting: a key split over spans then gives
    // two different texts, which the server refuses instead of keeping half a key.
    const tokens = () => {
      const found = new Set();
      for (const el of every('*')) {
        if (/^(HTML|HEAD|BODY|SCRIPT|STYLE|NOSCRIPT|TEMPLATE|OPTION|IFRAME|FRAME)$/.test(el.tagName)) continue;
        if (!isField(el) && (!el.childNodes.length || el.querySelector(PRESSABLE + ',input,textarea,select'))) continue;
        const text = read(el);
        if (text.length < 8 || text.length > LONGEST || /\s/.test(text) || found.has(text) || !visible(el)) continue;
        found.add(text);
        if (found.size > MOST) return null;
      }
      return Array.from(found);
    };
    const find = (wanted, press) => {
      let hits = [];
      try { hits = every(wanted); } catch {}
      if (!hits.length) {
        hits = every('[id],[name]').filter((el) => el.id === wanted || el.getAttribute('name') === wanted);
      }
      hits = hits.filter(visible);
      if (!hits.length && press) {
        const plain = (text) => String(text || '').replace(/\s+/g, ' ').trim().toLowerCase();
        hits = every(PRESSABLE).filter((el) => visible(el)
          && [el.getAttribute('aria-label'), el.tagName === 'INPUT' ? el.value : el.innerText].some((text) => plain(text) === plain(wanted)));
      }
      return Array.from(new Set(hits));
    };
    const here = { ok: true, https: location.protocol === 'https:', host: String(location.host || '') };

    if (args.op === 'look') {
      return { ...here, visible: document.visibilityState === 'visible', focused: document.hasFocus() };
    }
    if (args.op === 'shows') {
      const texts = roots.map((root) => root.body ? root.body.innerText : Array.from(root.children || []).map((el) => el.innerText || '').join('\n'));
      const tight = texts.map((text) => String(text || '').replace(/\s+/g, ''));
      const fields = every('input,textarea').filter(visible).map((el) => String(el.value || ''));
      return { ...here, shows: args.values.some((value) => tight.some((t) => t.includes(value)) || fields.some((t) => t.includes(value))) };
    }
    if (args.op === 'arm') {
      const before = tokens();
      if (!before) return { ok: false, reason: 'too_much' };
      const buttons = find(args.press, true);
      if (buttons.length !== 1) return { ok: false, reason: buttons.length ? 'press_many' : 'press_none' };
      if (buttons[0].disabled || buttons[0].getAttribute('aria-disabled') === 'true') return { ok: false, reason: 'press_disabled' };
      // What the press copies is kept here and does not reach the clipboard.
      const state = { copied: [], undo: [], button: buttons[0] };
      const keep = (text) => { if (state.copied.length < 16) state.copied.push(String(text || '').slice(0, LONGEST + 1)); };
      const patch = (owner, name, make) => {
        if (!owner || typeof owner[name] !== 'function') return;
        const own = Object.getOwnPropertyDescriptor(owner, name);
        try {
          Object.defineProperty(owner, name, { configurable: true, writable: true, value: make() });
          state.undo.push(() => { delete owner[name]; if (own) Object.defineProperty(owner, name, own); });
        } catch {}
      };
      for (const doc of roots.filter((root) => root.nodeType === 9)) {
        const view = doc.defaultView;
        const clipboard = view && view.navigator.clipboard;
        patch(clipboard, 'writeText', () => async (text) => keep(text));
        patch(clipboard, 'write', () => async (items) => {
          for (const item of items || []) {
            try { keep(await (await item.getType('text/plain')).text()); } catch {}
          }
        });
        patch(doc, 'execCommand', () => function (command) {
          if (String(command).toLowerCase() !== 'copy') return Document.prototype.execCommand.apply(doc, arguments);
          let set = '';
          const event = new ClipboardEvent('copy', { bubbles: true, cancelable: true, clipboardData: new DataTransfer() });
          const active = doc.activeElement;
          (active || doc).dispatchEvent(event);
          if (event.clipboardData) set = event.clipboardData.getData('text/plain');
          if (!set && active && isField(active)) set = String(active.value || '').slice(active.selectionStart ?? 0, active.selectionEnd ?? LONGEST);
          keep(set || String(view.getSelection() || ''));
          return true;
        });
      }
      window[KEY] = state;
      return { ...here, before };
    }
    const state = window[KEY];
    if (args.op === 'press') {
      if (!state || !state.button.isConnected) return { ok: false, reason: 'press_none' };
      state.button.click();
      return here;
    }
    if (args.op === 'poll') {
      const seen = { ...here, copied: state ? state.copied.slice() : [], fresh: [], target: null };
      if (args.target) {
        const hits = find(args.target, false);
        const text = hits.length === 1 ? read(hits[0]) : '';
        seen.target = { count: hits.length, text: text.slice(0, LONGEST + 1), pieces: [] };
        if (hits.length === 1 && !isField(hits[0]) && hits[0].children.length) {
          const walk = hits[0].ownerDocument.createTreeWalker(hits[0], 4);
          while (walk.nextNode() && seen.target.pieces.length < 64) seen.target.pieces.push(String(walk.currentNode.data).trim().slice(0, LONGEST));
        }
      }
      if (args.search) {
        const known = new Set(args.before);
        const now = tokens();
        if (!now) return { ok: false, reason: 'too_much' };
        seen.fresh = now.filter((text) => !known.has(text));
      }
      return seen;
    }
    if (args.op === 'end') {
      if (state) { for (const undo of state.undo) { try { undo(); } catch {} } delete window[KEY]; }
      return here;
    }
    return { ok: false, reason: 'page' };
  } catch {
    return { ok: false, reason: 'page' };
  }
}
