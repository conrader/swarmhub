(() => {
  "use strict";
  const dialog = $("vault-dialog");
  const form = $("vault-form");
  const REVEAL_TTL_MS = 30000;
  let revision = 0, editing = null, renaming = false, busy = false;
  const revealed = new Map();
  const revealTimers = new Map();
  const current = (requested) => dialog.open && revision === requested;

  function clearRevealed(id = null) {
    if (id !== null) {
      revealed.delete(id);
      const timer = revealTimers.get(id);
      if (timer) { clearTimeout(timer); revealTimers.delete(id); }
      return;
    }
    for (const timer of revealTimers.values()) clearTimeout(timer);
    revealTimers.clear();
    revealed.clear();
  }

  // Only a plain secret has a value that can be shown. Servers from before payment cards send no kind.
  const isSecret = (entry) => (entry.kind ?? "secret") === "secret";
  const CARD_BRANDS = {visa:"Visa", mastercard:"Mastercard", amex:"American Express", discover:"Discover",
    diners:"Diners Club", jcb:"JCB", unionpay:"UnionPay", maestro:"Maestro"};

  function cardSummary(entry) {
    if (!entry.last4) return "Payment card · cannot be opened";
    const expiry = String(entry.exp_month).padStart(2, "0") + "/" + String(entry.exp_year).slice(-2);
    return (CARD_BRANDS[entry.brand] || "Payment card") + " •••• " + entry.last4 + " · Expires " + expiry;
  }

  async function list(message = "") {
    clearRevealed();
    const requested = ++revision;
    editing = null;
    $("vault-heading").textContent = "Vault";
    $("vault-value").value = "";
    form.hidden = true;
    $("vault-list-view").hidden = false;
    $("vault-list").replaceChildren();
    $("vault-missing").replaceChildren();
    $("vault-missing-view").hidden = true;
    $("vault-new").disabled = true;
    show("vault-status", "Loading vault…");
    try {
      const {configured, entries, bindings = []} = await api("/api/vault");
      if (!current(requested)) return;
      $("vault-new").disabled = !configured;
      show("vault-status", !configured ? "A vault key hasn’t been configured on this workspace host."
        : message || (entries.length ? "" : "No secrets saved."));
      $("vault-list").replaceChildren(...entries.map((entry) => {
        const row = document.createElement("li");
        const name = document.createElement("strong");
        name.textContent = entry.name;
        const usedBy = bindings.find((binding) => binding.name.toLowerCase() === entry.name.toLowerCase())?.used_by || [];
        const actions = document.createElement("div");
        actions.className = "routine-actions";
        const revealBox = document.createElement("div");
        revealBox.className = "vault-revealed";
        revealBox.hidden = true;
        const revealCode = document.createElement("code");
        const revealHint = document.createElement("small");
        revealHint.textContent = " Auto-hides after 30s";
        revealBox.append(revealCode, revealHint);

        const hideEntry = () => {
          clearRevealed(entry.id);
          revealCode.textContent = "";
          revealBox.hidden = true;
          revealBtn.textContent = "Reveal";
          revealBtn.setAttribute("aria-label", "Reveal for " + entry.name);
        };

        const revealBtn = document.createElement("button");
        revealBtn.type = "button";
        revealBtn.textContent = "Reveal";
        revealBtn.setAttribute("aria-label", "Reveal for " + entry.name);
        revealBtn.addEventListener("click", async () => {
          if (revealed.has(entry.id)) { hideEntry(); return; }
          revealBtn.disabled = true;
          try {
            const {value} = await api("/api/vault/secrets/" + encodeURIComponent(entry.name) + "/reveal", {});
            if (!current(requested)) return;
            revealed.set(entry.id, value);
            revealCode.textContent = value;
            revealBox.hidden = false;
            revealBtn.textContent = "Hide";
            revealBtn.setAttribute("aria-label", "Hide for " + entry.name);
            const prevTimer = revealTimers.get(entry.id);
            if (prevTimer) clearTimeout(prevTimer);
            revealTimers.set(entry.id, setTimeout(hideEntry, REVEAL_TTL_MS));
          } catch (error) {
            if (current(requested)) show("vault-status", error.message);
          } finally {
            revealBtn.disabled = false;
          }
        });

        const copyBtn = document.createElement("button");
        copyBtn.type = "button";
        copyBtn.textContent = "Copy";
        copyBtn.setAttribute("aria-label", "Copy for " + entry.name);
        copyBtn.addEventListener("click", async () => {
          copyBtn.disabled = true;
          try {
            let value = revealed.get(entry.id);
            if (value === undefined) {
              const res = await api("/api/vault/secrets/" + encodeURIComponent(entry.name) + "/reveal", {});
              if (!current(requested)) return;
              value = res.value;
            }
            if (navigator.clipboard?.writeText) await navigator.clipboard.writeText(value);
            copyBtn.textContent = "Copied";
            setTimeout(() => { if (current(requested)) copyBtn.textContent = "Copy"; }, 2000);
          } catch (error) {
            if (current(requested)) show("vault-status", error.message);
          } finally {
            copyBtn.disabled = false;
          }
        });

        const secret = isSecret(entry);
        if (secret) actions.append(revealBtn, copyBtn);
        for (const [label, action] of [...(secret ? [["Replace value", () => edit(entry)]] : []), ["Rename", () => edit(entry, "", true)], ["Remove", () => remove(entry, usedBy)]]) {
          const button = document.createElement("button");
          button.type = "button";
          button.textContent = label;
          button.setAttribute("aria-label", label + " for " + entry.name);
          button.addEventListener("click", action);
          actions.append(button);
        }
        row.append(name);
        if (!secret) {
          const card = document.createElement("small");
          card.textContent = cardSummary(entry);
          row.append(card);
        }
        if (usedBy.length) {
          const usage = document.createElement("small");
          usage.textContent = "Used by " + usedBy.join(" and ");
          row.append(usage);
        }
        row.append(actions);
        if (secret) row.append(revealBox);
        return row;
      }));
      const missing = bindings.filter((binding) => !binding.present);
      $("vault-missing-view").hidden = !missing.length;
      $("vault-missing").replaceChildren(...missing.map((binding) => {
        const row = document.createElement("li");
        const button = document.createElement("button");
        const hint = document.createElement("small");
        button.type = "button";
        button.textContent = "Add " + binding.name;
        hint.textContent = "Needed by " + binding.used_by.join(" and ");
        button.append(hint);
        button.addEventListener("click", () => edit(null, binding.name));
        row.append(button);
        return row;
      }));
    } catch (error) {
      if (current(requested)) show("vault-status", error.message);
    }
  }

  function edit(entry = null, binding = "", rename = false) {
    if (busy) return;
    clearRevealed();
    ++revision;
    editing = entry;
    renaming = rename;
    $("vault-heading").textContent = rename ? (isSecret(entry) ? "Rename secret" : "Rename card") : entry ? "Replace secret" : "Add secret";
    $("vault-name").value = entry?.name || binding;
    $("vault-name").readOnly = !rename && Boolean(entry || binding);
    $("vault-value").value = "";
    $("vault-value").required = !rename;
    $("vault-value").hidden = $("vault-value-label").hidden = rename;
    $("vault-save").textContent = rename ? "Rename" : entry ? "Replace value" : "Save secret";
    $("vault-list-view").hidden = true;
    form.hidden = false;
    show("vault-status", "");
    $(!rename && (entry || binding) ? "vault-value" : "vault-name").focus();
  }

  async function remove(entry, usedBy) {
    const impact = usedBy.length ? " This will stop " + usedBy.join(" and ") + " from using it." : "";
    if (busy || !confirm("Remove “" + entry.name + "” from the vault?" + impact)) return;
    clearRevealed();
    const requested = revision;
    busy = true;
    try {
      await api("/api/vault/" + entry.id + "/remove", {revision:entry.revision});
      if (current(requested)) await list(isSecret(entry) ? "Secret removed." : "Card removed.");
    } catch (error) {
      if (current(requested)) show("vault-status", error.message);
    } finally { busy = false; }
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (busy) return;
    const requested = revision;
    const entry = editing;
    const name = $("vault-name").value;
    const value = $("vault-value").value;
    const operation = renaming ? "rename" : "replace";
    const body = entry ? {revision:entry.revision, ...(renaming ? {name} : {value})} : {name,value};
    $("vault-value").value = "";
    busy = $("vault-save").disabled = true;
    show("vault-status", "Saving secret…");
    try {
      await api(entry ? "/api/vault/" + entry.id + "/" + operation : "/api/vault", body);
      if (current(requested)) await list(renaming ? (isSecret(entry) ? "Secret renamed." : "Card renamed.") : "Secret saved.");
    } catch (error) {
      if (current(requested)) { show("vault-status", error.message); $(renaming ? "vault-name" : "vault-value").focus(); }
    } finally {
      busy = $("vault-save").disabled = false;
    }
  });

  $("vault-open").addEventListener("click", () => { dialog.showModal(); void list(); });
  $("vault-close").addEventListener("click", () => dialog.close());
  $("vault-new").addEventListener("click", () => edit());
  $("vault-cancel").addEventListener("click", () => { if (!busy) void list(); });
  dialog.addEventListener("close", () => {
    if (dialog.open) return;
    clearRevealed();
    ++revision;
    $("vault-value").value = "";
    $("vault-list").replaceChildren();
  });
})();

