import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../web/workspace.js", import.meta.url), "utf8");
const start = source.indexOf("const WAKING_TIMEOUT_MS =");
const end = source.indexOf("function renderState()");
assert.ok(start >= 0 && end > start);
const code = source.slice(start, end);

function load() {
  const scheduled = [];
  const ctx = {
    app: { deliveredByBot: new Map() },
    renderState() {},
    setTimeout(fn, delay) { scheduled.push(delay); return scheduled.length; },
    clearTimeout() {},
  };
  const exports = runInNewContext(code + "\n({ isBotWaking, scheduleWakingExpiry, WAKING_TIMEOUT_MS });", ctx);
  return { ...exports, scheduled };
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

  // Client-side zero-gap fallback respects timeout and authoritative server states (queued, final, waking:false).
  const local = new Map([["alpha", { taskId: 10, atMs: t0 }]]);
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, [], local, t0 + 5000), true);
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, queued, local, t0 + 5000), false);
  const finalized = [{ bot: "alpha", task_id: 10, state: "received", final: true, delivery: "sent", cancellable: false, waking: false, delivered_ms: t0 }];
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, finalized, local, t0 + 5000), false);
  const explicitFalse = [{ bot: "alpha", task_id: 10, state: "received", final: false, delivery: "sent", cancellable: false, waking: false, delivered_ms: t0 }];
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, explicitFalse, local, t0 + 5000), false);
  assert.equal(isBotWaking(bot, { status: { state: "idle" } }, [], local, t0 + WAKING_TIMEOUT_MS), false);
  assert.equal(local.has("alpha"), false);
});

test("scheduleWakingExpiry ignores expired rows and handles legacy servers without 250ms spin", () => {
  const { scheduleWakingExpiry, WAKING_TIMEOUT_MS, scheduled } = load();
  const bot = { id: "alpha" };
  const t0 = 1_700_000_000_000;
  const expiredRow = { bot: "alpha", task_id: 9, state: "received", final: false, delivery: "sent", cancellable: false, waking: true, delivered_ms: t0 - WAKING_TIMEOUT_MS - 5000 };
  const activeLegacy = { bot: "alpha", task_id: 10, state: "received", final: false, delivery: "sent", cancellable: false, delivered_ms: t0 - 10_000 };
  scheduleWakingExpiry(bot, { status: { state: "idle" } }, [expiredRow, activeLegacy], new Map(), t0);
  assert.equal(scheduled.length, 1);
  assert.equal(scheduled[0], WAKING_TIMEOUT_MS - 10_000);
});
