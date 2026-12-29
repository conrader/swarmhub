import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../web/workspace.js", import.meta.url), "utf8");
const start = source.indexOf("const WAKING_TIMEOUT_MS =");
const end = source.indexOf("function scheduleWakingExpiry(");
assert.ok(start >= 0 && end > start);
const code = source.slice(start, end);

function load() {
  const ctx = {
    app: { deliveredByBot: new Map() },
    renderState() {},
  };
  return runInNewContext(code + "\n({ isBotWaking, WAKING_TIMEOUT_MS });", ctx);
}

test("isBotWaking distinguishes queued, delivered-waking, working, blocked, error, timeout, and bot switch", () => {
  const { isBotWaking, WAKING_TIMEOUT_MS } = load();
  const bot = { id: "alpha" };
  const other = { id: "beta" };
  const t0 = 1_700_000_000_000;

  // Queued/cancellable: not waking.
  const queued = [{ bot: "alpha", task_id: 10, state: "received", final: false, delivery: "pending", cancellable: true, waking: false, delivered_ms: null }];
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, queued, new Map(), t0 + 1000), false);

  // Delivered awaiting turn: waking for alpha, not beta.
  const waking = [{ bot: "alpha", task_id: 10, state: "received", final: false, delivery: "sent", cancellable: false, waking: true, delivered_ms: t0 }];
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, waking, new Map(), t0 + 2000), true);
  assert.equal(isBotWaking(other, { status: { state: "idle" } }, waking, new Map(), t0 + 2000), false);

  // Working / running / blocked / error override waking immediately.
  for (const state of ["working", "running", "blocked", "error"]) {
    assert.equal(isBotWaking(bot, { status: { state } }, waking, new Map(), t0 + 2000), false);
  }

  // Timeout safety bound: never stuck forever.
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, waking, new Map(), t0 + WAKING_TIMEOUT_MS), false);

  // Client-side zero-gap fallback respects timeout and authoritative queued state.
  const local = new Map([["alpha", { taskId: 10, atMs: t0 }]]);
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, [], local, t0 + 5000), true);
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, queued, local, t0 + 5000), false);
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, [], local, t0 + WAKING_TIMEOUT_MS), false);
});
