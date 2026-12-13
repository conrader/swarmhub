// Run with Node and Playwright's Chromium. All HTTP traffic ends in this fixture.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");
const browser = await chromium.launch({executablePath:process.env.CHROMIUM || undefined});
const page = await browser.newPage({serviceWorkers:"block"});
page.setDefaultTimeout(8000);
const web = name => readFile(new URL("../web/" + name, import.meta.url), "utf8");
const scripts = ["profiles.js","roster-sections.js","reactions.js","workspace.js","direct-threads.js"];
const html = (await web("index.html")).replace(/<script src="\/([^"]+)"[^>]*><\/script>/g,
  (tag, name) => scripts.includes(name) ? tag : "");
const errors = [], posts = [], tasks = new Map();
page.on("pageerror", error => { console.error(error); errors.push(error); });
let generation = 1, offline = false;
const base = process.argv[2] || "https://queue.test";
const real = /^http:\/\/127\.0\.0\.1:\d+$/.test(base);
assert.ok(real || base === "https://queue.test");
const original = {kind:"reply",id:Number(process.argv[3] || 9),text:"original",at_ms:42,state:"received"};
const path = "/api/bots/alpha-id/messages";
const session = n => ({core:n === 1 ? "core" : "core"+n,address:"t"+n,created_ms:n === 1 ? 42 : n,template:"fixture"});
await page.route("**/*", async route => {
  const request = route.request();
  const url = new URL(request.url());
  if (url.origin !== base) return route.abort();
  const p = url.pathname;
  if (p === "/") return route.fulfill({contentType:"text/html", body:html});
  if (scripts.includes(p.slice(1))) return route.fulfill({contentType:"text/javascript", body:await web(p.slice(1))});
  const respond = (json, status = 200) => route.fulfill({status,json});
  if (offline) return route.abort();
  const live = session(generation);
  if (p === "/api/workspace") return respond({core:live.core,templates:[],attachments:true,version:"fixture",
    async_message_ingest:true,message_idempotency:true,bot_message_queue:true,
    bot_targets:[{id:"alpha-id",agent_name:"alpha",template:"fixture",model:"model"+generation}],
    agents:[...(generation === 2 ? [] : [{...live,state:"live",name:"alpha",bot:"alpha-id",status:{state:"blocked"}}]),
            {address:"solo",created_ms:5,name:"solo",state:"live"}]});
  if (p === "/api/profiles") return respond([{id:1,name:"Alpha",runtime_name:"alpha",hidden:false,
    sessions:generation === 3 ? [live,session(1)] : [session(1)]}]);
  if (p === "/api/roster-sections") return respond([]);
  if (p.endsWith("/output")) return respond({text:""});
  if (p.endsWith("/draft")) return respond({draft:null});
  if (p.startsWith("/api/history/")) return respond({items:[original],original});
  if (real && p.startsWith(path + "/") && !p.endsWith("/with-files")) return route.continue();
  if (p.startsWith(path + "/by-client/")) {
    const task = tasks.get(p.split("/").at(-1));
    return task ? respond(task) : respond({},404);
  }
  if (p === path || p === path + "/with-files") {
    const data = request.postDataBuffer().toString();
    const multipart = p.endsWith("/with-files");
    const body = JSON.parse(multipart ? data.split("\r\n\r\n")[1].split("\r\n")[0] : data);
    posts.push({p,body,data});
    const response = real ? await route.fetch() : null;
    if (response && response.status() !== 202) {
      console.error("Admission failed", response.status(), await response.text());
      return route.fulfill({response});
    }
    const task = real ? await response.json() : {task_id:40 + posts.length,queued:true,state:"pending"};
    tasks.set(body.client_message_id,task);
    if (posts.length === 1) { offline = true; return route.abort(); }
    return respond(task,202);
  }
  if (p === path + "/41/cancel") {
    tasks.values().next().value.state = "not_sent";
    return respond({cancelled:true});
  }
  if (p.startsWith(path + "/")) return respond([...tasks.values()].find(t => p === path + "/" + t.task_id));
  if (p === "/api/agents/solo/5/messages") {
    posts.push({p,body:request.postDataJSON()});
    return respond({task_id:60},202);
  }
  return respond({},404);
});
try {
  await page.addInitScript(() => sessionStorage.setItem("swarmhub-token","test-token"));
  await page.goto(base);
  await page.click(".direct-reply");
  await page.fill("#task","with a file");
  await page.setInputFiles("#attachment-picker",{name:"fixture.txt",mimeType:"text/plain",buffer:Buffer.from("fixture bytes")});
  await page.click("#send");
  await page.waitForSelector("#composer-error");
  assert.equal(posts[0].p,path + "/with-files");
  assert.match(posts[0].data,/fixture bytes/);
  assert.deepEqual(posts[0].body.reply_to,{id:original.id,core:"core"});
  assert.equal(posts[0].body.requested_model,"model1");
  assert.ok(posts[0].body.client_message_id);
  generation = 2;
  offline = false;
  await page.reload();
  await page.waitForSelector("#queued-tasks button");
  assert.equal(await page.inputValue("#task"),"");
  assert.equal(posts.length,1);
  await page.click("#queued-tasks button");
  await page.waitForSelector("#queued-tasks",{state:"hidden"});
  await page.fill("#task","between launches");
  await page.click("#send");
  await page.waitForFunction(() => document.getElementById("task").value === "");
  assert.equal(posts[1].body.requested_model,"model2");
  // Reject a send after navigation while the originating bot has no launch.
  const failed = new Promise(resolve => page.route(base + path, resolve, {times:1}));
  await page.fill("#task","delayed rejection");
  await page.click("#send");
  const pending = await failed;
  await page.click('[data-key="solo/5"]');
  await pending.fulfill({status:409,json:{error:"Rejected fixture"}});
  await page.waitForFunction(() => document.getElementById("notice").textContent === "alpha: Rejected fixture");
  generation = 3;
  await page.reload();
  await page.waitForSelector("#profile-session option[value='core/t1/42']", {state:"attached"});
  await page.locator("#profile-session").evaluate(field => {
    field.value = "core/t1/42";
    field.dispatchEvent(new Event("change"));
  });
  await page.click(".thread-open");
  await page.fill("#direct-thread-text","thread follow-up");
  await page.click("#direct-thread-send");
  await page.waitForFunction(() => document.getElementById("direct-thread-text").value === "");
  assert.equal(posts[2].p,path);
  assert.equal(posts[2].body.requested_model,"model3");
  assert.deepEqual(posts[2].body.reply_to,{id:original.id,core:"core"});
  await page.click("#direct-thread-close");
  await page.click('[data-key="solo/5"]');
  await page.fill("#task","standalone");
  await page.click("#send");
  await page.waitForFunction(() => document.getElementById("task").value === "");
  assert.equal(posts[3].p,"/api/agents/solo/5/messages");
  assert.equal(posts[3].body.expected_core,"core3");
  assert.equal(new Set(posts.map(row => row.body.client_message_id)).size,4);
  if (!real) {
    generation = 1;
    const seed = async competing => {
      await page.evaluate(({competing,original}) => {
        const rows = [["direct:" + JSON.stringify(["core","t1/42"]),
          {text:"old draft",reply:{id:original.id,text:original.text},files:["old.txt"]}]];
        if (competing) rows.push(["direct:" + JSON.stringify(["bot","alpha-id"]),{text:"new draft"}]);
        sessionStorage.setItem("swarmhub-tab-drafts-v1",JSON.stringify(rows));
      }, {competing,original});
      await page.reload();
      await page.waitForSelector(".direct-reply");
    };
    await seed(true);
    assert.equal(await page.inputValue("#task"),"new draft");
    assert.equal(await page.evaluate(() => readTabDraft("direct",JSON.stringify(["core","t1/42"]))?.text),"old draft");
    await seed(false);
    assert.equal(await page.inputValue("#task"),"old draft");
    assert.deepEqual(await page.evaluate(() => [replyDraft()?.core,replyDraft()?.id,fileDraft().missing]),["core",original.id,["old.txt"]]);
    await page.evaluate(() => { clearDirect(draftKey()); renderState(); });
    await page.fill("#task","same message");
    await page.evaluate(() => queueDirectFiles([new File(["abc"],"same.txt",{lastModified:1})]));
    await page.route(base + path + "/with-files", route => route.abort(), {times:1});
    await page.click("#send");
    await page.waitForSelector("#composer-error");
    const prior = await page.evaluate(() => {
      document.querySelector('[aria-label="Remove same.txt"]').click();
      queueDirectFiles([new File(["xyz"],"same.txt",{lastModified:1})]);
      return readTabDraft("submission",draftKey());
    });
    tasks.set(prior.id,{task_id:99,state:"pending"});
    await page.evaluate(() => refreshBotReceipts());
    await page.waitForFunction(() => !readTabDraft("submission",draftKey()));
    assert.equal(await page.evaluate(() => fileDraft().files[0]?.text()),"xyz");
    assert.equal(await page.inputValue("#task"),"same message");
  }
  assert.deepEqual(errors,[]);
  console.log("PASS blocked upload, lost ACK, reload, cancellation, absent launch, model change, thread and standalone");
} finally { await browser.close(); }
