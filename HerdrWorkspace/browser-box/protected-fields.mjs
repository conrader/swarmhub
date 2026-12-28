// Keeps the values of password, one-time-code and payment-card fields out of tool results.
//
// Two layers:
//   1. Playwright reads field values for its snapshots in its own isolated world of each frame. The CDP
//      proxy (cdp-visual.mjs) sees each of those worlds before Playwright can use it and installs
//      `PROTECT_SCRIPT` there first, so a snapshot reads `MASK` instead of the value. This holds in every
//      frame, cross-origin ones included, and has no gap between reading and checking. Pages never see it.
//   2. Everything else a tool can answer with (an evaluation, a request body, a console line, a saved file)
//      is checked by value: the same script reports each protected value it meets, `ProtectedValues` keeps
//      them in memory only, and `redact` takes them out of the text.
// Encoded by a determined caller (reversed, split, char codes), a value can still pass layer 2.

import fs from "node:fs";
import path from "node:path";

export const MASK = "••••";
export const UTILITY_WORLD = "__playwright_utility_world";
export const REPORT_BINDING = "__swarmhubProtectedReport";
const MAX_VALUES = 500;
const MAX_TEXT_FILE = 32 * 1024 * 1024;

/* The body runs in the page's isolated world, never in Node: no imports, no closures. */
function protectWorld(MASK, REPORT) {
  if (globalThis.__swarmhubProtected) return true;
  const inputValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  const areaValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value");
  const raw = (el) => (el instanceof HTMLTextAreaElement ? areaValue : inputValue).get.call(el) || "";
  const isField = (el) => el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement;
  const NEVER = new Set(["checkbox", "radio", "file", "submit", "button", "image", "reset", "range", "color"]);
  const PASSWORD = new Set([
    "password", "passwd", "passphrase", "passcode", "pwd", "passwort", "kennwort", "contraseña", "contrasena",
    "hasło", "haslo", "senha", "wachtwoord", "пароль", "lösenord", "şifre",
  ]);
  const PASSWORD_CJK = /密码|密碼|パスワード|비밀번호/;
  const CARD = / (cvv2?|cvc2?|csc|cvn|card verification( \S+)?|card security( \S+)?|prüfziffer|kartenprüfnummer) /;
  // The rest of a payment card: number, expiry date and the name on it.
  const PAYMENT =
    / (card ?(number|no|num)|cc ?(number|num|no|exp|name)|nume?r karty|nr karty|kartennummer|expir\S*( date)?|exp (date|month|year)|valid (thru|until)|data ważności|termin ważności|ważna do|ablaufdatum|gültig bis|name on card|card ?holder( name)?|posiadacz\S* karty|karteninhaber\S*) /;
  const CODE =
    / (otp|totp|2fa|mfa|one time (pass)?code|one time password|onetimecode|(verification|verify|security|auth|authentication|authenticator|sms|login|2fa) code|einmalcode|bestätigungscode|kod sms) /;
  const kinds = new WeakMap(); // Every field that was ever protected stays protected.
  const recordOf = new WeakMap();
  const records = [];
  const observed = new WeakSet();

  function words(...texts) {
    const all = texts.map((t) => String(t || "").slice(0, 200)).join(" ");
    return all
      .replace(/([a-z0-9])([A-Z])/g, "$1 $2")
      .toLowerCase()
      .split(/[^\p{L}\p{N}]+/u)
      .filter(Boolean);
  }
  function splitGroup(el) {
    if (!(el instanceof HTMLInputElement) || el.maxLength !== 1) return null;
    let scope = el.parentElement;
    for (let up = 0; scope && up < 4; up += 1, scope = scope.parentElement) {
      const group = [...scope.querySelectorAll("input")].filter((i) => i.maxLength === 1 && !NEVER.has(i.type));
      if (group.length >= 4) return group.length <= 10 ? group : null;
    }
    return null;
  }
  function classify(el) {
    const type = String(el.type || "text").toLowerCase();
    if (type === "password") return "password";
    if (NEVER.has(type)) return "";
    const complete = String(el.getAttribute("autocomplete") || "").toLowerCase().split(/\s+/);
    if (complete.includes("current-password") || complete.includes("new-password")) return "password";
    if (complete.includes("one-time-code")) return "code";
    if (complete.some((token) => /^cc-(csc|number|exp|exp-month|exp-year|name|given-name|additional-name|family-name)$/.test(token))) return "card";
    const own = words(el.name, el.id, el.getAttribute("aria-label"), el.placeholder);
    if (own.some((w) => PASSWORD.has(w) || PASSWORD_CJK.test(w))) return "password";
    let label = "";
    try { label = [...(el.labels || [])].map((l) => l.textContent).join(" "); } catch {}
    const text = ` ${[...own, ...words(label)].join(" ")} `;
    if (CARD.test(text) || PAYMENT.test(text)) return "card";
    if (CODE.test(text) || splitGroup(el)) return "code";
    try {
      const drawn = getComputedStyle(el).webkitTextSecurity;
      if (drawn && drawn !== "none") return "password";
    } catch {}
    return "";
  }
  function report(record) {
    try { globalThis[REPORT]?.(JSON.stringify(record)); } catch {}
  }
  function store(owner, value, kind) {
    if (!value) return;
    let record = recordOf.get(owner);
    if (record && (record.value === value || record.value.startsWith(value))) return; // Being deleted: keep it.
    if (record && value.startsWith(record.value)) record.value = value; // Being typed: not one per letter.
    else {
      record = { id: records.length, value, kind };
      records.push(record);
      recordOf.set(owner, record);
    }
    report(record);
  }
  function remember(el, kind) {
    store(el, raw(el), kind);
    const written = el.getAttribute("value");
    if (written && written !== raw(el) && !records.some((r) => r.value === written)) {
      records.push({ id: records.length, value: written, kind });
      report(records[records.length - 1]);
    }
    const group = splitGroup(el);
    if (group) store(group[0].parentElement, group.map(raw).join(""), "code");
  }
  function kindOf(el) {
    flush();
    const root = el.getRootNode();
    if (root instanceof ShadowRoot) observe(root);
    let kind = kinds.get(el);
    if (!kind && (kind = classify(el))) kinds.set(el, kind);
    return kind || "";
  }
  function onRecords(list) {
    for (const change of list) {
      if (String(change.oldValue || "").toLowerCase() === "password" && isField(change.target)) {
        kinds.set(change.target, "password");
        remember(change.target, "password");
      }
    }
  }
  const observer = new MutationObserver(onRecords);
  const flush = () => onRecords(observer.takeRecords());
  function observe(root) {
    if (observed.has(root)) return;
    observed.add(root);
    observer.observe(root, { subtree: true, attributes: true, attributeFilter: ["type"], attributeOldValue: true });
  }
  function scan(root = document) {
    observe(root);
    for (const el of root.querySelectorAll("*")) {
      if (isField(el)) {
        const kind = kindOf(el);
        if (kind) remember(el, kind);
      }
      if (el.shadowRoot) scan(el.shadowRoot);
    }
  }
  function masked(descriptor) {
    return {
      ...descriptor,
      get() {
        const value = descriptor.get.call(this);
        if (!value) return value;
        const kind = kindOf(this);
        if (kind) {
          remember(this, kind);
          return MASK;
        }
        // A second field that shows the same password as text ("show password" by swapping two inputs).
        if (value.length >= 4 && records.some((r) => r.value === value)) return MASK;
        return value;
      },
    };
  }
  Object.defineProperty(HTMLInputElement.prototype, "value", masked(inputValue));
  Object.defineProperty(HTMLTextAreaElement.prototype, "value", masked(areaValue));

  const onEdit = (event) => {
    const el = event.composedPath()[0];
    if (isField(el)) {
      const kind = kindOf(el);
      if (kind) remember(el, kind);
    }
  };
  const later = () => { try { scan(); } catch {} };
  for (const name of ["input", "change", "focusin"]) addEventListener(name, onEdit, { capture: true, passive: true });
  for (const name of ["submit", "pagehide", "load", "DOMContentLoaded"]) {
    addEventListener(name, later, { capture: true, passive: true });
  }
  globalThis.__swarmhubProtected = {
    collect() {
      flush();
      scan();
      return records.map((r) => ({ ...r }));
    },
  };
  later();
  return true;
}

