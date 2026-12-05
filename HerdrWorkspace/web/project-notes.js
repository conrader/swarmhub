// The enclosing Library invalidates work when it closes or changes scope.
(() => {
  const project = $("note-project"), results = $("note-results"), query = $("note-query");
  let generation = 0, pending = false, selection = null;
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
    $("note-pending").setAttribute("aria-pressed",String(pending));
    if (!project.value) { show("note-status","No projects available."); return; }
    show("note-status","Loading…");
    const path = "/api/projects/" + project.value;
    try {
      const rows = await api(path + (pending ? "/note-proposals" : "/notes?q=" + encodeURIComponent(query.value)));
      if (!valid()) return;
      for (const row of rows) {
        const li = document.createElement("li"), button = document.createElement("button");
        button.type = "button";
        button.textContent = row.title;
        const detail = document.createElement("small");
        detail.textContent = pending ? row.author_name : `Note #${row.note} · Revision ${row.revision} · ${row.snippet}`;
        button.append(detail);
        button.addEventListener("click", () => read(path,row));
        li.append(button);
        results.append(li);
      }
      show("note-status", rows.length ? "" : pending ? "No proposals to review." : "No matching notes.");
    } catch (e) { if (valid()) show("note-status",e.message); }
  }
  async function read(path,row) {
    const valid = ticket();
    reset();
    const url = path + (pending ? "/note-proposals/" + row.proposal : `/notes/${row.note}?revision=${row.revision}`);
    show("note-status","Opening…");
    try {
      const item = await api(url);
      if (!valid()) return;
      selection = pending ? url : null;
      $("note-reader").hidden = false;
      $("note-title").textContent = item.title;
      $("note-attribution").textContent = pending
        ? `${item.author_name} · ${item.note ? "Edit to note #" + item.note + " from revision " + item.base : "New project note"}`
        : `Note #${item.note} · Revision ${item.revision} · ${item.author_name} · Approved by ${item.approved_by}`;
      $("note-body").textContent = item.body;
      $("note-source").textContent = "Source: " + item.source;
      $("note-metadata").hidden = !item.provenance;
      if (item.provenance) $("note-provenance").textContent = JSON.stringify(item.provenance,null,2);
      $("note-actions").hidden = !pending;
      $("note-title").focus();
      show("note-status","");
    } catch (e) { if (valid()) show("note-status",e.message); }
  }
  async function decide(approve) {
    if (!selection) return;
    const url = selection, valid = ticket();
    selection = null;
    $("note-actions").hidden = true;
    try {
      await api(url,{approve});
      if (valid()) {
        const ready = load();
        $("note-pending").focus();
        await ready;
      }
    } catch (e) { if (valid()) show("note-status",e.message + " Reopen the proposal to check its status."); }
  }
  $("note-approve").addEventListener("click", () => decide(true));
  $("note-decline").addEventListener("click", () => decide(false));
  project.addEventListener("change",load);
  $("note-search").addEventListener("submit",e => { e.preventDefault(); pending = false; void load(); });
  $("note-pending").addEventListener("click",() => { pending = !pending; void load(); });
  window.projectNotes = { async open() {
    const valid = ticket();
    reset();
    pending = false;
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
