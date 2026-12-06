// The popup: pair, see who is in control, Pause, Unpair. All state lives in the service worker.

import { checkServer, readInvitation, waitingText } from "./link.js";

const $ = (id) => document.getElementById(id);
let filled = false;

function ask(message) {
  return chrome.runtime.sendMessage(message);
}

function show(state) {
  $("pairing").hidden = state.status !== "Not paired";
  $("waiting").hidden = state.status !== "Waiting";
  $("where").textContent = waitingText(state.bot);
  $("paired").hidden = !(state.status === "Connected" || state.status === "Connecting");

  if (!filled && state.status === "Not paired") {
    $("server").value = state.savedServer || "";
    filled = true;
    showScope();
  }

  const server = state.server ?? state.savedServer ?? "";
  if (state.status === "Connected") {
    $("connection").textContent = `Connected to ${server} · ${state.bot ?? ""}`;
  } else if (state.status === "Connecting") {
    $("connection").textContent = `Connecting to ${server}…`;
  }
  $("control").textContent = state.paused
    ? "Paused"
    : state.attached > 0
      ? `In control (${state.attached} ${state.attached === 1 ? "tab" : "tabs"})`
      : "Not in control";
  $("control").className = state.paused || state.attached === 0 ? "line muted" : "line";
  $("pause").checked = state.paused === true;
  $("ask").hidden = !state.ask;
  $("ask").textContent = state.ask ?? "";

  const error = state.error ?? (state.status === "Connected" ? null : state.reason);
  $("error").hidden = !error;
  $("error").textContent = error ?? "";
}

async function refresh() {
  show(await ask({ type: "status" }));
}

let invitation = null;

function clearInvitation() {
  invitation = null;
  $("code").value = "";
  $("server").readOnly = false;
  $("code").readOnly = false;
  $("manual").hidden = true;
  showScope();
}

function showScope() {
  let server = "";
  try {
    server = checkServer($("server").value).server;
  } catch {}
  $("scope").textContent = server
    ? invitation
      ? `Connect to ${server} for ${invitation.botName} (SwarmHub · ${invitation.botName}).`
      : `Connect to ${server}. Confirm the browser holder in the SwarmHub app.`
    : "";
}

$("code").addEventListener("paste", (event) => {
  try {
    const incoming = readInvitation(event.clipboardData?.getData("text/plain") ?? "");
    if (!incoming) return;
    event.preventDefault();
    invitation = incoming;
    $("server").value = incoming.server;
    $("code").value = incoming.code;
    $("mac").value = incoming.mac;
    $("server").readOnly = true;
    $("code").readOnly = true;
    $("manual").hidden = false;
    showScope();
  } catch (error) {
    event.preventDefault();
    $("code").setCustomValidity(error.message);
    $("code").reportValidity();
    $("code").setCustomValidity("");
  }
});

$("manual").addEventListener("click", clearInvitation);
$("server").addEventListener("input", showScope);

$("pair").addEventListener("click", async () => {
  const message = {
    type: "pair",
    server: $("server").value,
    code: $("code").value,
    mac: $("mac").value,
    holder: invitation ? { bot: invitation.bot, name: invitation.botName } : undefined,
  };
  if (message.code.trim()) clearInvitation();
  show(await ask(message));
});

$("unpair").addEventListener("click", async () => {
  show(await ask({ type: "unpair" }));
});

$("pause").addEventListener("change", async (e) => {
  show(await ask({ type: "pause", paused: e.target.checked }));
});

refresh();
setInterval(refresh, 1000);