export const PROTECT_SCRIPT = `(${protectWorld.toString()})(${JSON.stringify(MASK)}, ${JSON.stringify(REPORT_BINDING)})`;
const COLLECT = "globalThis.__swarmhubProtected ? globalThis.__swarmhubProtected.collect() : null";

const escapeRegExp = (text) => text.replace(/[.*+?^${}()|[\]\\/-]/g, "\\$&");
const html = (text) =>
  text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const json = (text) => JSON.stringify(text).slice(1, -1);

/** The protected values met so far, in memory only. */
export class ProtectedValues {
  #values = new Map();

  set(key, value, kind) {
    if (typeof value !== "string" || !value || value === MASK) return;
    this.#values.delete(key);
    this.#values.set(key, { value, kind });
    if (this.#values.size > MAX_VALUES) this.#values.delete(this.#values.keys().next().value);
  }

  get size() {
    return this.#values.size;
  }

  /**
   * `data`: the text is an answer read from the page's own script (an evaluation, a request, the console).
   * Only there are short codes looked for: taking every "123" out of a snapshot would make it useless, and a
   * snapshot never read the field's value in the first place.
   */
  redact(text, { data = false } = {}) {
    if (typeof text !== "string" || !text) return text;
    const plain = new Set();
    const bounded = new Set();
    const spaced = [];
    for (const { value, kind } of this.#values.values()) {
      const long = value.length >= 6 && kind === "password";
      if (value.length < 4 && !data) continue;
      const forms = [value, json(value), json(json(value)), html(value), encodeURIComponent(value.toWellFormed())];
      forms.push(forms[4].replace(/%20/g, "+"), forms[4].replace(/%20/g, "+").replace(/!/g, "%21"));
      if (value.length >= 6) forms.push(Buffer.from(value, "utf8").toString("base64"));
      for (const form of forms) if (text.includes(form)) (long ? plain : bounded).add(form);
      if (data && kind !== "password" && value.length >= 4 && value.length <= 10) {
        spaced.push([...value].map(escapeRegExp).join("[^\\p{L}\\p{N}]{1,16}"));
      }
    }
    const longest = (set) => [...set].sort((a, b) => b.length - a.length);
    for (const form of longest(plain)) text = text.replaceAll(form, MASK);
    for (const form of longest(bounded)) {
      text = text.replace(new RegExp(`(?<![\\p{L}\\p{N}])${escapeRegExp(form)}(?![\\p{L}\\p{N}])`, "gu"), MASK);
    }
    for (const digits of spaced) {
      text = text.replace(new RegExp(`(?<![\\p{L}\\p{N}])${digits}(?![\\p{L}\\p{N}])`, "gu"), MASK);
    }
    return text;
  }
}

let guards = 0;

/** Follows Playwright's worlds on one CDP connection. `call(method, params, sessionId, timeoutMs)` asks Chrome. */
export class WorldGuard {
  #call;
  #values;
  #name = `g${++guards}`;
  #worlds = new Map();
  #parents = new Map();
  #bound = new Set();
  #dialogs = new Set();
  #used = new Map();

