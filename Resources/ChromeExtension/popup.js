// The popup: pair, see who is in control, Pause, Unpair. All state lives in the service worker.

import { waitingText } from "./link.js";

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

$("pair").addEventListener("click", async () => {
  show(await ask({
    type: "pair",
    server: $("server").value,
    code: $("code").value,
    mac: $("mac").value,
  }));
});

$("unpair").addEventListener("click", async () => {
  show(await ask({ type: "unpair" }));
});

$("pause").addEventListener("change", async (e) => {
  show(await ask({ type: "pause", paused: e.target.checked }));
});

refresh();
setInterval(refresh, 1000);
