// Resilient Browser Box file upload helpers (shared by cdp-visual.mjs and mcp-proxy.mjs).
//
// Modern web apps (e.g. React/Next.js studios using react-dropzone, browser-fs-access, or custom
// media uploaders) frequently break Playwright MCP's standard `browser_file_upload`, which only
// works when Chrome emits `Page.fileChooserOpened` for a DOM-connected `<input type="file">`:
//   1. `window.showOpenFilePicker()` (File System Access API) is not intercepted by Chrome's
//      `Page.setInterceptFileChooserDialog` and opens a blocking native X11 file dialog.
//   2. Dynamically created detached `<input type="file">` (`document.createElement('input')`
//      clicked without appending to the DOM) or `<input type="file">` inside open/closed
//      Shadow DOM often fail to produce a usable Playwright `fileChooser` modal state.
//   3. Drag-and-drop dropzones without an `<input type="file">` never open a file chooser.
//
// Solution:
//   - Strict `/files` path boundary validation (`resolveBoxFilePaths`), enforced in both
//     `mcp-proxy.mjs` and `cdp-visual.mjs` (defense in depth).
//   - In-page bootstrap script (`buildUploadInterceptorScript`) injected into every page:
//       * Shims `window.showOpenFilePicker` (when present) to capture pending picker Promises
//         instead of opening a native X11 dialog, resolving them with `FileSystemFileHandle`-
//         compatible handles backed by real native `File` objects loaded via CDP
//         `DOM.setFileInputFiles` on an isolated closed-ShadowRoot staging `<input type="file">`
//         (zero base64 overhead, supports large video/audio files natively).
//       * Hooks `HTMLInputElement.prototype.click`, `HTMLInputElement.prototype.showPicker`, and
//         capture-phase clicks to track detached, dynamic, and Shadow DOM `<input type="file">`
//         elements without breaking standard Playwright `fileChooser` interception.
//       * Scans DOM + open Shadow DOM for `<input type="file">` (prioritizing the last clicked
//         slot and `accept` attribute matching) and supports `DataTransfer` dropzone fallback.
//   - CDP upload executor (`executeCdpFileUpload`) invoked via `POST /file-upload` whenever
//     Playwright MCP's `browser_file_upload` errors or times out.

import fs from "node:fs";
import path from "node:path";

export function resolveBoxFilePaths(filesDir, rawPaths) {
  if (rawPaths === undefined || rawPaths === null) return { ok: true, paths: rawPaths };
  if (!Array.isArray(rawPaths)) {
    return { ok: false, error: "paths must be an array of file paths inside /files." };
  }
  let realRoot;
  try {
    realRoot = fs.realpathSync(filesDir);
  } catch {
    return { ok: false, error: "Browser Box files directory is not available." };
  }
  const rootPrefix = realRoot.endsWith(path.sep) ? realRoot : realRoot + path.sep;
  const resolved = [];
  for (const raw of rawPaths) {
    if (typeof raw !== "string" || !raw.trim() || raw.includes("\0")) {
      return { ok: false, error: "Each upload path must be a non-empty file name or /files/<name> path." };
    }
    const candidate = raw.includes("/")
      ? (raw.startsWith("/files/") ? path.join(realRoot, raw.slice("/files/".length)) : path.resolve(realRoot, raw))
      : path.join(realRoot, raw);
    const rel = path.relative(realRoot, candidate);
    if (!rel || rel === "." || rel === ".." || rel.startsWith(".." + path.sep) || path.isAbsolute(rel)) {
      return {
        ok: false,
        error: "Files for upload must be inside /files. Use browser_list_files to see available files.",
      };
    }
    let stat;
    try {
      stat = fs.lstatSync(candidate);
    } catch {
      return {
        ok: false,
        error: `File not found in /files: ${raw}. Use browser_list_files to see available files.`,
      };
    }
    if (stat.isSymbolicLink() || !stat.isFile()) {
      return {
        ok: false,
        error: "Only regular files inside /files can be uploaded.",
      };
    }
    let realTarget;
    try {
      realTarget = fs.realpathSync(candidate);
    } catch {
      return { ok: false, error: `Could not access file in /files: ${raw}.` };
    }
    if (!realTarget.startsWith(rootPrefix)) {
      return {
        ok: false,
        error: "Files for upload must be inside /files. Use browser_list_files to see available files.",
      };
    }
    resolved.push(realTarget);
  }
  return { ok: true, paths: resolved };
}

