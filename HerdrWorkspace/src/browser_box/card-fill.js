function (call) {
  // Runs in SwarmHub's own isolated world of one frame: the page cannot see this code, its arguments or its state.
  // Only `holds` and `select` get a value, and nothing here ever returns one.
  const state = (globalThis.__swarmhubCard ||= { fields: {} });
  const digits = (text) => String(text || "").replace(/\D/g, "");
  const inputValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  const selectValue = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value");
  const usable = (el) => {
    if (!el || !el.isConnected || el.disabled || el.readOnly) return false;
    for (let at = el; at; at = at.parentElement || (at.getRootNode() instanceof ShadowRoot ? at.getRootNode().host : null)) {
      const style = getComputedStyle(at);
      if (at.hidden || at.inert || style.display === "none" || style.visibility !== "visible" || parseFloat(style.opacity) < 0.1) return false;
    }
    const box = el.getBoundingClientRect();
    return box.width > 8 && box.height > 8 && box.right + scrollX > 0 && box.bottom + scrollY > 0;
  };
  const active = () => {
    let el = document.activeElement;
    while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
    return el;
  };
  const changed = (el) => {
    el.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const at = () => state.fields[call.field]?.[call.part || 0];

  if (call.op === "focus") {
    const el = at();
    if (location.origin !== call.origin || location.protocol !== "https:" || !usable(el)) return false;
    el.scrollIntoView({ block: "center", inline: "center" });
    el.focus();
    if (active() !== el || !document.hasFocus() || !usable(el)) return false;
    el.select?.();
    return true;
  }
  if (call.op === "holds") {
    const el = at();
    if (!el) return false;
    const now = inputValue.get.call(el);
    if (call.field === "name") return now.trim().toLowerCase() === call.value.trim().toLowerCase();
    if (call.field === "exp") {
      const want = digits(call.value);
      return [want, want.slice(0, 2) + want.slice(-2), want.slice(0, 2) + "20" + want.slice(-2)].includes(digits(now));
    }
    return digits(now) === digits(call.value);
  }
  if (call.op === "select") {
    const el = at();
    if (location.origin !== call.origin || location.protocol !== "https:" || !(el instanceof HTMLSelectElement) || !usable(el)) return false;
    const want = Number(call.value);
    const year = call.field === "exp_year";
    const same = (text) => {
      const number = /^\s*(\d{1,4})\b/.exec(text)?.[1];
      return number !== undefined && (Number(number) === want || (year && Number(number) === want % 100));
    };
    const usableOptions = [...el.options].filter((option) => !option.disabled);
    const byText = usableOptions.filter((option) => same(option.textContent));
    const found = byText.length ? byText : usableOptions.filter((option) => same(option.value));
    if (found.length !== 1) return false;
    selectValue.set.call(el, found[0].value);
    changed(el);
    return el.selectedOptions[0] === found[0];
  }
  if (call.op === "clear") {
    let clean = true;
    for (const el of Object.values(state.fields).flat()) {
      if (el instanceof HTMLSelectElement) {
        el.selectedIndex = -1;
        changed(el);
      } else {
        inputValue.set.call(el, "");
        changed(el);
        clean &&= inputValue.get.call(el) === "";
      }
    }
    return clean;
  }
  if (call.op !== "look") return null;

  const answer = {
    origin: location.origin,
    secure: location.protocol === "https:" && isSecureContext && location.origin !== "null",
    shown: document.visibilityState === "visible",
    opener: Boolean(window.opener),
    fields: [],
    unclear: [],
  };
  state.fields = {};
  if (innerWidth < 20 || innerHeight < 10) return answer;
  const all = [];
  (function collect(root) {
    for (const el of root.querySelectorAll("*")) {
      if (el instanceof HTMLInputElement || el instanceof HTMLSelectElement) all.push(el);
      if (el.shadowRoot) collect(el.shadowRoot);
    }
  })(document);
  const TYPES = new Set(["text", "tel", "number", "password", "search", ""]);
  const free = all.filter((el) => (el instanceof HTMLSelectElement || TYPES.has(String(el.type).toLowerCase())) && usable(el));
  const NAMES = { number: "cc-number", exp: "cc-exp", exp_month: "cc-exp-month", exp_year: "cc-exp-year", cvc: "cc-csc", name: "cc-name" };
  // Looked up in this order; the first that fits decides, so "expiry month" is not taken for "expiry".
  const WORDS = [
    ["cvc", /\b(cvv2?|cvc2?|csc|cvn|card verification|card security|security code|kod (cvv|cvc|zabezpiecz\w*|bezpiecze\w*)|pr(ü|ue)fnummer|kartenpr(ü|ue)fnummer)\b/],
    ["exp_month", /\b(exp\w*|valid\w*|wa(ż|z)no\w*|ablauf\w*|card|cc)\b.*\b(month|mm|miesi(ą|a)c\w*|monat)\b(?!.*\b(yy|yyyy|year|rr|rrrr)\b)/],
    ["exp_year", /\b(exp\w*|valid\w*|wa(ż|z)no\w*|ablauf\w*|card|cc)\b.*\b(year|yy|yyyy|rok\w*|rr|rrrr|jahr)\b(?!.*\b(mm|month)\b)(?<!\b(mm|month)\b.*)/],
    ["exp", /\b(expir\w*|exp( date)?|valid (thru|until|through)|data wa(ż|z)no(ś|s)ci|wa(ż|z)na do|termin wa(ż|z)no(ś|s)ci|ablaufdatum|g(ü|ue)ltig bis)\b|\bmm yy(yy)?\b|\bmm rr(rr)?\b/],
    ["name", /\b(name on card|card ?holder\w*|holder name|posiadacz\w* karty|w(ł|l)a(ś|s)ciciel\w* karty|imi(ę|e) i nazwisko na karcie|karteninhaber\w*)\b/],
    ["number", /\b(card ?(number|no|num)|cc ?(number|num|no)|credit ?card|debit ?card|pan|nume?r karty|nr karty|kartennummer)\b/],
  ];
  const describe = (el) => {
    let label = "";
    try { label = [...(el.labels || [])].map((l) => l.textContent).join(" "); } catch {}
    return [el.name, el.id, el.getAttribute("aria-label"), el.placeholder, el.getAttribute("data-elements-stable-field-name"), label]
      .map((text) => String(text || "").slice(0, 200).replace(/([a-z0-9])([A-Z])/g, "$1 $2").toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ").trim())
      .filter(Boolean);
  };
  const byToken = {}, byWords = {};
  for (const el of free) {
    const tokens = String(el.getAttribute("autocomplete") || "").toLowerCase().split(/\s+/);
    const exact = Object.keys(NAMES).find((field) => tokens.includes(NAMES[field]));
    if (exact) {
      (byToken[exact] ||= []).push(el);
      continue;
    }
    const texts = describe(el);
    const hit = WORDS.find(([, pattern]) => texts.some((text) => pattern.test(text)));
    if (hit) (byWords[hit[0]] ||= []).push(el);
  }
  // A number split over inputs of up to six digits that stand together.
  const split = (list) => {
    const lengths = list.map((el) => (el instanceof HTMLInputElement ? el.maxLength : -1));
    if (list.length < 3 || list.length > 5 || lengths.some((n) => n < 3 || n > 7)) return false;
    let around = list[0].parentElement;
    for (let up = 0; around && up < 4 && !list.every((el) => around.contains(el)); up += 1) around = around.parentElement;
    return Boolean(around && list.every((el) => around.contains(el)));
  };
  for (const field of Object.keys(NAMES)) {
    let found;
    const target = call.targets?.[field];
    if (target) {
      try { found = free.filter((el) => el.id === target || el.name === target || el.matches(target)); } catch { found = free.filter((el) => el.id === target || el.name === target); }
    } else {
      found = byToken[field] || byWords[field] || [];
      // One tagged part of a split number stands for its untagged neighbours too.
      if (field === "number" && found.length === 1 && found[0].maxLength === 4) {
        const group = free.filter((el) => el instanceof HTMLInputElement && el.maxLength === 4 && el.form === found[0].form && !(byToken.cvc || byWords.cvc || []).includes(el));
        if (group.length === 4 && split(group)) found = group;
      }
    }
    if (!found.length) continue;
    if (found.length > 1 && !(field === "number" && split(found))) {
      answer.unclear.push(field);
      continue;
    }
    state.fields[field] = found;
    const el = found[0];
    const hint = `${el.placeholder || ""} ${el.getAttribute("aria-label") || ""}`.toLowerCase();
    const long = /yyyy|rrrr|jjjj|aaaa/.test(hint) || (!/yy|rr|jj|aa/.test(hint) && el.maxLength >= 0 && (field === "exp" ? el.maxLength === 6 || el.maxLength === 7 : el.maxLength === 4)) || (field === "exp_year" && el.type === "number" && Number(el.min) > 99);
    answer.fields.push({
      field,
      select: el instanceof HTMLSelectElement,
      long_year: long,
      slash: !(field === "exp" && (el.maxLength === 4 || el.maxLength === 6)),
      parts: found.map((part) => (found.length > 1 ? part.maxLength : 0)),
    });
  }
  return answer;
}
