# Mac Chrome as a bot's browser — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The bot that holds a server's Browser Box can switch its browser to Konrad's own Chrome on his Mac, through a small SwarmHub extension that connects straight to the server, with the same Playwright MCP tools as the box.

**Architecture:** A Manifest V3 extension keeps one WebSocket to `wss://<server>/api/browser-chrome/socket` (paired token in the first message) and drives only the tabs of its "SwarmHub · <bot>" tab group with `chrome.debugger`. On the bridge, a new `browser_box::chrome` module holds the pairing, the extension's connection (`Link`), and a CDP shim that looks like a whole browser (HTTP `/json/version` plus a browser WebSocket) on a unix socket, `<data>/browser-chrome/cdp.sock`. In Chrome mode the relay starts the box image with `SWARMHUB_MODE=remote-chrome` as a per-session `run -i` container (no network, Chrome/Xvfb/VNC not started): its Playwright MCP talks stdio to the relay and CDP to `127.0.0.1:9222`, which socat forwards to the mounted `cdp.sock`.

**Tech Stack:** Rust (axum 0.8 with `ws`, tokio, tokio-tungstenite 0.29, rusqlite, sha2, ring), bash and socat in the existing box image, `@playwright/mcp@0.0.86` (unchanged), plain-JS MV3 extension (no bundler) tested with `node --test` (Node 22 on the mini), SwiftUI app with Swift Testing.

**Spec:** `docs/superpowers/specs/2026-12-05-mac-chrome-browser-design.md` (approved). Style and the relay it extends: `docs/superpowers/plans/2026-12-02-browser-box-1-box-and-tool.md`.

## Global Constraints