  constructor(call, values) {
    this.#call = call;
    this.#values = values;
  }

  #root(sid) {
    for (let up = 0; up < 20 && this.#parents.get(sid); up += 1) sid = this.#parents.get(sid);
    return sid;
  }

  /** Playwright sent a command to this session: what it answers may come from this page. */
  used(sid) {
    this.#used.set(this.#root(sid || ""), Date.now());
  }

  #learn(sid, contextId, record) {
    if (record && typeof record === "object") {
      this.#values.set(`${this.#name}/${sid}/${contextId}/${record.id}`, record.value, record.kind);
    }
  }

  /** Looks at a message from Chrome before Playwright gets it; true: it was ours, do not pass it on. */
  see(msg) {
    const sid = typeof msg?.sessionId === "string" ? msg.sessionId : "";
    const params = msg?.params || {};
    switch (msg?.method) {
      case "Target.attachedToTarget":
        if (params.sessionId && params.targetInfo?.type !== "page") this.#parents.set(params.sessionId, sid);
        return false;
      case "Target.detachedFromTarget":
        for (const [key, world] of this.#worlds) if (world.sid === params.sessionId) this.#worlds.delete(key);
        this.#parents.delete(params.sessionId);
        this.#dialogs.delete(params.sessionId);
        this.#used.delete(params.sessionId);
        return false;
      case "Page.javascriptDialogOpening":
        this.#dialogs.add(this.#root(sid));
        return false;
      case "Page.javascriptDialogClosed":
        this.#dialogs.delete(this.#root(sid));
        return false;
      case "Runtime.bindingCalled":
        if (params.name !== REPORT_BINDING) return false;
        try {
          this.#learn(sid, params.executionContextId, JSON.parse(params.payload));
        } catch {}
        return true;
      case "Runtime.executionContextCreated": {
        const context = params.context;
        if (!context || !String(context.name || "").startsWith(UTILITY_WORLD)) return false;
        const binding = `${sid}/${context.name}`;
        if (!this.#bound.has(binding)) {
          this.#bound.add(binding);
          this.#call("Runtime.addBinding", { name: REPORT_BINDING, executionContextName: context.name }, sid, 0);
        }
        // Written to Chrome before Playwright hears of the world, so it runs before anything Playwright does there.
        const ready = this.#call(
          "Runtime.evaluate",
          { contextId: context.id, expression: PROTECT_SCRIPT, returnByValue: true, silent: true },
          sid,
          0,
        ).then((answer) => answer?.result?.result?.value === true, () => false);
        this.#worlds.set(`${sid}/${context.id}`, { sid, id: context.id, ready });
        return false;
      }
      case "Runtime.executionContextDestroyed":
        this.#worlds.delete(`${sid}/${params.executionContextId}`);
        return false;
      case "Runtime.executionContextsCleared":
        for (const [key, world] of this.#worlds) if (world.sid === sid) this.#worlds.delete(key);
        return false;
      default:
        return false;
    }
  }

  /** Learns every frame's protected values. Only pages used since `since` must answer; others may be hung. */
  async collect(since = 0, timeoutMs = 8000, unusedTimeoutMs = 1000) {
    // `unmasked`: worlds where the script is not known to run, so not even a snapshot is safe.
    // `unchecked`: worlds that did not list their values in time; a snapshot is still masked there.
    const out = { unmasked: 0, unchecked: 0, dialog: false };
    await Promise.all(
      [...this.#worlds].map(async ([key, world]) => {
        const root = this.#root(world.sid);
        const matters = (this.#used.get(root) || 0) >= since;
        if (this.#dialogs.has(root)) {
          if (matters) out.dialog = true;
          return;
        }
        // A page this call did not use may be hung, and must not hold the answer up.
        const waitMs = matters ? timeoutMs : Math.min(timeoutMs, unusedTimeoutMs);
        let timer;
        const late = new Promise((resolve) => {
          timer = setTimeout(resolve, waitMs, false);
        });
        let masked = false;
        const learned = (async () => {
          masked = await world.ready;
          if (!masked) return false;
          const answer = await this.#call(
            "Runtime.evaluate",
            { contextId: world.id, expression: COLLECT, returnByValue: true, silent: true },
            world.sid,
            waitMs,
          );
          const records = answer?.result?.result?.value;
          if (!Array.isArray(records)) return false;
          for (const record of records) this.#learn(world.sid, world.id, record);
          return true;
        })().catch(() => false);
        const ok = await Promise.race([learned, late]);
        clearTimeout(timer);
        // A world that went away meanwhile (a navigation) has nothing left to read.
        if (!ok && matters && this.#worlds.has(key) && !this.#dialogs.has(root)) {
          out[masked ? "unchecked" : "unmasked"] += 1;
        }
      }),
    );
    return out;
  }
}