export function buildUploadInterceptorScript() {
  return `;(() => {
    if (window.__swarmhubUpload) return;

    const INTERNAL_STAGING = Symbol("swarmhub-upload-staging");
    const STALE_MS = 120000;
    const EXT_MIME = {
      png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif",
      webp: "image/webp", svg: "image/svg+xml", bmp: "image/bmp", avif: "image/avif",
      heic: "image/heic", ico: "image/x-icon",
      mp4: "video/mp4", webm: "video/webm", mov: "video/quicktime", mkv: "video/x-matroska",
      avi: "video/x-msvideo", m4v: "video/x-m4v",
      mp3: "audio/mpeg", wav: "audio/wav", m4a: "audio/mp4", ogg: "audio/ogg",
      flac: "audio/flac", aac: "audio/aac", opus: "audio/opus", weba: "audio/webm",
      pdf: "application/pdf", csv: "text/csv", txt: "text/plain", json: "application/json",
      xml: "application/xml", md: "text/markdown", zip: "application/zip",
    };

    let stagingHost = null;
    let stagingInput = null;
    let pendingPicker = null;
    let trackedInput = null;
    let trackedInputAt = 0;
    let trackedInputSource = "";
    let selectedInput = null;
    let lastClickTarget = null;
    let lastClickAt = 0;

    function isShadowRootNode(node) {
      if (!node) return false;
      if (typeof ShadowRoot !== "undefined" && node instanceof ShadowRoot) return true;
      return Boolean(node.host && node.nodeType === 11);
    }

    function isInShadowDom(node) {
      try {
        const root = node && typeof node.getRootNode === "function" ? node.getRootNode() : null;
        return isShadowRootNode(root);
      } catch {
        return false;
      }
    }

    function isFileInput(node) {
      if (!node || node[INTERNAL_STAGING]) return false;
      return (node.tagName || "").toUpperCase() === "INPUT" && (node.type || "").toLowerCase() === "file";
    }

    function recordFileInput(el, source) {
      if (!isFileInput(el)) return;
      trackedInput = el;
      trackedInputAt = Date.now();
      trackedInputSource = source || "unknown";
    }

    function clearLocalTrackedInput() {
      trackedInput = null;
      trackedInputAt = 0;
      trackedInputSource = "";
    }

    function isClickRelatedToInput(primary, path, input) {
      if (!input) return false;
      if (Array.isArray(path) && path.includes(input)) return true;
      if (Array.isArray(path)) {
        for (const node of path) {
          if (!node || node.nodeType !== 1) continue;
          if ((node.tagName || "").toUpperCase() === "LABEL") {
            if (node.control === input) return true;
            const htmlFor = node.getAttribute && node.getAttribute("for");
            if (htmlFor && input.id && htmlFor === input.id) return true;
          }
        }
      }
      if (
        primary &&
        primary !== document.body &&
        primary !== document.documentElement &&
        typeof primary.contains === "function"
      ) {
        try {
          if (primary.contains(input)) return true;
        } catch {}
      }
      return false;
    }

    function isTrackedInputValid(now = Date.now()) {
      if (!trackedInput || now - trackedInputAt >= STALE_MS) return false;
      if (
        lastClickAt > trackedInputAt &&
        lastClickTarget &&
        !isClickRelatedToInput(lastClickTarget, [lastClickTarget], trackedInput)
      ) {
        clearLocalTrackedInput();
        return false;
      }
      return true;
    }

    function makeAbortError() {
      if (typeof DOMException === "function") {
        return new DOMException("The user aborted a request.", "AbortError");
      }
      const err = new Error("The user aborted a request.");
      err.name = "AbortError";
      return err;
    }

    function makeNotAllowedError() {
      if (typeof DOMException === "function") {
        return new DOMException("Read-only file handle", "NotAllowedError");
      }
      const err = new Error("Read-only file handle");
      err.name = "NotAllowedError";
      return err;
    }

    function makeFileHandle(file) {
      const proto =
        typeof window.FileSystemFileHandle === "function" && window.FileSystemFileHandle.prototype
          ? window.FileSystemFileHandle.prototype
          : Object.prototype;
      const handle = Object.create(proto);
      Object.defineProperties(handle, {
        kind: { value: "file", enumerable: true, configurable: true },
        name: { value: file.name, enumerable: true, configurable: true },
        getFile: {
          value: () => Promise.resolve(file),
          enumerable: true,
          configurable: true,
        },
        isSameEntry: {
          value: (other) => Promise.resolve(other === handle),
          enumerable: true,
          configurable: true,
        },
        queryPermission: {
          value: () => Promise.resolve("granted"),
          enumerable: true,
          configurable: true,
        },
        requestPermission: {
          value: () => Promise.resolve("granted"),
          enumerable: true,
          configurable: true,
        },
        createWritable: {
          value: () => Promise.reject(makeNotAllowedError()),
          enumerable: true,
          configurable: true,
        },
      });
      return handle;
    }

    function ensureStagingInput() {
      if (!stagingInput) {
        stagingInput = document.createElement("input");
        stagingInput.type = "file";
        stagingInput.multiple = true;
        stagingInput.tabIndex = -1;
        stagingInput.setAttribute("aria-hidden", "true");
        stagingInput[INTERNAL_STAGING] = true;
        if (typeof stagingInput.addEventListener === "function") {
          stagingInput.addEventListener("input", (e) => e.stopPropagation());
          stagingInput.addEventListener("change", (e) => e.stopPropagation());
        }
      }
      const parent = document.documentElement || document.body;
      if (parent && (!stagingHost || !stagingHost.isConnected)) {
        try {
          stagingHost = document.createElement("div");
          stagingHost.setAttribute("data-swarmhub-upload-staging", "1");
          stagingHost.setAttribute("aria-hidden", "true");
          stagingHost.setAttribute("role", "presentation");
          try { stagingHost.inert = true; } catch {}
          stagingHost.style.cssText = "display:none;pointer-events:none;position:fixed;width:0;height:0;overflow:hidden;";
          if (typeof stagingHost.attachShadow === "function") {
            const shadow = stagingHost.attachShadow({ mode: "closed" });
            shadow.appendChild(stagingInput);
            parent.appendChild(stagingHost);
          }
        } catch {
          // Keep stagingInput detached if closed ShadowRoot is unavailable.
        }
      }
      try { stagingInput.value = ""; } catch {}
      return stagingInput;
    }

    function accessibleChildUploads() {
      const out = [];
      try {
        const frames = document.querySelectorAll ? document.querySelectorAll("iframe") : [];
        for (const frame of frames) {
          try {
            const cw = frame.contentWindow;
            if (cw && cw.__swarmhubUpload && cw.__swarmhubUpload !== api) {
              out.push(cw.__swarmhubUpload);
            }
          } catch {
            // Cross-origin iframe: skip safely.
          }
        }
      } catch {}
      return out;
    }

    function collectFileInputs(root, out) {
      if (!root) return;
      const all = root.querySelectorAll ? root.querySelectorAll("*") : [];
      for (const el of all) {
        if (el[INTERNAL_STAGING]) continue;
        if (isFileInput(el) && !el.disabled) {
          out.push(el);
        }
        if (el.shadowRoot) {
          collectFileInputs(el.shadowRoot, out);
        }
      }
    }

    function inferMime(fileName) {
      const idx = String(fileName || "").lastIndexOf(".");
      if (idx === -1) return "";
      const ext = String(fileName).slice(idx + 1).toLowerCase();
      return EXT_MIME[ext] || "";
    }

    function acceptScore(input, fileNames) {
      const rawAccept = String(input.accept || "").trim();
      if (!rawAccept || !Array.isArray(fileNames) || fileNames.length === 0) return 0;
      const tokens = rawAccept
        .split(",")
        .map((t) => t.trim().toLowerCase())
        .filter(Boolean);
      if (tokens.length === 0) return 0;
      let score = 0;
      for (const name of fileNames) {
        const lower = String(name || "").toLowerCase();
        const mime = inferMime(lower);
        let bestForFile = -1;
        for (const tok of tokens) {
          if (tok === "*/*") {
            bestForFile = Math.max(bestForFile, 1);
          } else if (tok.startsWith(".")) {
            if (lower.endsWith(tok)) bestForFile = Math.max(bestForFile, 3);
          } else if (tok.endsWith("/*")) {
            const prefix = tok.slice(0, -1);
            if (mime && mime.startsWith(prefix)) bestForFile = Math.max(bestForFile, 2);
          } else if (mime && tok === mime) {
            bestForFile = Math.max(bestForFile, 3);
          }
        }
        score += bestForFile;
      }
      return score;
    }

    function isElementVisible(el) {
      try {
        if (!el || !el.isConnected) return false;
        const style = typeof window.getComputedStyle === "function" ? window.getComputedStyle(el) : null;
        if (style && (style.display === "none" || style.visibility === "hidden" || parseFloat(style.opacity || "1") === 0)) {
          return false;
        }
        const rect = typeof el.getBoundingClientRect === "function" ? el.getBoundingClientRect() : null;
        return Boolean(rect && rect.width > 0 && rect.height > 0);
      } catch {
        return false;
      }
    }

    function pickBestFromList(inputs, fileNames) {
      if (!inputs || inputs.length === 0) return null;
      if (inputs.length === 1) return inputs[0];
      let best = inputs[0];
      let bestRank = -Infinity;
      for (const el of inputs) {
        const rank = acceptScore(el, fileNames) * 10 + (isElementVisible(el) ? 2 : 0);
        if (rank > bestRank) {
          bestRank = rank;
          best = el;
        }
      }
      return best;
    }

    function findNearLastClick(fileNames) {
      if (!lastClickTarget || Date.now() - lastClickAt >= STALE_MS) return null;
      if (!lastClickTarget.isConnected) return null;
      if (isFileInput(lastClickTarget) && !lastClickTarget.disabled) return lastClickTarget;

      let node = lastClickTarget;
      for (let depth = 0; depth < 6 && node; depth++) {
        if (node === document.body || node === document.documentElement || node === document) break;
        const found = [];
        if (isFileInput(node) && !node.disabled) found.push(node);
        collectFileInputs(node, found);
        if (found.length > 0) {
          return pickBestFromList(found, fileNames);
        }
        node = node.parentNode || (isShadowRootNode(node) ? node.host : null);
      }
      return null;
    }

    function isDropzoneElement(el) {
      if (!el || el.nodeType !== 1 || el[INTERNAL_STAGING]) return false;
      const cls = typeof el.className === "string" ? el.className : "";
      const aria = (el.getAttribute && el.getAttribute("aria-label")) || "";
      const testid = (el.getAttribute && el.getAttribute("data-testid")) || "";
      const role = (el.getAttribute && el.getAttribute("role")) || "";
      const hasAttr = Boolean(
        el.hasAttribute &&
          (el.hasAttribute("data-dropzone") ||
            el.hasAttribute("aria-dropeffect") ||
            (el.hasAttribute("data-testid") && /drop|upload/i.test(testid))),
      );
      const hasHandler =
        typeof el.ondrop === "function" ||
        typeof el.ondragover === "function" ||
        typeof el.ondragenter === "function" ||
        Boolean(el.hasAttribute && (el.hasAttribute("ondrop") || el.hasAttribute("ondragover")));
      return Boolean(
        hasAttr ||
          hasHandler ||
          /drop-?zone/i.test(cls) ||
          /drop|upload/i.test(aria) ||
          /drop|upload/i.test(role),
      );
    }

    function findDropzoneElement() {
      if (lastClickTarget && lastClickTarget.isConnected && Date.now() - lastClickAt < STALE_MS) {
        let node = lastClickTarget;
        for (let depth = 0; depth < 6 && node; depth++) {
          if (node === document.body || node === document.documentElement || node === document) break;
          if (isDropzoneElement(node)) {
            return node;
          }
          node = node.parentNode || (isShadowRootNode(node) ? node.host : null);
        }
      }
      const candidates = [];
      function walk(root) {
        if (!root) return;
        const all = root.querySelectorAll ? root.querySelectorAll("*") : [];
        for (const el of all) {
          if (el[INTERNAL_STAGING]) continue;
          if (isDropzoneElement(el)) {
            candidates.push(el);
          }
          if (el.shadowRoot) walk(el.shadowRoot);
        }
      }
      walk(document);
      return candidates.find(isElementVisible) || candidates[0] || null;
    }

    function buildDataTransfer(files, targetWin = window) {
      const DT = targetWin && typeof targetWin.DataTransfer === "function" ? targetWin.DataTransfer : DataTransfer;
      const dt = new DT();
      for (const f of files) {
        dt.items.add(f);
      }
      return dt;
    }

    function createDragEvent(type, dataTransfer) {
      if (typeof DragEvent === "function") {
        try {
          return new DragEvent(type, { bubbles: true, cancelable: true, composed: true, dataTransfer });
        } catch {}
      }
      const ev = new Event(type, { bubbles: true, cancelable: true, composed: true });
      try {
        Object.defineProperty(ev, "dataTransfer", { value: dataTransfer, enumerable: true, configurable: true });
      } catch {
        ev.dataTransfer = dataTransfer;
      }
      return ev;
    }

    // 1. Shim window.showOpenFilePicker (only when the browser exposes it) so apps never block on
    //    Chrome's native X11 file dialog.
    if (typeof window.showOpenFilePicker === "function") {
      const shimmedPicker = function showOpenFilePicker(options) {
        if (pendingPicker) {
          const prev = pendingPicker;
          pendingPicker = null;
          try { prev.reject(makeAbortError()); } catch {}
        }
        return new Promise((resolve, reject) => {
          pendingPicker = {
            resolve,
            reject,
            multiple: Boolean(options && options.multiple),
            createdAt: Date.now(),
          };
        });
      };
      try {
        Object.defineProperty(window, "showOpenFilePicker", {
          value: shimmedPicker,
          configurable: true,
          writable: true,
        });
      } catch {
        try { window.showOpenFilePicker = shimmedPicker; } catch {}
      }
    }

    // 2. Hook HTMLInputElement.prototype.click and showPicker so detached / dynamic / Shadow DOM
    //    <input type="file"> elements are always tracked without breaking native fileChooser.
    if (typeof HTMLInputElement !== "undefined" && HTMLInputElement.prototype) {
      const origClick = HTMLInputElement.prototype.click;
      if (typeof origClick === "function") {
        HTMLInputElement.prototype.click = function swarmhubTrackedClick(...args) {
          try {
            if (isFileInput(this)) {
              recordFileInput(this, "click");
            }
          } catch {}
          return origClick.apply(this, args);
        };
      }
      const origShowPicker = HTMLInputElement.prototype.showPicker;
      if (typeof origShowPicker === "function") {
        HTMLInputElement.prototype.showPicker = function swarmhubTrackedShowPicker(...args) {
          try {
            if (isFileInput(this)) {
              recordFileInput(this, "showPicker");
            }
          } catch {}
          return origShowPicker.apply(this, args);
        };
      }
    }

    // 3. Capture-phase click listener to track <label>, direct <input type="file">, and clicked
    //    upload slots / dropzones (piercing open Shadow DOM via composedPath).
    if (typeof window.addEventListener === "function") {
      window.addEventListener(
        "click",
        (e) => {
          try {
            const path = typeof e.composedPath === "function" ? e.composedPath() : [e.target];
            const primary = path[0] || e.target;
            if (primary && primary.nodeType === 1 && !primary[INTERNAL_STAGING]) {
              lastClickTarget = primary;
              lastClickAt = Date.now();
            }
            let matchedInput = null;
            for (const node of path) {
              if (!node || node.nodeType !== 1 || node[INTERNAL_STAGING]) continue;
              if (isFileInput(node)) {
                matchedInput = { el: node, source: "dom-click" };
                break;
              }
              if ((node.tagName || "").toUpperCase() === "LABEL" && isFileInput(node.control)) {
                matchedInput = { el: node.control, source: "label-click" };
                break;
              }
            }
            if (matchedInput) {
              recordFileInput(matchedInput.el, matchedInput.source);
            } else if (trackedInput && !isClickRelatedToInput(primary, path, trackedInput)) {
              clearLocalTrackedInput();
            }
          } catch {}
        },
        true,
      );
      window.addEventListener(
        "change",
        (e) => {
          try {
            const path = typeof e.composedPath === "function" ? e.composedPath() : [e.target];
            const primary = path[0] || e.target;
            if (trackedInput && (primary === trackedInput || path.includes(trackedInput))) {
              clearLocalTrackedInput();
            }
          } catch {}
        },
        true,
      );
    }

    const api = {
      inspect() {
        const now = Date.now();
        let hasPending = Boolean(pendingPicker && now - pendingPicker.createdAt < STALE_MS);
        let trackedFresh = isTrackedInputValid(now);
        let trackedAgeMs = trackedFresh ? now - trackedInputAt : null;
        let trackedConnected = trackedFresh ? Boolean(trackedInput.isConnected) : false;
        let trackedShadow = trackedFresh ? isInShadowDom(trackedInput) : false;
        let trackedSource = trackedFresh ? trackedInputSource : "";
        let dropzoneCandidate = Boolean(findDropzoneElement());

        for (const child of accessibleChildUploads()) {
          try {
            const ci = child.inspect();
            if (!ci) continue;
            if (!hasPending && ci.hasPendingPicker) {
              hasPending = true;
            }
            if (!trackedFresh && ci.hasTrackedInput) {
              trackedFresh = true;
              trackedAgeMs = ci.trackedInputAgeMs ?? null;
              trackedConnected = Boolean(ci.trackedInputConnected);
              trackedShadow = Boolean(ci.trackedInputInShadowDom);
              trackedSource = ci.trackedInputSource || "";
            }
            if (!dropzoneCandidate && ci.hasDropzoneCandidate) {
              dropzoneCandidate = true;
            }
          } catch {}
        }

        return {
          hasPendingPicker: hasPending,
          hasTrackedInput: trackedFresh,
          trackedInputAgeMs: trackedAgeMs,
          trackedInputConnected: trackedConnected,
          trackedInputInShadowDom: trackedShadow,
          trackedInputSource: trackedSource,
          hasDropzoneCandidate: dropzoneCandidate,
        };
      },

      prepareStagingInput() {
        return ensureStagingInput();
      },

      getStagingFiles() {
        return stagingInput && stagingInput.files ? Array.from(stagingInput.files) : [];
      },

      getTrackedInput() {
        if (isTrackedInputValid()) {
          return trackedInput;
        }
        for (const child of accessibleChildUploads()) {
          try {
            const found = child.getTrackedInput();
            if (found) return found;
          } catch {}
        }
        return null;
      },

      clearTrackedInput() {
        clearLocalTrackedInput();
        for (const child of accessibleChildUploads()) {
          try { child.clearTrackedInput(); } catch {}
        }
      },

      fulfillPendingPickerWithFiles(rawFiles) {
        if (pendingPicker && Date.now() - pendingPicker.createdAt < STALE_MS) {
          const picker = pendingPicker;
          pendingPicker = null;
          const chosen = picker.multiple ? rawFiles : rawFiles.slice(0, 1);
          const handles = chosen.map(makeFileHandle);
          picker.resolve(handles);
          return {
            ok: true,
            method: "showOpenFilePicker",
            fileCount: handles.length,
            fileNames: handles.map((h) => h.name),
          };
        }
        for (const child of accessibleChildUploads()) {
          try {
            const res = child.fulfillPendingPickerWithFiles(rawFiles);
            if (res && res.ok) return res;
          } catch {}
        }
        return { ok: false, reason: "no_pending_picker" };
      },

      fulfillPendingPickerFromStaging() {
        const rawFiles = api.getStagingFiles();
        if (rawFiles.length === 0) {
          return { ok: false, reason: "staging_empty" };
        }
        return api.fulfillPendingPickerWithFiles(rawFiles);
      },

      transferStagingToInput(targetInput) {
        if (!isFileInput(targetInput)) {
          return { ok: false, reason: "not_file_input" };
        }
        let rawFiles = api.getStagingFiles();
        if (rawFiles.length === 0) {
          try {
            if (
              window.top &&
              window.top !== window &&
              window.top.__swarmhubUpload &&
              typeof window.top.__swarmhubUpload.getStagingFiles === "function"
            ) {
              rawFiles = window.top.__swarmhubUpload.getStagingFiles();
            }
          } catch {}
        }
        if (rawFiles.length === 0) {
          return { ok: false, reason: "staging_empty" };
        }
        const targetWin = (targetInput.ownerDocument && targetInput.ownerDocument.defaultView) || window;
        const chosen = targetInput.multiple ? rawFiles : rawFiles.slice(0, 1);
        const dt = buildDataTransfer(chosen, targetWin);
        targetInput.files = dt.files;
        const Ev = targetWin && typeof targetWin.Event === "function" ? targetWin.Event : Event;
        targetInput.dispatchEvent(new Ev("input", { bubbles: true, composed: true }));
        targetInput.dispatchEvent(new Ev("change", { bubbles: true, composed: true }));
        return {
          ok: true,
          fileCount: chosen.length,
          fileNames: chosen.map((f) => f.name),
        };
      },

      selectBestFileInput(fileNames) {
        selectedInput = null;
        let candidate = findNearLastClick(fileNames);
        if (!candidate) {
          const all = [];
          collectFileInputs(document, all);
          candidate = pickBestFromList(all, fileNames);
        }
        if (!candidate) {
          for (const child of accessibleChildUploads()) {
            try {
              const sub = child.selectBestFileInput(fileNames);
              if (sub && sub.found) {
                selectedInput = child.getSelectedInput();
                return sub;
              }
            } catch {}
          }
          return { found: false };
        }
        selectedInput = candidate;
        return {
          found: true,
          isConnected: Boolean(candidate.isConnected),
          inShadowDom: isInShadowDom(candidate),
        };
      },

      getSelectedInput() {
        return selectedInput;
      },

      clearSelectedInput() {
        selectedInput = null;
        for (const child of accessibleChildUploads()) {
          try { child.clearSelectedInput(); } catch {}
        }
      },

      dropFromStaging() {
        const target = findDropzoneElement();
        if (!target) {
          return { ok: false, reason: "no_dropzone" };
        }
        const rawFiles = stagingInput && stagingInput.files ? Array.from(stagingInput.files) : [];
        if (rawFiles.length === 0) {
          return { ok: false, reason: "staging_empty" };
        }
        const dt = buildDataTransfer(rawFiles);
        target.dispatchEvent(createDragEvent("dragenter", dt));
        target.dispatchEvent(createDragEvent("dragover", dt));
        target.dispatchEvent(createDragEvent("drop", dt));
        return {
          ok: true,
          method: "dropzone",
          fileCount: rawFiles.length,
          fileNames: rawFiles.map((f) => f.name),
          targetTag: target.tagName || "",
        };
      },

      cancelPendingPicker() {
        let cancelledAny = false;
        if (pendingPicker) {
          const prev = pendingPicker;
          pendingPicker = null;
          cancelledAny = true;
          try { prev.reject(makeAbortError()); } catch {}
        }
        trackedInput = null;
        trackedInputAt = 0;
        trackedInputSource = "";
        selectedInput = null;
        for (const child of accessibleChildUploads()) {
          try {
            const sub = child.cancelPendingPicker();
            if (sub && sub.hadPendingPicker) cancelledAny = true;
          } catch {}
        }
        return { ok: true, cancelled: true, hadPendingPicker: cancelledAny };
      },
    };

    Object.defineProperty(window, "__swarmhubUpload", {
      value: api,
      configurable: true,
      enumerable: false,
      writable: false,
    });
  })();`;
}