- Builds and tests never run on the MacBook. Every command below goes through `mbuild` from the worktree root (`/Users/konradsierzputowski/swarmhub-chrome-browser`); Rust: `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml <filter>`; Swift: `mbuild swift build --build-tests`, `mbuild swift test --no-parallel --filter <Suite>`; JS: `mbuild node --test <dir>` (Node v22 is at `/usr/local/bin/node` on the mini, on mbuild's PATH; `npm`/`npx` are in `$HOME/.local/node/bin`, which is not).
- Only the holder bot (`browser_box::holder`, `/api/browser-box/bot`) may use Chrome mode; one paired Chrome per server; pairing again replaces the old one.
- The tool list stays the relay's (`tools.json`, `NOT_OFFERED` = `browser_run_code_unsafe` hidden, `browser_take_back` added). Same `@playwright/mcp@0.0.86`, same `--caps vision`.
- `secrets.rs` keeps running on every line in both modes; nothing extra masks Konrad's Chrome passwords (accepted gap, Konrad 2026-12-05).
- Mode lives in its own `bot_state` key, `browser_mode:<bot id>` = `box` | `chrome`; missing or unknown reads as `box`. No new field in `Settings` (neither `bots::Settings` nor `browser_box::Settings`) or in trigger config.
- Pairing code: one-time, 10 minutes, one use. Token: 256-bit (64 hex), only its SHA-256 is stored (`bot_state` key `browser_chrome_pairing`). Pairing completes only after the person's Allow in the app.
- Socket auth: the route accepts only `Origin: chrome-extension://<EXTENSION_ID>` (pinned via the manifest `key`), only on a Host in `SWARMHUB_REMOTE_HOSTS` (served over TLS by `tailscale serve`) or loopback, and authenticates by the first message. The token is never in a URL. The extension refuses a non-`https` server address except `localhost`/`127.0.0.1`.
- Extension permissions exactly: `debugger`, `tabs`, `tabGroups`, `storage`, `alarms`. `minimum_chrome_version` `"116"`. Keepalive every 20 s. `chrome.debugger.attach` only on tabs in the bot's group.
- Fixed texts: offline `Konrad's Chrome isn't connected (open Chrome on the Mac).`; upload `browser_file_upload is not available in Konrad's Chrome yet.`; pairing card `Pair Chrome on <Mac> with <bot>?`; tab group title `SwarmHub · <bot name>`.
- No silent fallback from Chrome mode to the box.
- New routes are additive; the app hides the Chrome option when `GET /api/browser-chrome` answers 404.
- Port Microsoft's Playwright MCP Bridge relay logic (Apache-2.0; `microsoft/playwright-mcp` `extension/` and its server side `cdpRelay.ts`, now `packages/playwright/src/mcp/extension/cdpRelay.ts` in `microsoft/playwright`) with attribution: a header comment in each ported file and an entry in `THIRD-PARTY-NOTICES.md`; the extension folder ships `LICENSE-playwright-mcp.txt` (Apache-2.0 text).
- The server never runs git and never deletes in agent repos. The image change needs `publish.sh`; ask Konrad before running it (it pushes to the registry).

## Review Focus

1. **The Mac sleeps or Chrome quits in the middle of a tool call.** Expected: the call answers `Konrad's Chrome disconnected during this call; try again.` within 30 s (not a hang), the CDP client is closed, and the next call after Chrome reconnects works without restarting the agent (shim test `extension_drop_fails_pending_and_closes_client` in Task 3; relay test `chrome_drop_mid_call_then_next_call_works` in Task 6).
2. **Konrad closes the bot's last tab, or drags a tab out of the group.** Expected: that tab is detached at once and Playwright gets `Target.detachedFromTarget`; the next `browser_navigate` opens a new tab in the group (extension test `tab_leaving_the_group_is_detached`, Task 7; shim test `detach_event_becomes_detached_from_target`, Task 3).
3. **Konrad's other tabs (mail, bank).** Expected: never attached, never listed, their events never forwarded, even when active or when Playwright asks `Target.setAutoAttach`/`createTarget`; a `cdp` command naming a tab outside the group is refused (extension test `never_attaches_outside_the_group`, Task 7; end-to-end assertion on a "Bank" tab, Task 8).
4. **The person switches mode while a call runs, or sets Chrome mode while Chrome is offline.** Expected: the in-flight call ends with the relay's `STOPPED`, the next call uses the new mode and replays `initialize`; offline answers the fixed offline text and never starts the box (relay tests `mode_switch_restarts_the_session`, `chrome_offline_never_falls_back`, Task 6).
5. **A code used twice, an expired code, a second pairing.** Expected: the second use and the expired code are refused with `This pairing code is not valid any more. Ask for a new one in the SwarmHub app.`; a new pairing revokes the old token and closes the old socket; a Deny closes the waiting socket (pairing tests in Tasks 1 and 2).

---

## File Structure

- Create `HerdrWorkspace/src/browser_box/chrome.rs` — `Mode` and its `bot_state` key, texts, `EXTENSION_ID`, `Link` (the one extension connection: state, calls, events).
- Create `HerdrWorkspace/src/browser_box/chrome/pairing.rs` — codes (memory), tokens (hash in `bot_state`).
- Create `HerdrWorkspace/src/browser_box/chrome/socket.rs` — the extension's WebSocket: first message, pairing wait, call/event pump.
- Create `HerdrWorkspace/src/browser_box/chrome/routes.rs` — the app's routes and the socket route.
- Create `HerdrWorkspace/src/browser_box/chrome/shim.rs` — pure CDP state machine (browser-level emulation over per-tab sessions).
- Create `HerdrWorkspace/src/browser_box/chrome/endpoint.rs` — `cdp.sock`: `/json/version` and the browser WebSocket, wired to `Shim` and `Link`.
- Tests: `chrome/{pairing,routes,shim,endpoint}_tests.rs`, `chrome/e2e_tests.rs` (`#[path]` modules, as `relay_tests.rs`).
- Modify `HerdrWorkspace/src/browser_box.rs` (module, `Boxes.chrome`, `Boxes.mode_of`, `start_serving`), `browser_box/relay.rs` (Chrome-mode upstream), `browser_box/runtime.rs` + `resources.rs` (`chrome_name`, `run_chrome_tool`, `spawn`), `browser_box/setup.rs` (`stop_all` covers the chrome role), `HerdrWorkspace/src/main.rs` (`local_browser` exemption, routes), `HerdrWorkspace/browser-box/box-init.sh` (mode switch), `THIRD-PARTY-NOTICES.md`.
- Create `Resources/ChromeExtension/{manifest.json,background.js,link.js,tabs.js,deny.js,popup.html,popup.js,INSTALL.txt,LICENSE-playwright-mcp.txt}`; tests in `Tests/ChromeExtension/*.test.mjs` with `Tests/ChromeExtension/fake-chrome.mjs`, plus `Tests/ChromeExtension/cdp-chrome.mjs` (a `chrome.*` backed by a real Chromium's CDP, for Task 8).
- Create `Sources/AgentApp/Backends/HerdrBrowserChrome.swift`, `Sources/AgentApp/Views/BrowserChromeViews.swift`, `Tests/AgentAppTests/BrowserChromeTests.swift`; modify `Sources/AgentApp/Views/BrowserBoxViews.swift` (`BrowserBoxContent`), `Package.swift`, `scripts/build.sh`, `scripts/package-release.sh`, `scripts/release-preflight.sh`.

---

### Task 1: Mode key and pairing store

**Files:**
- Create: `HerdrWorkspace/src/browser_box/chrome.rs` (mode part), `HerdrWorkspace/src/browser_box/chrome/pairing.rs`, `HerdrWorkspace/src/browser_box/chrome/pairing_tests.rs`
- Modify: `HerdrWorkspace/src/browser_box.rs` (`pub(crate) mod chrome;`)

**Interfaces:**
- Produces in `chrome`:
  - `#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub(crate) enum Mode { Box, Chrome }`
  - `pub(crate) fn mode(db: &rusqlite::Connection, bot: &str) -> rusqlite::Result<Mode>` — key `browser_mode:<bot>`; missing or other value → `Mode::Box`.
  - `pub(crate) fn set_mode(db: &rusqlite::Connection, bot: &str, mode: Mode) -> rusqlite::Result<()>` — upsert as `alerts::set` does.
  - `pub(crate) type ModeOf = Arc<dyn Fn(&str) -> Mode + Send + Sync>;`
  - Texts: `NOT_CONNECTED`, `DISCONNECTED = "Konrad's Chrome disconnected during this call; try again."`, `NO_UPLOAD`, `CHROME_PAUSED = "Konrad paused you in his Chrome. Wait, or ask him to switch Pause off."`, `UNPAUSE_ASKED = "Konrad was asked in the SwarmHub app to switch Pause off in Chrome. Wait for him."`, `CODE_INVALID = "This pairing code is not valid any more. Ask for a new one in the SwarmHub app."`.
- Produces in `chrome::pairing`:
  - `#[derive(Default)] pub(crate) struct Codes` with `fn issue(&self, now_ms: i64) -> (String, i64)` (code `XXXX-XXXX`, 8 chars of `0123456789ABCDEFGHJKMNPQRSTVWXYZ` from `ring::rand::SystemRandom`; expiry `now_ms + 600_000`; replaces any earlier unused code) and `fn take(&self, code: &str, now_ms: i64) -> bool` (case-insensitive, dash optional, constant-time compare, single use, refused at or after expiry).
  - `#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)] pub(crate) struct Paired { pub mac: String, pub bot: String, pub paired_ms: i64 }`
  - `pub(crate) fn pair(db, mac: &str, bot: &str) -> rusqlite::Result<String>` — returns the 64-hex token; stores `{"token_sha256","mac","bot","paired_ms"}` under `browser_chrome_pairing`, replacing any earlier pairing.
  - `pub(crate) fn check(db, token: &str) -> rusqlite::Result<Option<Paired>>` — constant-time compare of hex SHA-256 (`sha2`).
  - `pub(crate) fn paired(db) -> rusqlite::Result<Option<Paired>>`, `pub(crate) fn unpair(db) -> rusqlite::Result<()>`.

- [ ] **Step 1: Write the failing tests** in `pairing_tests.rs` (use `crate::bots::testing::journal(&["ana"])` for a db):

```rust
#[test] fn mode_defaults_to_box_and_is_per_bot()   // mode(db,"a")==Box; set_mode(a,Chrome); mode(a)==Chrome, mode(b)==Box; raw value "tv" reads Box
#[test] fn mode_is_not_in_settings()                 // after set_mode, bot_state row 'settings' unchanged (None before, None after) and no browser-box.json written
#[test] fn a_code_is_used_once()                     // (c,_)=issue(0); take(&c,1)==true; take(&c,2)==false
#[test] fn a_code_expires_after_ten_minutes()        // issue(0); take(c, 599_999)==true on a fresh code; take(c2, 600_000)==false
#[test] fn a_new_code_replaces_the_old()             // c1=issue(0); c2=issue(1); take(c1)==false; take(c2)==true
#[test] fn codes_ignore_case_and_dash()              // take(&c.to_lowercase().replace('-',""), 1)==true
#[test] fn a_token_is_stored_only_as_its_hash()     // t=pair(db,"Mac","ana"); t.len()==64; bot_state value contains hex sha256(t) and not t; check(t)==Some(Paired{mac:"Mac",..})
#[test] fn pairing_again_revokes_the_old_token()     // t1=pair; t2=pair; check(t1)==None; check(t2).is_some()
#[test] fn unpair_revokes()                          // pair; unpair; check(t)==None; paired()==None
```

- [ ] **Step 2: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml browser_box::chrome::pairing` — expected FAIL (module missing).
- [ ] **Step 3: Implement** the interfaces above. Codes live only in memory (`Mutex<Option<(String, i64)>>`).
- [ ] **Step 4: Run** the same command — expected PASS.
- [ ] **Step 5: Commit** `git add HerdrWorkspace/src/browser_box.rs HerdrWorkspace/src/browser_box/chrome.rs HerdrWorkspace/src/browser_box/chrome/ && git commit -m "Chrome browser: mode key and pairing store"`

---

### Task 2: The extension's socket, the app's routes, the Origin exemption

**Files:**
- Create: `HerdrWorkspace/src/browser_box/chrome/socket.rs`, `chrome/routes.rs`, `chrome/routes_tests.rs`
- Modify: `HerdrWorkspace/src/browser_box/chrome.rs` (`Link`), `HerdrWorkspace/src/browser_box.rs` (`Boxes { chrome: Arc<chrome::Link>, mode_of: OnceLock<chrome::ModeOf> }`, `routes()` merges `chrome::routes::routes()`), `HerdrWorkspace/src/main.rs` (`local_browser`)

**Interfaces:**
- Wire protocol (JSON text frames, ≤ 4 MiB each; the extension in Task 7 speaks it):
  - Extension first message within 10 s: `{"type":"hello","token":"<64 hex>","version":"<ext version>"}` or `{"type":"pair","code":"XXXX-XXXX","mac":"<name ≤ 64 chars>"}`.
  - Server answers: `{"type":"welcome","bot":"<holder name>","group":"SwarmHub · <holder name>"}`, `{"type":"paired","token":"…","bot":…,"group":…}` (then the session goes on as after `welcome`), `{"type":"waiting"}` (pairing waits for the person), or `{"type":"refused","reason":"…"}` and close.
  - Server → extension calls: `{"id":N,"method":"attach"|"detach"|"detachAll"|"createTab"|"closeTab"|"listTabs"|"cdp","params":{…}}`; answers `{"id":N,"result":…}` / `{"id":N,"error":"…"}`. `cdp` params: `{"tabId","sessionId"?,"method","params"}` (`sessionId` only for a child session). `attach` result: `{"targetId","url","title"}`. `listTabs` result: `[{"tabId","targetId","url","title","attached"}]` (group tabs only). Notification `{"method":"askUnpause","params":{"bot":"…"}}`.
  - Extension → server events: `{"event":"cdp","tabId","sessionId"?,"method","params"}`, `{"event":"tabAdded","tabId","url","title"}`, `{"event":"tabRemoved","tabId"}`, `{"event":"detached","tabId","reason"}`, `{"event":"state","paused":bool,"attached":n}`, `{"event":"ping"}` (every 20 s; the server closes after 60 s of silence).
- `Link` (one per server, in `Boxes.chrome`):
  - `pub(crate) fn status(&self) -> LinkStatus` (`connected: bool, paused: bool, paused_since_ms: Option<i64>, attached: usize`)
  - `pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, String>` — 30 s timeout; `Err(NOT_CONNECTED)` when no socket; `Err(DISCONNECTED)` for calls pending when the socket drops.
  - `pub(crate) fn events(&self) -> tokio::sync::broadcast::Receiver<Value>` — extension events, plus a synthetic `{"event":"gone"}` when the socket drops.
  - `pub(crate) fn ask_unpause(&self, bot_name: &str)` — keeps note `"<bot> asks you to switch Pause off in Chrome."` for status, sends `askUnpause`; the note clears when `state.paused` becomes false.
  - `pub(crate) fn kick(&self)` — closes the current socket (unpair, re-pair).
  - Pairing requests: `fn request_pairing(&self, mac, bot) -> (String /*16-hex id*/, oneshot::Receiver<bool>)`, `fn answer_pairing(&self, id: &str, allow: bool) -> bool`; at most one waiting request (a newer one denies the older).
  - A newer authenticated socket replaces the older one (the older is closed).
- Routes (all need the workspace token except the socket):
  - `GET /api/browser-chrome` → `{"mode","bot","paired":{"mac","paired_ms"}|null,"connected","paused","attached","pairing_request":{"id","mac","bot"}|null,"unpause_asked":str|null,"addresses":["https://<SWARMHUB_REMOTE_HOSTS entry>",…],"extension_id"}`
  - `POST /api/browser-chrome/mode` `{"mode":"box"|"chrome"}` → status; 409 `{"error"}` when there is no holder.
  - `POST /api/browser-chrome/code` → `{"code","expires_ms"}`.
  - `POST /api/browser-chrome/pairing/{id}` `{"allow":bool}` → 202, or 409 when nothing waits under that id.
  - `POST /api/browser-chrome/unpair` → status (token revoked, socket kicked).
  - `GET /api/browser-chrome/socket` — WebSocket upgrade.
- `main.rs`: `fn chrome_extension_socket(method: &Method, path: &str, headers: &HeaderMap, port: u16, hosts: &[String]) -> bool` — GET, path exactly `/api/browser-chrome/socket`, `Origin == "chrome-extension://" + chrome::EXTENSION_ID`, Host in `hosts` or `local_host`. `local_browser` lets such a request through without `Authorization` and before the `forwarded`/`same_origin` checks; nothing else changes.
- `EXTENSION_ID` is fixed in Task 7; until then use `"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"` and leave a `// Task 7` note.

- [ ] **Step 1: Write the failing tests.** In `routes_tests.rs` (rig as in `browser_box/routes_tests.rs`: `crate::workspace_router` on a loopback port, `tokio_tungstenite` client with an `Origin` header):

```rust
#[tokio::test] async fn socket_refuses_a_page_origin()          // Origin http://evil.test -> 403 on upgrade
#[tokio::test] async fn socket_refuses_another_extension()      // chrome-extension://bbbb… -> 403
#[tokio::test] async fn socket_refuses_an_unconfigured_host()   // Host other.ts.net, not in hosts -> 403
#[tokio::test] async fn socket_refuses_a_bad_token()            // hello with 64×"0" -> {"type":"refused"} then close; status.connected==false
#[tokio::test] async fn hello_with_a_token_connects()           // pair() directly; hello -> welcome {"group":"SwarmHub · ana"}; GET status connected==true
#[tokio::test] async fn pairing_waits_for_allow()               // POST code; socket pair -> {"type":"waiting"}; GET status.pairing_request.mac=="Konrad's Mac"; POST pairing/{id} allow -> socket gets {"type":"paired"} with 64-hex token; check(token).is_some()
#[tokio::test] async fn deny_closes_the_pairing_socket()        // … allow:false -> {"type":"refused"}; paired()==None
#[tokio::test] async fn a_used_code_is_refused()                // second pair with same code -> refused, reason == CODE_INVALID
#[tokio::test] async fn pairing_again_kicks_the_old_socket()    // socket A connected; pair B allowed -> A closed; A's token refused on reconnect
#[tokio::test] async fn unpair_closes_the_socket()              // POST unpair -> socket closed, status.paired==null
#[tokio::test] async fn routes_need_the_token()                 // GET /api/browser-chrome without bearer -> 401
#[tokio::test] async fn mode_route_sets_the_key()               // POST mode chrome -> mode(db, holder)==Chrome; {"mode":"tv"} -> 422
#[tokio::test] async fn call_times_out_and_drop_fails_pending() // Link::call with a silent socket -> Err after 30 s (tokio::time::pause); drop socket -> Err(DISCONNECTED)
#[tokio::test] async fn silence_closes_after_sixty_seconds()    // no ping for 60 s (paused time) -> closed
```

In `main.rs` tests: `#[test] fn chrome_extension_socket_needs_the_pinned_origin_and_host()` — the four refusals above plus a pass for Host `myserver.example.ts.net` and for `127.0.0.1:<port>`.

- [ ] **Step 2: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml browser_box::chrome` and `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml chrome_extension_socket` — expected FAIL.
- [ ] **Step 3: Implement** `Link`, `socket.rs` (axum `WebSocketUpgrade`, `max_message_size(4 MiB)`; pairing waits until the code's expiry for the person), `routes.rs`, the `local_browser` branch. Holder from `browser_box::holder`; the pairing records the holder's id and name. Never log a token or code.
- [ ] **Step 4: Run** both commands — expected PASS. Then `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml -- remote_client ssh_forward chrome_extension_socket` — expected PASS (unchanged behaviour).
- [ ] **Step 5: Commit** `git commit -am "Chrome browser: extension socket, pairing with the person's Allow, app routes"` (add the new files first).

---

### Task 3: The CDP shim (state machine)

**Files:**
- Create: `HerdrWorkspace/src/browser_box/chrome/shim.rs`, `chrome/shim_tests.rs`
- Modify: `THIRD-PARTY-NOTICES.md` (section "Playwright MCP Bridge relay": source URLs above, Apache-2.0, "logic ported to `HerdrWorkspace/src/browser_box/chrome/shim.rs` and `Resources/ChromeExtension/`")

**Interfaces:**
- Pure, no IO: `pub(crate) struct Shim` with
  - `pub(crate) fn new(product: &str) -> Self`
  - `pub(crate) fn from_client(&mut self, message: Value) -> Vec<Action>`
  - `pub(crate) fn from_extension(&mut self, reply: Reply) -> Vec<Action>` where `pub(crate) enum Reply { Result { token: u64, value: Result<Value, String> }, Event(Value) }`
  - `pub(crate) enum Action { Client(Value), Extension { token: u64, method: String, params: Value }, Notify(String, Value) }` — `Extension` is a `Link::call` whose answer comes back as `Reply::Result { token }`.
- Sessions: page session id `tab-<tabId>`; child sessions (iframes, workers; Chrome 125+) keep Chrome's own id and map to their tab.
- Browser-level methods answered by the shim (no `sessionId`): `Browser.getVersion` (`protocolVersion "1.3"`, `product`), `Browser.setDownloadBehavior` `{}` (downloads stay in the Mac's Downloads folder), `Browser.getWindowForTarget` `{"windowId":1,"bounds":{"windowState":"normal"}}`, `Browser.setWindowBounds` `{}`, `Browser.grantPermissions`/`resetPermissions` `{}`, `Target.setDiscoverTargets` `{}`, `Target.getBrowserContexts` `{"browserContextIds":[]}`, `Target.getTargetInfo` (browser target), `Target.setAutoAttach` (→ `listTabs`, `attach` each, `Target.attachedToTarget` with `waitingForDebugger:false`, `type:"page"`), `Target.createTarget` (→ `createTab {url}`, `attach`, `attachedToTarget`, answer `{targetId}`), `Target.closeTarget` (→ `closeTab`, `detachedFromTarget`, `targetDestroyed`, `{success:true}`), `Target.attachToTarget` (existing session id). `Browser.close`, `Browser.crash`, `Target.createBrowserContext`, `Target.disposeBrowserContext` and any other unknown browser-level method → CDP error `-32601` `"<method> is not available in Konrad's Chrome"`.
- Session methods → `cdp` call; result/error passed back with the client's id and session.
- Events: `cdp` → `{method, params, sessionId}`; `detached` and `tabRemoved` → `Target.detachedFromTarget` + `Target.targetDestroyed`; `tabAdded` (popups and dragged-in tabs) → attach and `attachedToTarget` when auto-attach is on; `gone` → error every pending client request with `DISCONNECTED` and `Notify("close")`.
- Port the per-target bookkeeping from `cdpRelay.ts`; keep its header comment with attribution.

- [ ] **Step 1: Write the failing tests** (drive `Shim` with JSON; assert the `Action`s):

```rust
#[test] fn get_version_is_answered_locally()
#[test] fn auto_attach_attaches_every_group_tab()            // listTabs → [1,2]; two attach; two attachedToTarget sessionId "tab-1","tab-2"; then {} to the client's id
#[test] fn session_command_goes_to_its_tab()                  // {"id":7,"sessionId":"tab-1","method":"Page.navigate"} → Extension cdp {tabId:1}; Reply result → {"id":7,"sessionId":"tab-1","result":…}
#[test] fn child_session_is_routed_to_its_tab()               // event Target.attachedToTarget on tab-1 with sessionId "C1"; client command sessionId "C1" → cdp {tabId:1, sessionId:"C1"}
#[test] fn create_target_opens_a_group_tab()
#[test] fn close_target_closes_and_reports()
#[test] fn popup_joins_as_a_new_page()                        // tabAdded {tabId:3} after setAutoAttach → attach 3 → attachedToTarget
#[test] fn detach_event_becomes_detached_from_target()
#[test] fn browser_close_is_refused()                         // -32601, message names the method
#[test] fn download_behavior_is_answered_locally()
#[test] fn extension_error_reaches_the_client_as_cdp_error()
#[test] fn extension_drop_fails_pending_and_closes_client()   // pending id 9; Event {"event":"gone"} → error DISCONNECTED for 9, Notify("close")
```

- [ ] **Step 2: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml browser_box::chrome::shim` — expected FAIL.
- [ ] **Step 3: Implement** `shim.rs`.
- [ ] **Step 4: Run** the same — expected PASS.
- [ ] **Step 5: Commit** `git add … && git commit -m "Chrome browser: CDP shim emulating a browser over per-tab sessions (after Playwright MCP Bridge, Apache-2.0)"`

---

### Task 4: The shim's endpoint on `cdp.sock`

**Files:**
- Create: `HerdrWorkspace/src/browser_box/chrome/endpoint.rs`, `chrome/endpoint_tests.rs`
- Modify: `HerdrWorkspace/src/browser_box.rs` (`start_serving` calls `chrome::endpoint::listen`)

**Interfaces:**
- `pub(crate) fn socket_dir(data: &Path) -> PathBuf` = `<data>/browser-chrome` (mode 0711); `pub(crate) fn socket_path(data: &Path) -> PathBuf` = `…/cdp.sock` (mode 0666 after bind; the directory's parent, the data folder, stays private on the host).
- `pub(crate) fn listen(data: &Path, link: Arc<Link>) -> io::Result<()>` — removes a stale socket as `relay::listen` does, serves an axum router with `axum::serve` on `tokio::net::UnixListener`:
  - `GET /json/version` and `/json/version/` → `{"Browser":"Chrome/<ver>","Protocol-Version":"1.3","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/swarmhub"}` (Chrome version from the extension's hello, `"Chrome/0"` until known).
  - `GET /json/list`, `/json` → `[]`.
  - `GET /devtools/browser/swarmhub` → WebSocket: one `Shim` per connection, `Action::Extension` → `link.call(...)` spawned, results fed back as `Reply::Result`; `link.events()` fed as `Reply::Event`. One client at a time: a new connection closes the older one. When the client closes, send `detachAll` to the extension.
  - Any request while the extension is offline: `/json/version` still answers; the WebSocket closes at once with reason `NOT_CONNECTED`.

- [ ] **Step 1: Write the failing tests** (a fake extension: a `Link` fed by a test socket pair from Task 2's helpers; client: `tokio_tungstenite::client_async` over `UnixStream`; HTTP: a raw `GET /json/version HTTP/1.1` over `UnixStream`):

```rust
#[tokio::test] async fn json_version_names_the_browser_socket()
#[tokio::test] async fn browser_socket_round_trips_a_page_command()  // setAutoAttach then Runtime.evaluate on tab-1 reaches the fake extension and returns
#[tokio::test] async fn a_second_client_replaces_the_first()
#[tokio::test] async fn client_close_detaches_everything()            // fake extension sees {"method":"detachAll"}
#[tokio::test] async fn offline_extension_closes_the_socket_with_the_reason()
#[test] fn socket_modes()                                             // dir 0711, socket 0666
```

- [ ] **Step 2: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml browser_box::chrome::endpoint` — expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the same — expected PASS.
- [ ] **Step 5: Commit** `git commit -m "Chrome browser: /json/version and the browser WebSocket on cdp.sock"`

---

### Task 5: Remote-Chrome mode of the box image, and its container

**Files:**
- Modify: `HerdrWorkspace/browser-box/box-init.sh`, `HerdrWorkspace/src/browser_box/runtime.rs`, `runtime/resources.rs` (`chrome_name`), `HerdrWorkspace/src/browser_box/setup.rs` (`stop_all`), `HerdrWorkspace/src/browser_box/cleanup.rs` only if it lists roles by name
- Create: `HerdrWorkspace/browser-box/test/remote-chrome.test.mjs`, `HerdrWorkspace/tests/browser_chrome_socket_probe.sh`

**Interfaces:**
- `box-init.sh`: at the top, `if [ "${SWARMHUB_MODE:-}" = remote-chrome ]; then` — no Xauthority, Xvfb, Chrome, VNC or DevTools wait; `socat TCP-LISTEN:9222,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/run/swarmhub/cdp.sock &`; then `exec /usr/local/bin/playwright-mcp --caps vision --cdp-endpoint http://127.0.0.1:9222` on the container's stdio (stdin EOF ends it). Box mode below is unchanged.
- `Owner::chrome_name(&self) -> String` = `self.name("chrome")`, labels role `chrome`.
- `Runtime::run_chrome_tool(&self, owner: &Owner, image: &str, socket_dir: &Path) -> Vec<OsString>`: `run -i --rm --name <chrome_name> <labels chrome> --network none --memory 1g --cpus 1 --read-only --tmpfs /tmp:size=64m --tmpfs /home/browser:uid=10001,gid=10001,mode=0700,size=16m --cap-drop ALL --security-opt no-new-privileges --user 10001:10001 -e SWARMHUB_MODE=remote-chrome -v <socket_dir>:/run/swarmhub:ro <image>`.
- `Runtime::spawn(&self, args: Vec<OsString>) -> io::Result<tokio::process::Child>` — stdin/stdout piped, stderr null, `kill_on_drop(true)`, same Docker target selection and `TOKEN_ENV` removal as `exec`.
- `pub(crate) struct ChromeTool { child: Child, name: String, runtime: Runtime }` in `browser_box.rs`; `Drop` closes stdin first, then a spawned task waits 5 s and runs `rm -f <name>` (the CLI's death alone does not stop a `run -i` container).
- `Boxes::start_chrome_tool(self: &Arc<Self>, data: &Path, bot: &str) -> Result<(ChildStdin, ChildStdout, ChromeTool), String>` — same checks as `ensure` (switch on, `check_present`, `configured_runtime`, `image_ready`), `rm -f` a leftover `chrome_name` first, then spawn. Tests override it through `Boxes.chrome_spawn: OnceLock<ChromeSpawn>` where `pub(crate) type ChromeSpawn = Arc<dyn Fn(&Path /*cdp.sock*/) -> io::Result<Child> + Send + Sync>` (Task 8 uses it).
- `stop_all` and the start-up cleanup remove `role=chrome` containers like boxes.

- [ ] **Step 1: Write the failing tests.** Rust in `runtime.rs` tests: `#[test] fn chrome_tool_argv()` (exact flags above; no `-p`, no `--network` other than `none`, mount `:ro`); `#[tokio::test] async fn stop_all_removes_chrome_tools()` with `fake_cli`. Node: `remote-chrome.test.mjs` runs `bash box-init.sh` with `SWARMHUB_MODE=remote-chrome`, a fake `socat` and fake `playwright-mcp` first on `PATH` (each logs its argv to a temp file; `playwright-mcp` echoes stdin), and asserts: no `Xvfb`/`x11vnc`/`google-chrome-stable` was called, socat got `TCP-LISTEN:9222,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/run/swarmhub/cdp.sock`, playwright-mcp got `--caps vision --cdp-endpoint http://127.0.0.1:9222`, and a line written to stdin comes back. (`box-init.sh` calls `/usr/local/bin/playwright-mcp`; make that path `${PLAYWRIGHT_MCP:-/usr/local/bin/playwright-mcp}` so the test can point it at the fake.)
- [ ] **Step 2: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml -- chrome_tool stop_all_removes_chrome` and `mbuild node --test HerdrWorkspace/browser-box/test/` — expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both — expected PASS (the door tests stay green).
- [ ] **Step 5: Write the probe** `HerdrWorkspace/tests/browser_chrome_socket_probe.sh <image>`: binds a unix socket with `socat UNIX-LISTEN` in a temp dir (0711, socket 0666), runs `docker run --rm --network none --user 10001:10001 -v <dir>:/run/swarmhub:ro <image> socat - UNIX-CONNECT:/run/swarmhub/cdp.sock` and checks a line round-trips. It creates a container, so **ask Konrad which server to run it on** (the mini has no Docker; the target is DMT). If it fails on a runtime (Docker Desktop's VM file sharing does not pass sockets), Chrome mode on that runtime must answer `Konrad's Chrome needs Docker on Linux or OrbStack on this server.` from `start_chrome_tool`; add that branch and its test then.
- [ ] **Step 6: Commit** `git commit -m "Browser box image: remote-Chrome mode; per-session Playwright MCP container for Chrome"`. Publishing the image (`publish.sh`, new `IMAGE` digest) waits for Konrad's yes.

---

### Task 6: The relay in Chrome mode

**Files:**
- Modify: `HerdrWorkspace/src/browser_box/relay.rs`, `HerdrWorkspace/src/browser_box/relay_tests.rs`, `HerdrWorkspace/src/browser_box.rs` (`start_serving` sets `mode_of` from `history`)

**Interfaces:**
- Consumes: `chrome::{Mode, ModeOf, NOT_CONNECTED, DISCONNECTED, NO_UPLOAD, CHROME_PAUSED, UNPAUSE_ASKED}`, `Boxes.chrome: Arc<Link>` (`status`, `ask_unpause`), `Boxes::start_chrome_tool`.
- `Boxes::mode(&self, bot: &str) -> Mode` — `mode_of` unset → `Box`.
- `Upstream` becomes `{ write: Box<dyn AsyncWrite + Send + Unpin>, connection: u64, mode: Mode, last_call: Instant, _reader: Reader, _hold: UpstreamHold }` with `enum UpstreamHold { Box(ToolHeld), Chrome(ChromeTool) }` (not `Held`: that name is taken in `browser_box.rs`).
- In `from_client` for `tools/call` with an id, after the existing switch/holder checks:
  - `mode` read per call; an upstream of the other mode is dropped with `STOPPED` (its pending calls answered) and the next connect replays `initialize` — that is the restart on a mode switch.
  - Chrome mode: `browser_file_upload` → `tool_error(NO_UPLOAD)`; `!link.status().connected` → `tool_error(NOT_CONNECTED)` (never the box); paused → `take_over_chrome`.
- `fn take_over_chrome(&self, tool: &str) -> Option<…>`: paused and `tool == TAKE_BACK` → `link.ask_unpause(name)` and answer `UNPAUSE_ASKED`; paused and any other tool (screenshots included) → `tool_error(CHROME_PAUSED)`; not paused and `TAKE_BACK` → `NOT_TAKEN`; else `None`. Box mode keeps `take_over` unchanged.
- `reconnect` in Chrome mode uses `start_chrome_tool`; its stdout feeds `read_lines` like the TCP read half.
- A pending Chrome-mode call whose upstream closes is answered `DISCONNECTED` instead of `STOPPED`.
- Idle in Chrome mode: before handling a client line, an upstream whose `last_call` is over `IDLE` (15 min) old is dropped, so Chrome's "is debugging" bar goes away while the agent idles.

- [ ] **Step 1: Write the failing tests** in `relay_tests.rs` (extend `Rig`: `boxes.mode_of` set from a test `Mutex<Mode>`, `boxes.chrome_spawn` set to spawn `python3 -S` running the fixture MCP echo used by the fake box, `boxes.chrome` fed by a test `Link` whose connected/paused flags the test sets):

```rust
#[tokio::test] async fn chrome_offline_never_falls_back()        // mode Chrome, link offline: call → isError text == NOT_CONNECTED; rig.runs("ana")==0
#[tokio::test] async fn chrome_mode_uses_the_chrome_tool()        // link connected: echo call returns; chrome spawn count 1; no box create in log
#[tokio::test] async fn mode_switch_restarts_the_session()        // slow call in Box; switch to Chrome; next call → slow one answered STOPPED; box saw 1 initialize, chrome tool saw 1 replayed initialize
#[tokio::test] async fn upload_is_refused_in_chrome_mode()        // text == NO_UPLOAD; box mode unaffected
#[tokio::test] async fn paused_chrome_refuses_even_screenshots()  // browser_take_screenshot → CHROME_PAUSED
#[tokio::test] async fn take_back_asks_konrad_to_unpause()        // paused: browser_take_back → UNPAUSE_ASKED; link note == "Ana asks you to switch Pause off in Chrome."
#[tokio::test] async fn chrome_drop_mid_call_then_next_call_works() // kill the chrome tool mid-call → DISCONNECTED; next call spawns again and succeeds
#[tokio::test(start_paused = true)] async fn chrome_upstream_is_dropped_after_idle() // advance 15 min + 1 s; next call spawns a new tool
#[tokio::test] async fn tools_list_is_the_same_in_both_modes()    // browser_run_code_unsafe absent, browser_take_back present
```

- [ ] **Step 2: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml browser_box::relay` — expected FAIL (new tests), existing ones still compile.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `mbuild cargo test --manifest-path HerdrWorkspace/Cargo.toml browser_box` — expected PASS (all box tests too).
- [ ] **Step 5: Commit** `git commit -am "Relay: Chrome mode with its own upstream, mode switch restarts the session, no fallback"`

---

### Task 7: The extension

**Files:**
- Create: `Resources/ChromeExtension/manifest.json`, `background.js`, `link.js`, `tabs.js`, `deny.js`, `popup.html`, `popup.js`, `INSTALL.txt`, `LICENSE-playwright-mcp.txt`
- Create: `Tests/ChromeExtension/fake-chrome.mjs`, `Tests/ChromeExtension/{link,tabs,deny,manifest}.test.mjs`
- Modify: `HerdrWorkspace/src/browser_box/chrome.rs` (`EXTENSION_ID`)

**Interfaces:**
- `manifest.json`: `"manifest_version": 3`, `"name": "SwarmHub"`, `"minimum_chrome_version": "116"`, `"permissions": ["debugger","tabs","tabGroups","storage","alarms"]`, no host permissions, `"background": {"service_worker":"background.js","type":"module"}`, `"action": {"default_popup":"popup.html"}`, `"key": "<base64 DER public key>"`. Make the key once: `openssl genrsa 2048 | openssl rsa -pubout -outform DER | base64` (discard the private key: an unpacked extension needs none). The id is the first 32 hex chars of SHA-256 of the DER key, each mapped `0-f` → `a-p`; put it in `chrome::EXTENSION_ID`.
- Modules take `chrome` as a parameter so node can test them; `background.js` only wires the real `chrome` in.
  - `link.js`: `export function createLink({ chrome, WebSocket, now, setTimer }) -> { connect(), pair(server, code, mac), unpair(), state() }`. Storage keys `server`, `token`. Server must be `https://…`, or `http://localhost`/`http://127.0.0.1`; socket URL `wss://<host>/api/browser-chrome/socket` (`ws://` only for those two). First message as in Task 2; token never in a URL. Keepalive: `{"event":"ping"}` every 20 s and a `chrome.alarms` alarm every 30 s that reconnects a dropped socket (the MV3 worker may have slept). Backoff 1, 2, 4, 8, 16, 30, 60 s, reset after a `welcome`. On `refused` with a token: clear the token, state `Not paired`. On close: `tabs.detachAll()`.
  - `tabs.js`: `export function createTabs({ chrome, send }) -> { groupTitle(bot), listTabs(), attach(tabId), detach(tabId), detachAll(), createTab(url), closeTab(tabId), cdp(tabId, sessionId, method, params), setPaused(bool) }`. Every tab operation first checks the tab's `groupId` equals the group titled `SwarmHub · <bot>` in some window; else rejects `"This tab is not in the SwarmHub group."`. Group created on first `createTab` (`chrome.tabs.group` + `chrome.tabGroups.update({title})`). `chrome.tabs.onCreated` with an `openerTabId` in the group → add to the group, send `tabAdded`. `onUpdated` with a `groupId` change out of the group → detach, send `detached`; into the group → send `tabAdded`. `chrome.debugger.onDetach` with reason `canceled_by_user` → `setPaused(true)`. Paused: `detachAll`, every `attach` rejects `"Paused in Chrome."`, send `state`. `chrome.debugger.onEvent` from tabs not attached by us → ignored.
  - `deny.js`: `export function denied(method) -> string | null` — refuses `Browser.*`, `Target.*` except `Target.setAutoAttach`, `Target.getTargetInfo`, `Target.detachFromTarget` (child sessions), `Storage.clearDataForOrigin`, `Storage.clearCookies`, `Storage.clearDataForStorageKey`, `Network.clearBrowserCookies`, `Network.clearBrowserCache`, `SystemInfo.*`, `Tracing.*`, `IO.*` (adjust after Task 8 shows what Playwright 0.0.86 sends on a page session; record the final list in the file's comment).
  - Popup: server address and code fields, Mac name (default "Mac"), Pair; then "Connected to <server> · <bot>" / "In control (n tabs)" / "Paused"; a Pause switch; Unpair. While a pairing waits: "Waiting for Allow in the SwarmHub app…". An `askUnpause` sets the badge text `!` and a line "<bot> asks you to switch Pause off.".
- Ported logic (`tabs.js` attach/forward, `link.js` message loop) carries a header comment naming `microsoft/playwright-mcp` `extension/` (Apache-2.0) as its source.

- [ ] **Step 1: Write the fake and the failing tests.** `fake-chrome.mjs` exports `fakeChrome()` with in-memory `tabs`, `tabGroups`, `debugger` (records `attach`/`detach`/`sendCommand`, lets tests fire `onEvent`/`onDetach`), `storage.local`, `alarms`, `action`, and a `FakeWebSocket` class.

```js
test("refuses an http server address", …)                 // pair("http://dmt.example", …) rejects; "http://localhost:8787" accepted
test("token goes in the first message, never the URL", …)
test("reconnects with backoff and an alarm wakes it", …)  // 1,2,4 s; alarm fire reconnects
test("a refused token is forgotten", …)
test("never_attaches_outside_the_group", …)               // tab 5 "Bank" outside: attach(5), cdp(5,…) reject; onEvent from 5 not sent
test("tab_leaving_the_group_is_detached", …)
test("a popup from a group tab joins the group", …)
test("cancel on Chrome's bar pauses", …)                   // onDetach canceled_by_user → state paused, detachAll, attach rejects
test("socket close detaches everything", …)
test("deny list", …)                                       // Browser.close, Storage.clearDataForOrigin, Target.createTarget denied; Page.navigate, Target.setAutoAttach allowed
test("manifest pins permissions and the id", …)            // exact permission list, no host_permissions; id from key == EXTENSION_ID read from chrome.rs
```

- [ ] **Step 2: Run** `mbuild node --test Tests/ChromeExtension/` — expected FAIL.
- [ ] **Step 3: Implement** the modules, popup and `INSTALL.txt` ("1. Open chrome://extensions. 2. Turn on Developer mode. 3. Load unpacked and choose this ChromeExtension folder. 4. Click the SwarmHub icon, enter the server address and the code shown in SwarmHub → Details → Desktop.").
- [ ] **Step 4: Run** the same — expected PASS.
- [ ] **Step 5: Commit** `git add Resources/ChromeExtension Tests/ChromeExtension HerdrWorkspace/src/browser_box/chrome.rs && git commit -m "SwarmHub Chrome extension: pairing, group-only debugger, pause, deny list"`

---

### Task 8: End to end with Playwright MCP through the relay in Chrome mode

**Files:**
- Create: `HerdrWorkspace/src/browser_box/chrome/e2e_tests.rs`, `Tests/ChromeExtension/cdp-chrome.mjs`, `Tests/ChromeExtension/fake-extension.mjs`

**Interfaces:**
- Consumes: Tasks 2, 4, 6 (`Boxes.chrome_spawn`), 7 (`link.js`, `tabs.js`, `deny.js` unchanged).
- `cdp-chrome.mjs`: `export async function cdpChrome(endpoint) -> chrome` — the `chrome.*` subset `tabs.js` uses, backed by a real Chromium's browser CDP WebSocket (Node 22's global `WebSocket`): `debugger.attach` → `Target.attachToTarget {flatten:true}`, `sendCommand` → the session, `tabs.create` → `Target.createTarget`, tab ids are small integers mapped to targetIds, groups in memory.
- `fake-extension.mjs --server ws://127.0.0.1:<port> --token <t> --cdp http://127.0.0.1:<port>`: runs the real `createLink` + `createTabs` with `cdpChrome`, prints `ready` once welcomed.
- Test `#[tokio::test] #[ignore] async fn chrome_end_to_end()`: reads `SWARMHUB_E2E_CHROMIUM` and `SWARMHUB_PLAYWRIGHT_MCP`; if either is unset it prints `skipped: …` and returns. Otherwise:
  1. Starts Chromium `--headless=new --remote-debugging-port=0 --user-data-dir=<tmp> about:blank`, reads the port from `<tmp>/DevToolsActivePort`, opens a "Bank" tab (`data:text/html,<title>Bank</title>`) outside any group.
  2. Builds the routes rig (Task 2), pairs with `pairing::pair`, sets `Mode::Chrome` for the holder, starts `endpoint::listen`, sets `chrome_spawn` to: a loopback TCP listener forwarding to `cdp.sock`, then `node $SWARMHUB_PLAYWRIGHT_MCP --caps vision --cdp-endpoint http://127.0.0.1:<fwd>` with piped stdio.
  3. Spawns `node Tests/ChromeExtension/fake-extension.mjs …`, waits for `ready`.
  4. Serves `<h1>Hello SwarmHub</h1>` on a loopback port; through `relay::serve_on` (lookup → holder id) sends `initialize`, `notifications/initialized`, `tools/call browser_navigate {url}`, `tools/call browser_snapshot`.
  5. Asserts: both calls `isError` absent; the snapshot text contains `Hello SwarmHub`; neither answer contains `Bank`; the fake extension's log shows no `attach` of the Bank tab; the page tab is in group `SwarmHub · <holder>`; the shim logged no `-32601` for a method Playwright needed (the test prints every refused method, which goes into `deny.js`'s comment and the shim's coverage note).
- Fallback when Chromium cannot start on the mini: the same test with `SWARMHUB_E2E_SCRIPTED=1` replaces Chromium with a scripted CDP responder in `cdp-chrome.mjs` (answers `Page.navigate`, `Runtime.evaluate`, `Accessibility.getFullAXTree` from a recording made by the first real run, saved as `Tests/ChromeExtension/fixtures/pw-mcp-0.0.86.jsonl`).

- [ ] **Step 1: Install Playwright MCP on the mini once:** `mbuild sh -c 'PATH=$HOME/.local/node/bin:$PATH npm install --prefix $HOME/mbuild/.pw-mcp-0.0.86 @playwright/mcp@0.0.86 && ls $HOME/mbuild/.pw-mcp-0.0.86/node_modules/@playwright/mcp/cli.js'` — expected: the path prints.
- [ ] **Step 2: Check node and Chromium there:** `mbuild sh -c 'node --version; ls "$HOME/Library/Caches/ms-playwright/chromium-1255/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/"'` — expected `v22…` and `Google Chrome for Testing`.
- [ ] **Step 3: Write the test and the two node helpers.**
- [ ] **Step 4: Run** `mbuild sh -c 'PATH=$HOME/.local/node/bin:$PATH SWARMHUB_E2E_CHROMIUM="$HOME/Library/Caches/ms-playwright/chromium-1255/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing" SWARMHUB_PLAYWRIGHT_MCP=$HOME/mbuild/.pw-mcp-0.0.86/node_modules/@playwright/mcp/cli.js cargo test --manifest-path HerdrWorkspace/Cargo.toml chrome_end_to_end -- --ignored --nocapture'` — expected first: FAIL on any shim gap; fix `shim.rs` (with a unit test in Task 3's file for each method added) until PASS. Record the run as the fixture.
- [ ] **Step 5: Run** the scripted fallback: same command with `SWARMHUB_E2E_SCRIPTED=1` and without `SWARMHUB_E2E_CHROMIUM` — expected PASS.
- [ ] **Step 6: Commit** `git commit -m "Chrome browser: end-to-end test, Playwright MCP navigate and snapshot through the relay"`

---

### Task 9: The app: mode, pairing, install

**Files:**
- Create: `Sources/AgentApp/Backends/HerdrBrowserChrome.swift`, `Sources/AgentApp/Views/BrowserChromeViews.swift`, `Tests/AgentAppTests/BrowserChromeTests.swift`
- Modify: `Sources/AgentApp/Views/BrowserBoxViews.swift` (`BrowserBoxContent`), `Package.swift` (`.copy("Resources/ChromeExtension")`), `scripts/build.sh` and `scripts/package-release.sh` (copy `Resources/ChromeExtension` next to `BrowserBox`), `scripts/release-preflight.sh` (needed list)

**Interfaces:**
- `HerdrClient` extension:
  - `struct BrowserChromeStatus: Decodable, Equatable, Sendable` — the fields of `GET /api/browser-chrome` (`mode: BrowserMode`, `paired: Paired?`, `connected`, `paused`, `attached`, `pairingRequest: PairingRequest?`, `unpauseAsked: String?`, `addresses: [String]`, `extensionId: String`); `enum BrowserMode: String { case box, chrome }`, an unknown value decodes as `.box`.
  - `func browserChromeStatus() async throws -> BrowserChromeStatus?` — nil on 404 (older server: the option is hidden).
  - `func setBrowserMode(_ mode: BrowserMode) async throws -> BrowserChromeStatus`, `func browserChromeCode() async throws -> (code: String, expires: Date)`, `func answerChromePairing(id: String, allow: Bool) async throws`, `func unpairChrome() async throws -> BrowserChromeStatus`.
- `enum ChromeExtensionFolder { static func bundled() -> URL?; static func install() throws -> URL }` — `bundled` looks up `ChromeExtension/manifest.json` the way `BrowserBox.resource` does; `install` copies the folder to `~/Library/Application Support/SwarmHub/ChromeExtension` (replacing an older copy) so an app update never moves it, and returns that URL.
- `BrowserChromeSection(model:)` in `BrowserBoxContent`, holder only, shown when the status is non-nil: a segmented `Picker` "Browser" with "Browser Box" / "Chrome on this Mac"; in Chrome mode the box's Watch / Take over / screen are hidden (no Desktop screen in Chrome mode) and the state line reads "Connected · in control of n tabs" / "Connected" / "Paused in Chrome" / "Chrome isn't connected"; `unpauseAsked` shows as a note. Pairing: "Pair Chrome…" shows the code, its expiry, and the server address (`addresses.first`, else the app's own base URL when it is `https`, else "This server has no HTTPS address. Set up tailscale serve first."). A pending `pairingRequest` shows the card `Pair Chrome on <Mac> with <bot>?` with Allow / Deny. "Unpair" when paired. "Install in Chrome…" runs `install()`, reveals the folder in Finder (`NSWorkspace.shared.activateFileViewerSelecting`) and shows `INSTALL.txt`'s steps. The section polls with `BrowserBoxModel.follow`'s cadence.

- [ ] **Step 1: Write the failing tests** in `BrowserChromeTests.swift` (`MockHTTPProtocol` as `BrowserBoxTests.swift`):

```swift
@Test func olderServerHidesChrome()                // 404 → nil
@Test func statusDecodes()                         // full JSON incl. pairing_request, unknown mode → .box
@Test func modeIsPostedWithTheToken()              // POST /api/browser-chrome/mode {"mode":"chrome"}, Authorization Bearer secret-token
@Test func pairingAnswerPostsAllow()               // POST /api/browser-chrome/pairing/<id> {"allow":true}
@Test func codeAndExpiry()
@Test func serverAddressPrefersTheHttpsName()      // addresses first; else https base; else the tailscale hint
@Test func extensionIsBundled()                    // Resources/ChromeExtension/manifest.json exists, permissions exactly the five
@Test func packageCopiesTheExtension()             // Package.swift contains .copy("Resources/ChromeExtension"); build.sh and package-release.sh copy it
```

- [ ] **Step 2: Run** `mbuild swift test --no-parallel --filter BrowserChromeTests` — expected FAIL.
- [ ] **Step 3: Implement** the client, the folder helper and the views.
- [ ] **Step 4: Run** `mbuild swift build --build-tests`, then `mbuild swift test --no-parallel --filter BrowserChromeTests`, `mbuild swift test --no-parallel --filter BrowserBoxTests`, `mbuild swift test --no-parallel --filter PackageManifestTests` — expected PASS.
- [ ] **Step 5: Commit** `git commit -m "App: Browser Box or Chrome on this Mac, pairing card, Install in Chrome"`

---

## Self-review notes

- Spec coverage: extension (T7), socket and auth (T2), shim HTTP+WS (T3, T4), remote-Chrome box mode and its own start path (T5, T6), mode key and switch restart (T1, T6), offline text and no fallback (T6), pairing with the person's Allow, unpair, one Chrome per server (T1, T2), take-over and `browser_take_back` (T6, T7), popups (T3, T7), files (T6: upload refused; T3: downloads left to Chrome, name via Playwright's download event), Chrome bar and Pause (T7), app panel and Install (T9), additive routes and old-app hiding (T2, T9), attribution (T3, T7), E2E (T8).
- Mapped differently from the spec, on purpose: while paused, screenshots are refused too (spec: screenshot only). A screenshot needs an attach, which would show Chrome's bar and undo the Pause, and `captureVisibleTab` needs host permissions outside the five allowed.
- Left to the builder and decided here: the remote-Chrome box is its own per-session container (`run -i`, `--network none`), not the existing box; backoff 1…60 s with a 30 s alarm; deny list starts as listed in T7 and is finalized from T8's log.