/** Tools whose answer comes from the page's own script or traffic, not from a snapshot. */
export const DATA_TOOLS = new Set([
  "browser_evaluate",
  "browser_network_request",
  "browser_network_requests",
  "browser_console_messages",
]);

export function heldBack(reason) {
  return `SwarmHub held back this browser result: ${reason}, so it could not be checked for password, one-time-code and card-security-code values. The action itself may have been carried out. Take a new browser_snapshot, or try again in a moment.`;
}

/** The text files a tool says it saved: the links it lists itself and the file name it was given. */
export function savedFiles(filesDir, texts, filename, since) {
  let root;
  try {
    root = fs.realpathSync(filesDir);
  } catch {
    return [];
  }
  const names = new Set(typeof filename === "string" && filename ? [filename] : []);
  for (const text of texts) {
    for (const match of String(text).matchAll(/^- (?:New console entries: )?(?:\[[^\]\n]*\]\()?([^()\n]+?\.[A-Za-z0-9]{1,5})(?:#[^)\n]*)?\)?$/gm)) {
      names.add(match[1]);
    }
  }
  const files = new Set();
  for (const name of names) {
    try {
      const real = fs.realpathSync(path.resolve(root, name));
      const stat = fs.statSync(real);
      if (real.startsWith(root + path.sep) && stat.isFile() && stat.mtimeMs >= since - 1000) files.add(real);
    } catch {}
  }
  return [...files];
}

/** Takes the values out of a saved text file; with `reason`, its content is held back instead. */
export function cleanFile(file, values, { data = false, reason = "" } = {}) {
  const size = fs.statSync(file).size;
  if (size > MAX_TEXT_FILE) return; // Larger than any answer: a download, not a tool's text.
  const bytes = fs.readFileSync(file);
  if (bytes.includes(0)) return; // Not text: a picture, a PDF, a video.
  const text = bytes.toString("utf8");
  const clean = reason ? heldBack(reason) + "\n" : values.redact(text, { data });
  if (clean !== text) fs.writeFileSync(file, clean);
}
