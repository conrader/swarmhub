(() => {
  "use strict";
  const open = $("github-connect-open");
  if (!open) return;
  const root = "/api/integrations/github";
  // Everything shown here is set as text: titles, bodies and names come from GitHub.
  const make = (tag, text = "", props = {}, ...children) => {
    const node = Object.assign(document.createElement(tag), props);
    if (text) node.textContent = text;
    node.append(...children);
    return node;
  };
  const button = (text, run) => make("button", text, { type: "button", onclick: () => void act(run) });
  const link = (text, url) => String(url).startsWith("https://github.com/")
    ? make("a", text, { href: url, target: "_blank", rel: "noopener noreferrer" }) : make("span");
  const dialog = make("dialog", "", { id: "github-connect-dialog" });
  dialog.setAttribute("aria-labelledby", "github-connect-heading");
  const status = make("p");
  status.setAttribute("role", "status");
  const signIn = make("section"), accounts = make("section"), drafts = make("section");
  dialog.append(make("div", "", { className: "details-header" },
    make("h2", "GitHub", { id: "github-connect-heading" }), button("Close", () => dialog.close())),
  status, signIn, accounts, drafts);
  document.body.append(dialog);
  // How many polls in a row may fail before the sign-in is given up.
  const POLL_FAILURES = 12;
  let attempt = null, timer = 0;

  async function call(method, path, body) {
    const token = app.token;
    const response = await fetch(root + path, {
      method, redirect: "error",
      headers: { Authorization: "Bearer " + token, ...(body && { "Content-Type": "application/json" }) },
      body: body && JSON.stringify(body),
    });
    const data = await response.json().catch(() => null);
    // An answer that comes after the workspace was locked must not be shown.
    if (!app.authorized || app.token !== token) throw new Error("The workspace connection changed.");
    if (!response.ok || !data) {
      const error = new Error(data?.error || `The workspace returned HTTP ${response.status}.`);
      // The request itself was refused, so asking again gets the same answer.
      error.final = response.status >= 400 && response.status < 500 && ![408, 429].includes(response.status);
      throw error;
    }
    return data;
  }
  async function act(run) {
    status.textContent = "";
    try { await run(); } catch (error) { status.textContent = error.message; }
  }

  function pollLater() {
    clearTimeout(timer);
    timer = setTimeout(() => void act(poll), attempt.interval_ms);
  }
  async function poll() {
    const current = attempt;
    if (!current || !dialog.open) return;
    let view;
    try {
      view = await call("GET", `/device/${encodeURIComponent(current.attempt_id)}`);
    } catch (error) {
      if (attempt !== current) return;
      current.failures = (current.failures || 0) + 1;
      if (!error.final && current.failures < POLL_FAILURES) {
        status.textContent = "The sign-in could not be checked. Trying again…";
        pollLater();
        return;
      }
      stop();
      signIn.replaceChildren(make("p", "The GitHub sign-in could not be checked."), button("Start again", load));
      throw error;
    }
    // Closed, cancelled or started again meanwhile.
    if (attempt !== current) return;
    showAttempt(view);
    if (["pending", "needs_install"].includes(view.state)) { attempt = view; pollLater(); }
    else { attempt = null; await load(); }
  }
  let installUrl = "";
  function showAttempt(view) {
    const words = { pending: "Enter this code on GitHub:", needs_install: "Signed in. Now choose the repositories.",
      connected: "GitHub is connected.", denied: "GitHub sign-in was denied.", expired: "The code expired. Start again." };
    signIn.replaceChildren(make("p", words[view.state] || view.error || "GitHub sign-in failed."));
    if (view.state === "pending") signIn.append(make("p", "", {}, make("strong", view.user_code), " ", link("Open GitHub", view.verification_uri)));
    if (view.state === "needs_install") signIn.append(link("Choose repositories", installUrl));
    if (["pending", "needs_install"].includes(view.state)) signIn.append(button("Cancel", async () => {
      const id = attempt?.attempt_id;
      stop();
      if (id) await call("DELETE", `/device/${encodeURIComponent(id)}`);
      await load();
    }));
  }
  function stop() { clearTimeout(timer); attempt = null; }
  function showSignIn(data) {
    if (attempt) return;
    const token = make("input", "", { type: "password", autocomplete: "off", placeholder: "github_pat_…" });
    token.setAttribute("aria-label", "Fine-grained personal access token");
    const start = button("Connect GitHub", async () => {
      const started = await call("POST", "/device/start", {});
      if (!dialog.open) return;
      attempt = started;
      showAttempt(attempt);
      pollLater();
    });
    start.disabled = !data.app_configured || !data.vault_configured;
    signIn.replaceChildren(start, make("details", "", {}, make("summary", "Use a token instead"),
      make("p", "A fine-grained token covers one owner and cannot read check runs, so CI results stay partial."),
      token, button("Save token", async () => {
        const value = token.value;
        token.value = "";
        await call("POST", "/accounts/pat", { token: value });
        await load();
      })));
    if (!data.vault_configured) signIn.append(make("p", "Set up the workspace Vault first."));
  }

  function showAccount(account, bots) {
    const id = encodeURIComponent(account.id);
    const box = make("section", "", {}, make("h3", `@${account.login}`), make("p", account.last_error || account.status),
      button("Test", async () => { await call("POST", `/accounts/${id}/test`); await load(); }),
      button("Disconnect", async () => {
        if (!confirm(`Disconnect @${account.login}? Its bot rights and waiting drafts are removed.`)) return;
        const gone = await call("DELETE", `/accounts/${id}`);
        await load();
        status.replaceChildren("Disconnected. You can also revoke it on GitHub: ", link("GitHub settings", gone.revoke_url));
      }));
    for (const bot of bots) {
      const grant = account.grants[bot.name];
      const access = make("select", "", {}, ...["none", "read", "comment", "write"].map((tier) => make("option", tier, { value: tier })));
      access.value = grant?.access || "none";
      access.setAttribute("aria-label", `Access for ${bot.name}`);
      const before = grant ? (grant.repo_scope === "all" ? "*" : grant.repos.map((repo) => repo.full_name).join(", ")) : "";
      const repos = make("input", "", { value: before, placeholder: "owner/repo, owner/other or *" });
      repos.setAttribute("aria-label", `Repositories for ${bot.name}`);
      box.append(make("div", "", {}, make("span", bot.name + " "), access, repos, button("Save", async () => {
        const change = { access: access.value };
        // An unchanged list is left out, so the server keeps the saved one.
        if (access.value !== "none" && (!grant || repos.value !== before)) change.repos = repos.value.split(",").map((name) => name.trim()).filter(Boolean);
        await call("PUT", `/accounts/${id}/grants`, { grants: { [bot.name]: change } });
        await load();
        status.textContent = `Saved ${bot.name}'s GitHub access.`;
      })));
    }
    return box;
  }

  function showDraft(draft) {
    const waiting = draft.status === "pending";
    const text = make("textarea", "", { value: draft.body, readOnly: !waiting, rows: 8 });
    text.setAttribute("aria-label", "Text to post");
    const lines = [`Posts as @${draft.account_login} · ${draft.repo_full_name} (${draft.repo_private ? "private" : "public"})`,
      `${draft.action}${draft.number ? ` on #${draft.number}` : ""}: ${draft.title || ""}`];
    if (draft.head) lines.push(`${draft.head} into ${draft.base}`);
    if (draft.expected_head_sha) lines.push(`Head ${draft.expected_head_sha}`);
    if (draft.error) lines.push(draft.error);
    const decide = (path, body) => async () => {
      const done = await call("POST", `/drafts/${encodeURIComponent(draft.id)}/${path}`, body());
      await load();
      status.textContent = done.status === "sent" ? "Posted on GitHub." : done.error || `Draft ${done.status}.`;
    };
    const box = make("article", "", {}, make("h4", `${draft.bot_name} · ${draft.status}`), ...lines.map((line) => make("p", line)), text);
    if (waiting) box.append(button("Approve and post", decide("approve", () => ({ payload_digest: draft.payload_digest, body: text.value }))));
    box.append(button(waiting ? "Reject" : "Dismiss", decide("reject", () => ({}))));
    return box;
  }

  async function load() {
    const [data, waiting, unknown] = await Promise.all([call("GET", "/accounts"), call("GET", "/drafts?status=pending"), call("GET", "/drafts?status=unknown")]);
    installUrl = data.install_url || "";
    showSignIn(data);
    accounts.replaceChildren(...data.accounts.map((account) => showAccount(account, data.bots)));
    const all = [...waiting.drafts, ...unknown.drafts];
    drafts.replaceChildren(make("h3", "Drafts waiting for you"), ...(all.length ? all.map(showDraft) : [make("p", "None.")]));
  }
  function lockIfNeeded() {
    if (app.authorized) return;
    stop();
    if (dialog.open) dialog.close();
    status.textContent = "";
    for (const part of [signIn, accounts, drafts]) part.replaceChildren();
  }
  window.workspaceGitHub = { lockIfNeeded };
  dialog.addEventListener("close", stop);
  open.addEventListener("click", () => { dialog.showModal(); void act(load); });
})();
