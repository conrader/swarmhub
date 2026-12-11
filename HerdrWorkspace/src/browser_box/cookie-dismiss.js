(() => {
  "use strict";

  function protectedUrl(value) {
    if (!value) return false;
    const { hostname, pathname, searchParams } = new URL(value);
    return /(?:^|\.)(?:stripe\.com|paypal\.com|adyen\.com|klarna\.com|wise\.com|revolut\.com)$/.test(hostname)
      || hostname === "accounts.google.com"
      || (searchParams.has("client_id") && (searchParams.has("response_type") || searchParams.has("redirect_uri")))
      || /(?:^|\.)(?:bank[a-z]*|[a-z]+bank|checkout|payments?|securepay)(?:\.|$)/i.test(hostname)
      || /(?:^|\/)(?:oauth2?|authorize|sso|check[-_]?out|pay|payment(?:s|[-_]intent)?|billing|banking)(?=$|[/._-])/i.test(pathname);
  }

  function protectedContext() {
    try {
      if (protectedUrl(location.href) || protectedUrl(document.referrer)) return true;
      for (const origin of location.ancestorOrigins || []) {
        if (origin !== "null" && protectedUrl(origin)) return true;
      }
      for (let frame = window; frame !== frame.parent;) {
        frame = frame.parent;
        try {
          if (protectedUrl(frame.location.href) || protectedUrl(frame.document.referrer)) return true;
        } catch {
          // Cross-origin ancestors are covered by referrer and ancestorOrigins where available.
        }
      }
      return false;
    } catch {
      return true;
    }
  }

  // CDP may register again after reconnecting to a document.
  if (!["http:", "https:", "about:"].includes(location.protocol)
      || globalThis.swarmhubCookieDismissDocument === document || protectedContext()) return;
  globalThis.swarmhubCookieDismissDocument = document;

  // Pair CMP actions with their own UI whenever a stable container is available.
  const usercentricsAction = "[data-testid='uc-accept-all-button'], #accept-all-button";
  const providers = [
    ["#onetrust-banner-sdk, #onetrust-pc-sdk", "#onetrust-accept-btn-handler"],
    ["#CybotCookiebotDialog", "#CybotCookiebotDialogBodyLevelButtonLevelOptinAllowAll, #CybotCookiebotDialogBodyButtonAccept"],
    ["#didomi-notice, #didomi-popup", "#didomi-notice-agree-button"],
    [".qc-cmp2-container", "button.qc-cmp2-summary-buttons, button[mode='primary']"],
    ["#truste-consent-track, #truste-consent-content", "#truste-consent-button"],
    [".klaro", ".cm-btn-accept-all, .cm-btn-success"],
    [".cmplz-cookiebanner", ".cmplz-accept"],
    [".cky-consent-container, .cky-modal", "[data-cky-tag='accept-button'], .cky-btn-accept"],
    ["#BorlabsCookieBox, .BorlabsCookie", "[data-cookie-accept-all], [data-borlabs-cookie-accept-all]"],
    ["#usercentrics-root, #uc-center-container, [data-testid='uc-default-wall']", usercentricsAction],
  ];
  if (location.hostname === "consent.google.com") {
    providers.push(["main, [role='main'], form[action='/save']", "#L2AGLb, button[value='accept'], button[name='set_eom'][value='false']"]);
  }

  const dialog = "dialog, [role='dialog'], [role='alertdialog'], [aria-modal='true'], .ui-dialog, .modal";
  const surfaces = dialog + ", [role='banner'], div, section, aside, footer, header, form";
  const controls = "button, input[type='button'], input[type='submit'], [role='button'], a[href='#'], a:not([href])";
  const cookie = /\bcookies?\b|\bciasteczk|\bgalletas?\b/i;
  const headingSelector = "h1, h2, h3, h4, [role='heading'], .ui-dialog-title, .modal-title";
  const unsafe = /(?<![\p{L}\p{N}])(?:terms(?: of (?:use|service))?|terms and conditions|legal agreement|checkout|payment|banking|billing|purchase|delete|deletion|remove account|confirm(?:ation)?|regulamin\p{L}*|płatnoś\p{L}*|usu[nń]\p{L}*|zahlung\p{L}*|löschen|agb|paiement|supprimer|conditions générales|pago|compra|eliminar|términos)(?![\p{L}\p{N}])/iu;
  const cookieCopy = /\b(?:we use(?: [\w-]+){0,4} cookies|this (?:site|website) uses cookies|stosujemy pliki cookies?|używamy plików cookies?|(?:verwenden|nutzen) cookies|utilisons des cookies|utilizamos cookies|usamos cookies|utilizamos galletas)\b/i;
  const consentHeading = /^(?:consent|privacy(?: preference| preferences| settings)?|your privacy|zgoda|ustawienia prywatności|datenschutz|confidentialité|privacidad)$/i;
  const otherPurpose = /\b(?:privacy policy|polityka prywatności|datenschutzerklärung|politique de confidentialité|política de privacidad)\b/i;
  const accept = /^(?:accept(?: all(?: cookies)?| cookies)?|allow all(?: cookies)?|agree|i agree|akceptuj(?:ę)?(?: wszystkie(?: pliki cookies?)?| wszystko)?|zgadzam się|alle akzeptieren|alle cookies akzeptieren|akzeptieren|zustimmen|tout accepter|accepter(?: tout| les cookies)?|j’accepte|aceptar(?: todo| todas(?: las cookies)?| cookies)?|acepto)$/i;
  const dismiss = /^(?:ok|okay|got it|close|dismiss|×|✕|x|rozumiem|zamknij|verstanden|schließen|fermer|compris|cerrar|entendido)$/i;
  const attempted = new WeakSet();
  const watched = new WeakSet();
  let clicks = 0;
  let scanDelay = 150;
  let timer;

  function normalize(value) {
    return (value || "").replace(/\s+/g, " ").trim();
  }

  function visible(element) {
    if (!element.isConnected || !element.getClientRects().length) return false;
    for (let node = element; node; node = node.parentElement || node.getRootNode().host) {
      if (node.hidden || node.inert || node.getAttribute("aria-hidden") === "true") return false;
      const style = getComputedStyle(node);
      if (style.display === "none" || style.visibility !== "visible" || style.opacity === "0") return false;
    }
    const rect = element.getBoundingClientRect();
    return rect.bottom > 0 && rect.right > 0 && rect.top < innerHeight && rect.left < innerWidth;
  }

  function label(element) {
    return normalize(element.getAttribute("aria-label") || element.innerText || element.value || element.title);
  }

  function headings(container) {
    const labelled = (container.getAttribute?.("aria-labelledby") || "").split(/\s+/)
      .map(id => container.getRootNode().getElementById(id)?.textContent || "").join(" ");
    return normalize([
      container.getAttribute?.("aria-label"), labelled,
      ...Array.from(container.querySelectorAll(headingSelector), item => item.textContent),
    ].join(" "));
  }

  function protectedAction(action) {
    try {
      return protectedUrl(new URL(action, location.href));
    } catch {
      return true;
    }
  }

  function clickable(button) {
    const parentDialog = button.parentElement?.closest(dialog);
    return !attempted.has(button) && !(parentDialog && unsafe.test(headings(parentDialog))) && !button.matches(":disabled, [aria-disabled='true']")
      && !unsafe.test(label(button)) && visible(button);
  }

  function click(container, button) {
    attempted.add(container);
    attempted.add(button);
    const enclosingDialog = button.closest(dialog);
    if (enclosingDialog) attempted.add(enclosingDialog);
    clicks++;
    button.click();
  }

  function scan(root) {
    for (const [scope, action] of providers) {
      for (const container of root.querySelectorAll(scope)) {
        if (attempted.has(container) || !visible(container) || unsafe.test(headings(container))) continue;
        const button = Array.from(container.querySelectorAll(action)).find(item =>
          clickable(item) && (!item.matches(".qc-cmp2-summary-buttons, [mode='primary'], .cm-btn-success")
            || accept.test(label(item))));
        if (button) {
          click(container, button);
          return true;
        }
      }
    }

    // Usercentrics renders inside open shadow roots. Observe those roots separately.
    for (const host of root.querySelectorAll("#usercentrics-root, #uc-center-container, uc-banner, [data-testid='uc-default-wall']")) {
      if (attempted.has(host) || !host.shadowRoot) continue;
      const shadow = host.shadowRoot;
      observe(shadow);
      const button = Array.from(shadow.querySelectorAll(usercentricsAction)).find(clickable);
      if (button && !unsafe.test(headings(host)) && !unsafe.test(headings(shadow))) {
        click(host, button);
        return true;
      }
      if (scan(shadow)) {
        attempted.add(host);
        return true;
      }
    }

    const candidates = root.querySelectorAll(surfaces);
    for (let i = candidates.length - 1; i >= Math.max(0, candidates.length - 6000); i--) {
      const container = candidates[i];
      if (attempted.has(container) || container.closest("main, [role='main']") === container) continue;
      const name = [container.id, container.className].join(" ")
        .replace(/[_-]/g, " ").replace(/([a-z])([A-Z])/g, "$1 $2");
      const modal = container.matches(dialog);
      if (!modal && !cookie.test(name) && !cookie.test(container.textContent.slice(0, 1800))) continue;
      if (!modal && !["fixed", "sticky"].includes(getComputedStyle(container).position)) continue;
      if (!visible(container) || container.querySelector("main, [role='main'], article, iframe, input[type='password'], [autocomplete^='cc-']")) continue;
      const buttons = Array.from(container.querySelectorAll(controls));
      if (!buttons.length || buttons.length > 12 || buttons.some(button => attempted.has(button))) continue;
      const heading = headings(container);
      const body = normalize(container.innerText);
      if (body.length > 1800 || unsafe.test(heading) || unsafe.test(body) || otherPurpose.test(heading)) continue;
      // Mentions in links or controls alone do not identify the purpose of the overlay.
      const copy = buttons.reduce((text, button) => {
        const controlText = normalize(button.innerText || button.value);
        return controlText ? text.replace(controlText, "") : text;
      }, body);
      if (!cookie.test(heading) && !cookie.test(name)
          && !((!heading || consentHeading.test(heading)) && cookieCopy.test(copy))) continue;
      const enclosingDialog = container.parentElement?.closest(dialog);
      if (enclosingDialog && (unsafe.test(headings(enclosingDialog)) || unsafe.test(enclosingDialog.innerText))) continue;
      const available = buttons.filter(clickable);
      const button = available.find(item => accept.test(label(item)))
        || available.find(item => dismiss.test(label(item)) || item.matches(".ui-dialog-titlebar-close"));
      if (button) {
        click(container, button);
        return true;
      }
    }
    return false;
  }

  function run() {
    timer = undefined;
    if (protectedContext()) return;
    const start = performance.now();
    const clicked = scan(document);
    // Keep scans cheap on frequently mutating pages, including in background tabs.
    scanDelay = Math.max(150, (performance.now() - start) * 12);
    if (clicks >= 8) observer.disconnect();
    else if (clicked) schedule();
  }

  function schedule() {
    if (timer === undefined && clicks < 8) timer = setTimeout(run, scanDelay);
  }

  const observer = new MutationObserver(schedule);
  function observe(root) {
    if (watched.has(root)) return;
    watched.add(root);
    observer.observe(root, {
      subtree: true, childList: true, characterData: true, attributes: true,
      attributeFilter: ["class", "style", "hidden", "open", "inert", "aria-hidden", "aria-disabled", "disabled"],
    });
  }
  observe(document);
  document.addEventListener("DOMContentLoaded", schedule, { once: true });
  window.addEventListener("load", schedule, { once: true });
  schedule();
})();