async function releaseRemoteObject(client, objectId) {
  if (!objectId) return;
  await client.send("Runtime.releaseObject", { objectId }, 2000).catch(() => {});
}

async function loadFilesIntoStaging(client, resolvedPaths) {
  const evalRes = await client.send("Runtime.evaluate", {
    expression: "window.__swarmhubUpload.prepareStagingInput()",
    returnByValue: false,
  });
  const objectId = evalRes?.result?.objectId;
  if (!objectId) {
    throw new Error("Could not prepare internal staging file input.");
  }
  try {
    await client.send("DOM.setFileInputFiles", {
      files: resolvedPaths,
      objectId,
    });
  } finally {
    await releaseRemoteObject(client, objectId);
  }
}

async function populateInputObject(client, objectId, resolvedPaths) {
  // Reset value before DOM.setFileInputFiles so re-uploading the same file always fires change.
  await client
    .send("Runtime.callFunctionOn", {
      objectId,
      functionDeclaration: "function() { try { this.value = ''; } catch {} }",
      returnByValue: true,
    })
    .catch(() => {});

  try {
    await client.send("DOM.setFileInputFiles", {
      files: resolvedPaths,
      objectId,
    });
    const verifyRes = await client
      .send("Runtime.callFunctionOn", {
        objectId,
        functionDeclaration:
          "function() { return this.files ? Array.from(this.files).map((f) => f.name) : []; }",
        returnByValue: true,
      })
      .catch(() => null);
    const verifiedNames = verifyRes?.result?.value;
    if (Array.isArray(verifiedNames) && verifiedNames.length > 0) {
      return {
        ok: true,
        fileCount: verifiedNames.length,
        fileNames: verifiedNames,
        viaDataTransfer: false,
      };
    }
  } catch {
    // Fall through to staging + DataTransfer assignment (e.g. if Chromium rejects
    // DOM.setFileInputFiles on a detached node).
  }

  await loadFilesIntoStaging(client, resolvedPaths);
  const transferRes = await client.send("Runtime.callFunctionOn", {
    objectId,
    functionDeclaration:
      "function() { var api = null; try { api = window.top && window.top.__swarmhubUpload; } catch {} if (!api) api = window.__swarmhubUpload; return api ? api.transferStagingToInput(this) : { ok: false, reason: 'no_upload_api' }; }",
    returnByValue: true,
  });
  const val = transferRes?.result?.value;
  if (val && val.ok) {
    return {
      ok: true,
      fileCount: val.fileCount,
      fileNames: val.fileNames,
      viaDataTransfer: true,
    };
  }
  return { ok: false, error: val?.reason || "Could not populate file input." };
}

