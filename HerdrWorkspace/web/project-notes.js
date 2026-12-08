// The enclosing Library invalidates work when it closes or changes scope.
(() => {
  const project = $("note-project"), results = $("note-results"), query = $("note-query");
  let generation = 0, view = "notes", selection = null;
  function reset() {
    selection = null;
    $("note-reader").hidden = true;
    $("note-actions").hidden = true;
    $("note-metadata").hidden = true;
    $("note-metadata").open = false;
    for (const id of ["note-title","note-attribution","note-body","note-source","note-provenance"]) $(id).textContent = "";
  }
  function ticket() {
    const current = ++generation, library = app.libraryRequest;
    return () => generation === current && app.libraryRequest === library && $("library").open && !app.libraryScope;
  }
  async function load() {
    const valid = ticket();
    reset();
    results.replaceChildren();
    $("note-pending").setAttribute("aria-pressed",String(view === "pending"));
    $("note-reviewed").setAttribute("aria-pressed",String(view === "reviewed"));
    if (!project.value) { show("note-status","No projects available."); return; }
    show("note-status","Loading…");
    const path = "/api/projects/" + project.value;
    try {
      const suffix = view === "notes" ? "/notes?q=" + encodeURIComponent(query.value)
        : "/note-proposals" + (view === "reviewed" ? "?reviewed=true" : "");
      const raw = await api(path + suffix);
      const rows = Array.isArray(raw) ? raw : (raw && Array.isArray(raw.hits) ? raw.hits : []);
      if (!valid()) return;
      for (const row of rows) {
        const li = document.createElement("li"), button = document.createElement("button");
        button.type = "button";
        button.textContent = row.title;
        const detail = document.createElement("small");
        detail.textContent = row.proposal
          ? `#${row.proposal} · ${row.author_name}${row.state === "pending" ? "" : " · " + row.state}`
          : `Note #${row.note} · Revision ${row.revision} · ${row.snippet}`;
        button.append(detail);
        button.addEventListener("click", () => read(path,row));
        li.append(button);
        results.append(li);
      }
      const empty = { pending: "No proposals to review.", reviewed: "No reviewed proposals.", notes: "No matching notes." };
      show("note-status", rows.length ? "" : empty[view]);
    } catch (e) { if (valid()) show("note-status",e.message); }
  }
  function showReceipt(row, item) {
    reset();
    $("note-reader").hidden = false;
    $("note-title").textContent = row.title;
    const outcome = item.state === "approved" ? `approved · Note #${item.note} · Revision ${item.revision}` : "declined";
    $("note-attribution").textContent = `Proposal #${item.proposal} · ${outcome}`;
    $("note-title").focus();
    show("note-status", "");
  }
  async function read(path,row,notice = "") {
    const valid = ticket();
    reset();
    const url = path + (row.proposal ? "/note-proposals/" + row.proposal : `/notes/${row.note}?revision=${row.revision}`);
    show("note-status","Opening…");
    try {
      const item = await api(url);
      if (!valid()) return;
      if (row.proposal && item.state && item.state !== "pending") {
        showReceipt(row,item);
        return;
      }
      selection = row.proposal ? { url, path, row } : null;
      $("note-reader").hidden = false;
      $("note-title").textContent = item.title;
      $("note-attribution").textContent = row.proposal
        ? `${item.author_name} · ${item.note ? "Edit to note #" + item.note + " from revision " + item.base : "New project note"}`
        : `Note #${item.note} · Revision ${item.revision} · ${item.author_name} · Approved by ${item.approved_by}`;
      $("note-body").textContent = item.body;
      $("note-source").textContent = "Source: " + item.source;
      $("note-metadata").hidden = !item.provenance;
      if (item.provenance) $("note-provenance").textContent = JSON.stringify(item.provenance,null,2);
      $("note-actions").hidden = !row.proposal;
      $("note-title").focus();
      show("note-status",notice);
    } catch (e) { if (valid()) show("note-status",e.message); }
  }
  async function decide(approve) {
    if (!selection) return;
    const {url,path,row} = selection, valid = ticket();
    selection = null;
    $("note-actions").hidden = true;
    try {
      const receipt = await api(url,{approve});
      if (valid()) showReceipt(row,receipt);
    } catch (e) { if (valid()) await read(path,row,e.message); }
  }
  $("note-approve").addEventListener("click", () => decide(true));
  $("note-decline").addEventListener("click", () => decide(false));
  project.addEventListener("change",load);
  $("note-search").addEventListener("submit",e => { e.preventDefault(); view = "notes"; void load(); });
  $("note-pending").addEventListener("click",() => { view = "pending"; void load(); });
  $("note-reviewed").addEventListener("click",() => { view = "reviewed"; void load(); });
  window.projectNotes = { async open() {
    const valid = ticket();
    reset();
    view = "notes";
    query.value = "";
    project.replaceChildren();
    results.replaceChildren();
    show("note-status","Loading projects…");
    try {
      const projects = await api("/api/library/note-projects");
      if (!valid()) return;
      for (const p of projects) project.add(new Option(p.name,p.id));
      await load();
    } catch (e) { if (valid()) show("note-status",e.message); }
  }};
})();