(() => {
  "use strict";
  const dialog = $("vault-request-dialog");
  const input = $("vault-request-value");
  const save = $("vault-request-save");
  const cancel = $("vault-request-cancel");
  const repeat = $("vault-request-repeat");
  let active = null, saving = false, polling = false;
  let unsupportedToken = null;

  async function poll() {
    if (!app.authorized) {
      input.value = "";
      if (dialog.open) dialog.close();
      return;
    }
    if (polling || saving || unsupportedToken === app.token) return;
    const token = app.token;
    polling = true;
    try {
      const pending = await api("/api/vault/requests");
      if (!app.authorized || token !== app.token || saving) return;
      if (dialog.open) {
        if (!pending.some(({id}) => id === active?.id)) {
          input.value = "";
          dialog.close();
        }
        return;
      }
      if (!pending.length || document.querySelector("dialog[open]")) return;
      active = pending[0];
      $("vault-request-bot").textContent = active.bot + (active.purchase ? " asks to pay with a card." : active.proposal ? " proposes saving a new secret." : " requests access.");
      $("vault-request-name").textContent = active.name;
      $("vault-request-label").textContent = active.label;
      const purchase = active.purchase;
      $("vault-request-description").textContent = purchase
        ? [active.description, `${purchase.amount} ${purchase.currency} (Amount reported by ${active.bot})`,
          `Card: ${purchase.brand} •••• ${purchase.last4}`, `Page: ${purchase.page_origin}`,
          ...purchase.frame_origins.map((origin) => `Payment form: ${origin}`),
          "Fills the card once within 10 minutes, for one press of Pay."].join("\n")
        : active.description;
      $("vault-request-description").style.whiteSpace = purchase ? "pre-line" : "";
      input.value = "";
      input.hidden = $("vault-request-value-label").hidden = !active.needs_value;
      input.required = active.needs_value;
      repeat.checked = false;
      repeat.closest("label").hidden = !!(active.proposal || active.purchase);
      updateSaveLabel();
      show("vault-request-status", "");
      dialog.showModal();
      (active.needs_value ? input : cancel).focus();
    } catch (error) {
      if (error.status === 404) unsupportedToken = token;
    } finally {
      polling = false;
    }
  }

  function updateSaveLabel() {
    save.textContent = active?.purchase ? "Approve purchase" : active?.proposal ? "Save to Vault" : active?.needs_value ? "Save and allow" : repeat.checked ? "Allow repeated use" : "Allow once";
  }

  async function decide(action) {
    if (saving || !active || !app.authorized) return;
    const request = active;
    const token = app.token;
    const body = {action};
    if (action !== "cancel" && request.needs_value) body.value = input.value;
    input.value = "";
    saving = save.disabled = cancel.disabled = repeat.disabled = true;
    show("vault-request-status", action === "cancel" ? "Cancelling…" : "Saving…");
    try {
      await api("/api/vault/requests/" + encodeURIComponent(request.id), body);
      dialog.close();
    } catch (error) {
      if (token === app.token && dialog.open) {
        show("vault-request-status", error.message);
        if (request.needs_value) input.focus();
      }
    } finally {
      saving = save.disabled = cancel.disabled = repeat.disabled = false;
    }
  }

  $("vault-request-form").addEventListener("submit", (event) => {
    event.preventDefault();
    void decide(active?.purchase ? "approve_purchase" : active?.proposal ? "accept_proposal" : repeat.checked ? "allow_repeated" : "save");
  });
  repeat.addEventListener("change", updateSaveLabel);
  cancel.addEventListener("click", () => void decide("cancel"));
  dialog.addEventListener("cancel", (event) => {
    event.preventDefault();
    void decide("cancel");
  });
  dialog.addEventListener("close", () => {
    if (!dialog.open) {
      input.value = "";
      active = null;
    }
  });
  setInterval(poll, 2000);
  void poll();
})();