export async function executeCdpFileUpload(
  client,
  target,
  {
    filesDir = process.env.SWARMHUB_FILES_DIR || "/files",
    paths,
    cancel = false,
    lastFileChooser = null,
    clearLastFileChooser = () => {},
  } = {},
) {
  const isCancel =
    Boolean(cancel) ||
    paths === undefined ||
    paths === null ||
    (Array.isArray(paths) && paths.length === 0);

  let resolvedPaths = [];
  if (!isCancel) {
    const checked = resolveBoxFilePaths(filesDir, paths);
    if (!checked.ok) {
      return { ok: false, statusCode: 400, reason: "invalid_paths", error: checked.error };
    }
    resolvedPaths = checked.paths;
  }

  // Ensure the interceptor is installed even if the tab predated proxy attachment.
  await client.send("Runtime.evaluate", {
    expression: buildUploadInterceptorScript(),
    silent: true,
  });

  if (isCancel) {
    const cancelRes = await client.send("Runtime.evaluate", {
      expression: "window.__swarmhubUpload.cancelPendingPicker()",
      returnByValue: true,
    });
    clearLastFileChooser();
    const val = cancelRes?.result?.value || {};
    return {
      ok: true,
      cancelled: true,
      method: val.hadPendingPicker ? "showOpenFilePicker" : "cancel",
      hadPendingPicker: Boolean(val.hadPendingPicker),
    };
  }

  const fileNames = resolvedPaths.map((p) => path.basename(p));
  const inspectRes = await client.send("Runtime.evaluate", {
    expression: "window.__swarmhubUpload.inspect()",
    returnByValue: true,
  });
  const info = inspectRes?.result?.value || {};

  // Strategy 1: Pending window.showOpenFilePicker() Promise
  if (info.hasPendingPicker) {
    await loadFilesIntoStaging(client, resolvedPaths);
    const fulfillRes = await client.send("Runtime.evaluate", {
      expression: "window.__swarmhubUpload.fulfillPendingPickerFromStaging()",
      returnByValue: true,
    });
    const val = fulfillRes?.result?.value;
    if (val && val.ok) {
      clearLastFileChooser();
      return {
        ok: true,
        method: "showOpenFilePicker",
        fileCount: val.fileCount,
        fileNames: val.fileNames,
      };
    }
  }

  // Strategy 2: Recently tracked <input type="file"> (detached, dynamic, or Shadow DOM)
  if (info.hasTrackedInput) {
    const trackedEval = await client.send("Runtime.evaluate", {
      expression: "window.__swarmhubUpload.getTrackedInput()",
      returnByValue: false,
    });
    const objectId = trackedEval?.result?.objectId;
    if (objectId) {
      try {
        const populated = await populateInputObject(client, objectId, resolvedPaths);
        if (populated.ok) {
          await client
            .send("Runtime.evaluate", {
              expression: "window.__swarmhubUpload.clearTrackedInput()",
              silent: true,
            })
            .catch(() => {});
          clearLastFileChooser();
          const method = !info.trackedInputConnected
            ? "detached-input"
            : info.trackedInputInShadowDom
              ? "shadow-input"
              : "tracked-input";
          return {
            ok: true,
            method,
            fileCount: populated.fileCount,
            fileNames: populated.fileNames,
          };
        }
      } catch {
        // Stale or destroyed execution context; fall through to subsequent strategies.
      } finally {
        await releaseRemoteObject(client, objectId);
      }
    }
  }

  // Strategy 3: Recent CDP Page.fileChooserOpened backendNodeId
  const chooserFresh =
    lastFileChooser &&
    typeof lastFileChooser.backendNodeId === "number" &&
    lastFileChooser.backendNodeId > 0 &&
    Date.now() - lastFileChooser.ts < 120_000 &&
    (!lastFileChooser.targetId || !target?.id || lastFileChooser.targetId === target.id);
  if (chooserFresh) {
    try {
      await client.send("DOM.setFileInputFiles", {
        files: resolvedPaths,
        backendNodeId: lastFileChooser.backendNodeId,
      });
      clearLastFileChooser();
      return {
        ok: true,
        method: "cdp-file-chooser",
        fileCount: resolvedPaths.length,
        fileNames,
      };
    } catch {
      // Stale or unreachable backendNodeId; fall through to DOM/Shadow DOM scan.
    }
  }

  // Strategy 4: Scan DOM + open Shadow DOM for the best matching <input type="file">
  const scanRes = await client.send("Runtime.evaluate", {
    expression: `window.__swarmhubUpload.selectBestFileInput(${JSON.stringify(fileNames)})`,
    returnByValue: true,
  });
  const scanMeta = scanRes?.result?.value;
  if (scanMeta && scanMeta.found) {
    const selEval = await client.send("Runtime.evaluate", {
      expression: "window.__swarmhubUpload.getSelectedInput()",
      returnByValue: false,
    });
    const objectId = selEval?.result?.objectId;
    if (objectId) {
      try {
        const populated = await populateInputObject(client, objectId, resolvedPaths);
        if (populated.ok) {
          await client
            .send("Runtime.evaluate", {
              expression: "window.__swarmhubUpload.clearSelectedInput()",
              silent: true,
            })
            .catch(() => {});
          clearLastFileChooser();
          return {
            ok: true,
            method: scanMeta.inShadowDom ? "shadow-dom-scan" : "dom-scan",
            fileCount: populated.fileCount,
            fileNames: populated.fileNames,
          };
        }
      } catch {
        // Stale or destroyed execution context; fall through to subsequent strategies.
      } finally {
        await releaseRemoteObject(client, objectId);
      }
    }
  }

  // Strategy 5: Drag-and-drop DataTransfer dropzone fallback
  if (info.hasDropzoneCandidate) {
    await loadFilesIntoStaging(client, resolvedPaths);
    const dropRes = await client.send("Runtime.evaluate", {
      expression: "window.__swarmhubUpload.dropFromStaging()",
      returnByValue: true,
    });
    const val = dropRes?.result?.value;
    if (val && val.ok) {
      clearLastFileChooser();
      return {
        ok: true,
        method: "dropzone",
        fileCount: val.fileCount,
        fileNames: val.fileNames,
      };
    }
  }

  return {
    ok: false,
    reason: "no_upload_target",
    error:
      'No pending file picker, <input type="file"> (including detached or Shadow DOM inputs), or dropzone was found on the active page. Click the upload trigger first or use browser_drop.',
  };
}

export function formatFileUploadFallbackResult(res) {
  if (!res || res.ok !== true) {
    return {
      isError: true,
      text: `Could not upload file(s): ${res?.error || "no upload target found"}`,
    };
  }
  if (res.cancelled) {
    return {
      isError: false,
      text: res.hadPendingPicker
        ? "Cancelled the pending file picker dialog."
        : "Cancelled file upload (no pending file picker was active).",
    };
  }
  const names = Array.isArray(res.fileNames) && res.fileNames.length > 0 ? res.fileNames.join(", ") : "file";
  const count = typeof res.fileCount === "number" ? res.fileCount : 1;
  const via = res.method ? ` via ${res.method}` : "";
  return {
    isError: false,
    text: `Uploaded ${count} ${count === 1 ? "file" : "files"} (${names})${via}.`,
  };
}
