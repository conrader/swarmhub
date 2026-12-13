import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../web/workspace.js", import.meta.url), "utf8");
function section(start, end) {
  const from = source.indexOf(start), to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from);
  return source.slice(from, to);
}
const code = [
  section("const tabDraftKey =", "function clearTabDrafts"),
  section("async function api(", "function renderRoster"),
  section("function queueDirectFiles(", "let renderedDirectFiles"),
  section("const botMessages =", '$("composer").addEventListener'),
].join("\n");
function fixture() {
  const bot = {id:"alpha", template:"a", model:"old"};
  const posts = [];
  let saved, next = 0, allow = false, response;
  function reload() {
    const app = {authorized:true, token:"test", directFiles:new Map()};
    const ctx = {
      app, FormData, botTarget:() => bot, $:() => ({replaceChildren() {}}),
      randomID:() => String(++next), confirm:() => allow,
      sessionStorage:{getItem:() => saved, setItem:(_, value) => saved = value},
      draftKey:() => bot.id, fileDraft:() => app.directFiles.get(bot.id) || {files:[],missing:[]},
      saveDirectDraft() {}, show() {}, renderState() {},
      async fetch(path, {body}) {
        if (body === undefined && path.endsWith("/1")) {
          return {ok:true, json:async () => ({state:"sent"})};
        }
        if (body !== undefined) posts.push(JSON.parse(body instanceof FormData ? body.get("message") : body));
        if (!response) throw new Error("offline");
        return response;
      },
    };
    runInNewContext(code, ctx);
    return {
      select:() => ctx.queueDirectFiles([new File(["abc"], "a.txt", {lastModified:1})]),
      send:() => ctx.submitDirect(bot, null, bot.id, "same", undefined, ctx.fileDraft().files),
      reconcile:ctx.refreshBotReceipts, files:() => ctx.fileDraft().files,
      pending:() => ctx.readTabDraft("submission", bot.id),
      churn:() => { for (let i=0; i<30; i++) ctx.saveTabDraft("direct", i, {text:"other"}); },
    };
  }
  return {bot, posts, reload, allowNew:() => allow = true,
    respond:(status, data) => response = {ok:status >= 200 && status < 300, status, json:async () => data}};
}

test("lost upload ACK survives reload, draft churn and attachment reselection", async () => {
  const f = fixture();
  let tab = f.reload();
  tab.select();
  await assert.rejects(tab.send(), /connection was lost/);
  tab.churn();
  tab = f.reload();
  tab.select();
  await tab.reconcile();
  await assert.rejects(tab.send(), /previous submission/);
  assert.equal(f.posts.length, 1);
  assert.equal(tab.pending().id, f.posts[0].client_message_id);
  f.allowNew();
  f.respond(202, {task_id:2});
  await tab.send();
  assert.notEqual(f.posts[1].client_message_id, f.posts[0].client_message_id);
});

test("receipt reconciliation settles a lost ACK without replacing reselected files", async () => {
  const f = fixture();
  let tab = f.reload();
  tab.select();
  await assert.rejects(tab.send());
  tab = f.reload();
  tab.select();
  f.respond(200, {task_id:1});
  await tab.reconcile();
  assert.equal(tab.files()[0].name, "a.txt");
  assert.equal(tab.pending(), undefined);
  assert.equal(f.posts.length, 1);
});

test("definitive rejection permits a corrected template and model with identical text", async () => {
  const f = fixture(), tab = f.reload();
  f.respond(400, {outcome:"not_sent",error:"invalid model"});
  await assert.rejects(tab.send(), /invalid model/);
  assert.equal(tab.pending(), undefined);
  Object.assign(f.bot, {template:"b", model:"new"});
  f.respond(202, {task_id:1});
  await tab.send();
  assert.notEqual(f.posts[0].client_message_id, f.posts[1].client_message_id);
  assert.equal(f.posts[1].requested_template, "b");
  assert.equal(f.posts[1].requested_model, "new");
});

test("ambiguous delivery keeps the original configuration even if a retry is refused", async () => {
  const f = fixture(), tab = f.reload();
  f.respond(503, {error:"unavailable"});
  await assert.rejects(tab.send());
  Object.assign(f.bot, {template:"b", model:"new"});
  f.respond(409, {error:"conflict"});
  await assert.rejects(tab.send());
  f.respond(202, {task_id:1});
  await tab.send();
  assert.deepEqual(f.posts, Array(3).fill(f.posts[0]));
});
