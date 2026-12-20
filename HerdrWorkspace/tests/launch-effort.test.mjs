import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const script = readFileSync(new URL("../web/workspace.js", import.meta.url), "utf8");

test("Codex launch effort follows live options, refreshes and model changes", () => {
  const menu = {dataset: {}, replaceChildren(...items) { this.options = items; }};
  const field = {};
  const models = [
    {id: "a", supported_efforts: ["future", "none"], default_effort: "future"},
    {id: "b", supported_efforts: ["none", "other"], default_effort: "other"}
  ];
  let caption;
  const render = runInNewContext(script.slice(script.indexOf("function showLaunchEffort("),
    script.indexOf("function showRuntimeLabels(")) + "showLaunchEffort", {
    discoveryFor: () => ({models}),
    $: id => id === "launch-effort" ? menu : field,
    Option: function(text, value) { this.text = text; this.value = value; },
    show: (_, text) => { caption = text; },
  });
  const codex = {name: "personal", model_agent: "Codex"};
  const preset = {id: "a", supported_efforts: ["stale"]};
  render(codex, preset);
  assert.equal(field.hidden, false);
  assert.deepEqual(menu.options.map(o => o.value), ["", "future", "none"]);
  assert.match(caption, /future/);
  menu.value = "none";
  render(codex, preset);
  assert.equal(menu.value, "none");
  render(codex, models[1]);
  assert.equal(menu.value, "");
  assert.deepEqual(menu.options.map(o => o.value), ["", "none", "other"]);
  menu.value = "other";
  models[1].supported_efforts = ["new"];
  render(codex, models[1]);
  assert.equal(menu.value, "");
  render(codex, {id: "legacy"});
  assert.equal(field.hidden, true);
  render({model_agent: "OpenCode"}, models[0]);
  assert.equal(field.hidden, true);
  render(undefined, undefined);
  assert.equal(menu.value, "");
});
