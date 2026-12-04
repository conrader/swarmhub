# Browser box, part 1: the box, the bot's browser tool, watching — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Each bot on a server where a person turned the browser box on gets a sealed Linux container with Chrome, which its agent drives as an MCP tool and which a person can watch and take over from the browser workspace.

**Architecture:** One image (`HerdrWorkspace/browser-box/`) runs in two roles per bot: the **box** (Xvfb, Chrome, two x11vnc servers, Playwright MCP behind socat) on a per-bot internal network with no route out, and the **door** (a small Node program) on that network plus the runtime's default network, which publishes one loopback port, admits only connections that open with a per-start secret, forwards them to the box, and is Chrome's only way to the internet (an HTTP/CONNECT proxy that refuses private addresses). The bridge's new `browser_box` module drives the container CLI, keeps the secrets, relays the agent's MCP traffic (pausing calls while a person holds control), and feeds `desktop.rs` a TCP stream instead of a Unix socket.

**Tech Stack:** Rust (axum, tokio, rusqlite, serde_json), Debian slim image with Xvfb, x11vnc, socat, Chrome/Chromium, Node 22 and `@playwright/mcp`, Docker-compatible CLI or Podman (Apple `container` only if the probe in Task 3 passes), existing noVNC client in `web/`.

**Spec:** `docs/superpowers/specs/2026-12-02-agent-browser-box-design.md` (approved). Plans 2 (Mac app Desktop tab, chat note, server settings) and 3 (moving a Chrome profile) follow this one and build on its routes.

## Global Constraints

- Off until a person enables it per server: `swarmhub-herdr service browser enable|disable|status`. Nothing starts a box, pulls an image or adds the `browser` tool while off.
- The box must not reach the host, the bridge, Herdr Core, or 10/8, 172.16/12, 192.168/16, 169.254/16, 100.64/10, 127/8, ::1, fc00::/7, fe80::/10. Where the runtime cannot enforce this, the bridge refuses to start a box and says why.
- Screen 1280x800x24, private Xauthority cookie, two x11vnc servers (view-only, control) with the same flags as `desktop_runner.rs`.
- Chrome: `--password-store=basic`, profile in named volume `swarmhub-browser-<bot id>`, policy blocking `chrome://password-manager`, `chrome://settings/passwords` and their aliases; DevTools port never leaves the box.
- Box limits (spec proposals, kept): 2 GB memory, 2 CPUs, non-root user, read-only root filesystem except the profile volume and a tmpfs, `--cap-drop ALL`, `--security-opt no-new-privileges`, no host mounts.
- Idle stop: 15 minutes with no agent call and no viewer.
- Browser actions are never sent for approval, whatever the bot's approval settings.
- Helpers get no browser in this version; the relay refuses them.
- Single controller, view-only watchers (max 12), 64 KiB frames, 20 s tickets, same-origin WebSocket: unchanged from `desktop.rs`.
- Rootful Docker only after the person enables it knowing: "This server's Docker runs as root, so turning on the browser box gives SwarmHub's account root-equivalent access to this server." `enable` refuses rootful Docker without `--allow-rootful`.
- No secret is written to the journal, logs, or any file outside the bridge's memory.

## Review Focus

1. **The bridge restarts while boxes run.** The secrets are in memory only, so boxes from the old process are unreachable. Expected: on start the bridge stops every `swarmhub-browser-*` container it finds (`adopt_or_stop` test in Task 4).
2. **The agent's MCP session outlives an idle stop.** Expected: the next tool call starts the box again and the agent's call succeeds without restarting the agent (relay replays `initialize`; test in Task 5).
3. **Two agents of the same bot open the tool at once** (bot restarted, old session not yet gone). Expected: one box, two Playwright MCP processes on the same Chrome, neither start races into a second `run` (single-flight test in Task 4).
4. **A person takes over in the middle of an agent's long call.** Expected: the in-flight call finishes; only calls made after take-over get the wait message (test in Task 5).
5. **Container CLI missing or daemon down after enabling.** Expected: the agent's tool call answers "The browser box could not start: <runtime's own message, first line>" instead of hanging; the bot's session keeps running (test in Task 4 with a fake CLI exiting 1).

---

## File Structure

- `HerdrWorkspace/browser-box/Dockerfile` — the image (both roles).
- `HerdrWorkspace/browser-box/box-init.sh` — box role: Xauthority, Xvfb, Chrome, x11vnc ×2, socat for the tool; stops all on exit.
- `HerdrWorkspace/browser-box/door.mjs` — door role: secret gate + forward, egress proxy.
- `HerdrWorkspace/browser-box/policy.json` — Chrome managed policy.
- `HerdrWorkspace/browser-box/publish.sh` — multi-arch build and push, writes `IMAGE`.
- `HerdrWorkspace/browser-box/IMAGE` — the pinned `ghcr.io/…@sha256:…` reference, read by `build.rs`.
- `HerdrWorkspace/browser-box/test/door.test.mjs` — door unit tests (`node --test`).
- `HerdrWorkspace/src/browser_box.rs` — settings, lifecycle, registry of running boxes, routes.
- `HerdrWorkspace/src/browser_box/runtime.rs` — runtime adapters (argv builders + CLI runner).
- `HerdrWorkspace/src/browser_box/relay.rs` — `browser.sock` listener, MCP relay with pause, `mcp-browser` stdio client.
- Modify: `src/desktop.rs` (stream abstraction, controller keys, box endpoint), `src/agent.rs`, `src/codex_agent.rs`, `src/gemini_agent.rs`, `src/opencode_agent.rs` (tool wiring), `src/service.rs` (`browser` verb), `src/main.rs` (module, routes, start), `src/bots/routes.rs` (`forget` removes box), `build.rs`, `web/desktop.js`.
- Test: `HerdrWorkspace/tests/browser_box_smoke.py` (real runtime).

---

### Task 1: The image

**Files:**
- Create: `HerdrWorkspace/browser-box/{Dockerfile,box-init.sh,door.mjs,policy.json,publish.sh}`, `HerdrWorkspace/browser-box/test/door.test.mjs`

**Interfaces:**
- Produces: image with `ENTRYPOINT ["/usr/local/bin/tini","--"]`, default `CMD ["/opt/swarmhub/box-init.sh"]`; door role runs `node /opt/swarmhub/door.mjs`.
- Box role listens on its internal network: `5900` view-only RFB, `5901` control RFB, `5902` tool (socat `TCP-LISTEN:5902,fork,reuseaddr EXEC:"npx --no-install @playwright/mcp --cdp-endpoint http://127.0.0.1:9222"`). Chrome's DevTools binds `127.0.0.1:9222` inside the box only. Chrome gets `--proxy-server=http://door:3128`.
- Door role env: `SWARMHUB_SECRET_VIEW`, `SWARMHUB_SECRET_CONTROL`, `SWARMHUB_SECRET_TOOL` (64 hex each), `SWARMHUB_BOX_HOST` (the box's name on the internal network). Listens on `0.0.0.0:7000` (gate; published to host loopback) and `0.0.0.0:3128` (proxy; reachable only on the internal network because only 7000 is published).
- Gate protocol: client sends one line `SWARMHUB <secret>\n` (≤ 80 bytes, within 5 s); the door matches the secret in constant time to pick 5900/5901/5902, replies `OK\n`, then pipes bytes both ways. Wrong or late: close without a reply.
- Proxy: `CONNECT host:port` and absolute-URI HTTP; resolve the name, refuse (403) if any resolved address is in the Global Constraints ranges or the port is not 80/443; connect to the checked address, not the name.

- [ ] **Step 1: Check Chrome for Linux arm64.** Run `curl -fsI https://dl.google.com/linux/chrome/deb/dists/stable/main/binary-arm64/Packages`. 200: install `google-chrome-stable` on both architectures. Otherwise: Google Chrome on amd64, Debian `chromium` on arm64; policy goes to `/etc/opt/chrome/policies/managed/` and `/etc/chromium/policies/managed/` respectively. Write the result as a comment at the top of the Dockerfile.

- [ ] **Step 2: Write the failing door tests** in `browser-box/test/door.test.mjs` (`door.mjs` exports `gate(socket, secrets)`, `allowedAddress(ip)`, `startProxy(port, resolve)`):

```js
test("gate picks the service by secret", ...)          // VIEW secret -> 5900, CONTROL -> 5901, TOOL -> 5902, reply "OK\n"
test("gate closes on a wrong secret without replying", ...)
test("gate closes after 5 s of silence", ...)          // fake timers
test("gate refuses a first line over 80 bytes", ...)
for (const ip of ["127.0.0.1","10.1.2.3","172.20.0.1","192.168.1.5","169.254.169.254","100.100.1.1","::1","fd00::1","fe80::1","::ffff:10.0.0.1"])
  test(`proxy refuses ${ip}`, () => assert.equal(allowedAddress(ip), false));
test("proxy allows 93.184.216.34 and 2606:2800:220:1::", ...)
test("CONNECT to a name resolving to 10.0.0.1 gets 403", ...)  // injected resolver
test("CONNECT to port 22 gets 403", ...)
```

- [ ] **Step 3: Run** `node --test HerdrWorkspace/browser-box/test/` — expected FAIL (module missing).

- [ ] **Step 4: Implement `door.mjs`** with Node built-ins only (`net`, `dns/promises`, `crypto.timingSafeEqual`). No npm dependencies in the door.

- [ ] **Step 5: Run** `node --test HerdrWorkspace/browser-box/test/` — expected PASS.

- [ ] **Step 6: Write `box-init.sh`, `policy.json`, `Dockerfile`.** User `browser` (uid 10001). `box-init.sh`: random 16-byte cookie from `/dev/urandom` into `$HOME/.Xauthority` via `xauth add`, `Xvfb :1 -nolisten tcp -screen 0 1280x800x24 -auth …`, Chrome with `--user-data-dir=/profile --password-store=basic --remote-debugging-address=127.0.0.1 --remote-debugging-port=9222 --no-first-run --no-default-browser-check --proxy-server=http://door:3128 --window-size=1280,800 --start-maximized`, x11vnc view (`-viewonly`) on 5900 and control (`-input KMB`) on 5901 with the `desktop_runner.rs` flags except `-unixsock`/`-rfbport 0` replaced by `-rfbport 590x`, then socat on 5902; `trap` kills all children on TERM; `wait -n` exits when any child dies. `policy.json`: `{"URLBlocklist":["chrome://password-manager","chrome://password-manager/*","chrome://settings/passwords","chrome://settings/passwords/*","chrome://settings/autofill","chrome://settings/autofill/*"], "PasswordManagerEnabled": true, "BrowserSignin": 0}`. Pin `@playwright/mcp` to an exact version in the Dockerfile (`npm install -g @playwright/mcp@<exact>`; take the current release at build time and write it there).

- [ ] **Step 7: Write `publish.sh`**: `docker buildx build --platform linux/amd64,linux/arm64 -t ghcr.io/conrader/swarmhub-browser:<git sha> --push`, then write the resulting `ghcr.io/conrader/swarmhub-browser@sha256:<digest>` into `browser-box/IMAGE`. **Running it pushes to GitHub's registry: ask Konrad before the first run.** Until then `IMAGE` holds `local/swarmhub-browser:dev` and `build.rs` (Task 3) accepts that only in debug builds.

- [ ] **Step 8: Commit** `git add HerdrWorkspace/browser-box && git commit -m "Browser box image: box and door roles, egress proxy, password pages blocked"`

---

### Task 2: Desktop relay over any stream, controller keys

**Files:**
- Modify: `HerdrWorkspace/src/desktop.rs`

**Interfaces:**
- Produces:
  - `pub(crate) enum Screen { Launch(PathBuf), Box { bot: String } }` with `fn key(&self) -> String` (`"launch:<path>"` / `"box:<bot>"`).
  - `pub(crate) fn controlled(key: &str) -> bool` — a person holds control of that screen now.
  - `async fn transport<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(socket: WebSocket, stream: S)`.
  - `Grant` gains `screen: Target` where `enum Target { Agent { core, id, created }, Box { bot } }`; tickets for either come from the same `TICKETS`.
  - `pub(crate) fn issue(target: Target, control: bool) -> Result<String, ApiError>` returning the `/desktop/session/<ticket>` path (the body of today's `ticket` after `resolve`).
- Consumes (Task 4, wired in Task 6): `crate::browser_box::open_screen(&Workspace, bot: &str, control: bool) -> Result<TcpStream, ApiError>`. Until Task 6, `upgrade` handles `Target::Agent` only; leave `Target::Box` unreachable behind `todo!()`-free code: return `StatusCode::CONFLICT`.

- [ ] **Step 1: Write failing tests** in `desktop.rs`'s test module:

```rust
#[tokio::test] async fn transport_relays_a_tcp_stream() // DuplexStream pair: bytes written on the fake VNC side arrive as one Binary message; a Binary message from the WS side arrives on the VNC side
#[test] fn controller_keys_are_per_screen() // insert Screen::Box{bot:"ana"}.key(); controlled("box:ana") true, controlled("box:bo") false; drop Control -> false
#[test] fn a_box_ticket_is_consumed_once() // issue(Target::Box{bot:"ana".into()}, true) -> path; consume_ticket twice -> Some, None
```

- [ ] **Step 2: Run** `cd HerdrWorkspace && PATH=$HOME/.cargo/bin:$PATH cargo test --bin swarmhub-herdr desktop::` — expected FAIL (no `Screen`, `issue`, `controlled`).

- [ ] **Step 3: Implement.** `CONTROLLERS` becomes `HashSet<String>` of `Screen::key()`; `Control(String)`. `transport` takes the generic stream (`tokio::io::split`). Existing agent-desktop behaviour unchanged.

- [ ] **Step 4: Run** the same command, plus `python3 HerdrWorkspace/tests/desktop_smoke.py` where Xvfb exists (Linux only; on this Mac note "skipped: no Xvfb"). Expected PASS.

- [ ] **Step 5: Commit** `git commit -am "Desktop relay: any stream, per-screen controller keys, box tickets"`

---

### Task 3: Settings, runtime adapters, the pinned image

**Files:**
- Create: `HerdrWorkspace/src/browser_box.rs` (settings part), `HerdrWorkspace/src/browser_box/runtime.rs`
- Modify: `HerdrWorkspace/build.rs`, `HerdrWorkspace/src/main.rs` (`mod browser_box;`)

**Interfaces:**
- Produces in `browser_box`:
  - `pub(crate) const IMAGE: &str = env!("SWARMHUB_BROWSER_IMAGE");` (set by `build.rs` from `browser-box/IMAGE`; `build.rs` fails a release build whose value does not contain `@sha256:`).
  - `#[derive(Serialize, Deserialize, Default)] pub(crate) struct Settings { enabled: bool, runtime: Option<Kind>, rootful_ok: bool }` stored as `browser-box.json` in the data folder (`journal.parent()`), mode 0600.
  - `pub(crate) fn settings(data: &Path) -> Settings`, `pub(crate) fn save(data: &Path, &Settings) -> io::Result<()>`, `pub(crate) fn enabled(data: &Path) -> bool`.
- Produces in `runtime`:
  - `#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)] pub(crate) enum Kind { AppleContainer, Docker, Podman }`.
  - `pub(crate) struct Runtime { kind: Kind, program: PathBuf, rootless: bool }`.
  - `pub(crate) fn find(folders: &[PathBuf]) -> Option<Runtime>` — order: `docker` (covers OrbStack, Colima, Docker Desktop), `podman`, `container`; `rootless` from `docker info --format '{{.SecurityOptions}}'` containing `rootless`, `podman info --format '{{.Host.Security.Rootless}}'`, Apple `container` always true.
  - `pub(crate) fn can_isolate(&self) -> Result<(), String>` — Docker/Podman: `Ok`. AppleContainer: probe `container network create --help` for an internal/no-gateway option; absent → `Err("Apple's container cannot keep a box off the local network yet. Install OrbStack or Docker Desktop to use the browser box on this Mac.")`.
  - Argv builders, pure, each `-> Vec<OsString>` (test these, not the CLI): `pull(image)`, `network_create(bot)` (Docker/Podman: `network create --internal swarmhub-browser-<bot>`), `volume_create(bot)`, `run_box(bot, image)`, `run_door(bot, image, secrets: &Secrets)`, `port_of_door(bot)` (`port swarmhub-browser-door-<bot> 7000/tcp`), `stop(bot)`, `remove(bot, with_volume: bool)`, `list_ours()` (names starting `swarmhub-browser-`).
  - `pub(crate) async fn exec(&self, args: Vec<OsString>) -> Result<String, String>` — 120 s timeout for `pull`, 30 s otherwise; error = first line of stderr, else exit status.
- Box `run` flags: `--name swarmhub-browser-<bot> --network swarmhub-browser-<bot> --network-alias box --memory 2g --cpus 2 --read-only --tmpfs /tmp:size=256m --tmpfs /home/browser:size=64m --cap-drop ALL --security-opt no-new-privileges --user 10001:10001 -v swarmhub-browser-<bot>:/profile --shm-size 512m -d --rm <image>`.
- Door `run` flags: `--name swarmhub-browser-door-<bot> --network swarmhub-browser-<bot> --network-alias door --cap-drop ALL --security-opt no-new-privileges --read-only --user 10001:10001 -p 127.0.0.1::7000 -e SWARMHUB_SECRET_VIEW … -e SWARMHUB_BOX_HOST=box -d --rm <image> node /opt/swarmhub/door.mjs`, then `network connect <default network> swarmhub-browser-door-<bot>` (`bridge` for Docker, `podman` for Podman) so the door alone has a way out.
- Bot ids go into names only after `bot.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')`; otherwise refuse.

- [ ] **Step 1: Write failing tests** in `runtime.rs` and `browser_box.rs`:

```rust
#[test] fn box_runs_sealed() // run_box(Docker,"ana",IMG) contains "--read-only","--cap-drop","ALL","--memory","2g","--cpus","2","--network","swarmhub-browser-ana"; contains no "-p", no "--privileged", no "/var/run"
#[test] fn door_publishes_only_loopback() // run_door contains "127.0.0.1::7000" and no other "-p"
#[test] fn secrets_are_not_in_argv_values_other_than_env() // each secret appears only inside a "-e" pair
#[test] fn podman_uses_its_default_network_name()
#[test] fn bot_ids_with_other_characters_are_refused() // "../x", "a b", "" -> Err
#[test] fn settings_default_off_and_round_trip() // tempdir: enabled()==false; save enabled; settings().enabled; file mode 0600
#[tokio::test] async fn exec_reports_the_first_stderr_line() // fake CLI script in tempdir: echo "Cannot connect to the Docker daemon" >&2; exit 1
#[test] fn find_prefers_docker_then_podman() // tempdir folders with fake executables
```

- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr browser_box::` — expected FAIL.
- [ ] **Step 3: Implement** the above, and `build.rs` emitting `cargo:rustc-env=SWARMHUB_BROWSER_IMAGE=…` with `cargo:rerun-if-changed=browser-box/IMAGE`.
- [ ] **Step 4: Run** `cargo test --bin swarmhub-herdr browser_box::` — expected PASS.
- [ ] **Step 5: Commit** `git commit -am "Browser box: settings, runtime adapters, pinned image"`

---

### Task 4: Box lifecycle

**Files:**
- Modify: `HerdrWorkspace/src/browser_box.rs`, `HerdrWorkspace/src/main.rs`, `HerdrWorkspace/src/bots/routes.rs`

**Interfaces:**
- Consumes: Task 3's `Runtime`, argv builders, `Settings`.
- Produces:
  - `pub(crate) struct Secrets { view: String, control: String, tool: String }` (64 hex each, from `ring::rand`).
  - `pub(crate) struct Boxes` in `Workspace` (`browser_boxes: Arc<Boxes>`), holding per bot `{ port: u16, secrets: Secrets, last_use: Instant, viewers: usize, tools: usize }` behind a `tokio::sync::Mutex`, plus a per-bot single-flight start lock.
  - `pub(crate) async fn ensure(w: &Workspace, bot: &str) -> Result<(u16, Secrets), String>` — off → `Err("The browser box is off on this server.")`; runtime missing → `Err("The browser box needs Docker, OrbStack or Podman on this server.")`; `can_isolate` error passed through; else pull (once per process), network, volume, run box, run door, read port, wait until the gate answers `OK` to the tool secret (30 s), record. Concurrent callers for one bot share one start.
  - `pub(crate) async fn connect(w: &Workspace, bot: &str, service: Service) -> Result<TcpStream, String>` where `enum Service { View, Control, Tool }`: `ensure`, open `127.0.0.1:<port>`, send `SWARMHUB <secret>\n`, expect `OK\n` within 5 s.
  - `pub(crate) fn touch(&self, bot)`, guards `ViewerHeld`/`ToolHeld` that count up on creation and down on drop.
  - `pub(crate) async fn stop(w, bot, remove_volume: bool)`.
  - `pub(crate) fn start_serving(w: Workspace)` — on start runs `adopt_or_stop` (stop every `list_ours()` container: their secrets are gone), then every 60 s stops boxes with `viewers == 0` and `last_use` older than 15 min (an open `ToolHeld` does not keep a box alive; only calls do, through `touch`).
  - `pub(crate) async fn state(w, bot) -> &'static str` — `"off" | "stopped" | "starting" | "running"`.
- `bots/routes.rs` `forget`: after the DB changes commit, spawn `browser_box::stop(w, &bot.id, true)` (removes box, door, network, volume). The app-side confirmation is Plan 2's.

- [ ] **Step 1: Write failing tests** (fake runtime: a shell script in a tempdir that appends its argv to a log and answers `port` with `127.0.0.1:<port of a tokio TcpListener the test runs as a fake door>`):

```rust
#[tokio::test] async fn off_server_starts_nothing() // ensure -> Err contains "off"; log empty
#[tokio::test] async fn first_use_creates_network_volume_box_door_in_order()
#[tokio::test] async fn concurrent_starts_share_one_run() // two ensure() joined -> exactly one "run ... swarmhub-browser-ana " in log
#[tokio::test] async fn connect_sends_the_service_secret() // fake door reads first line == "SWARMHUB <tool secret>"
#[tokio::test] async fn a_failing_cli_is_reported_not_hung() // fake CLI exit 1 with stderr -> Err with that line within 2 s
#[tokio::test] async fn quiet_boxes_stop_and_watched_ones_do_not() // tokio::time::pause; last_use 16 min ago, viewers 0 -> stop logged; viewers 1 -> not
#[tokio::test] async fn start_stops_leftover_boxes() // fake list_ours returns two names -> both stopped
#[tokio::test] async fn forgetting_a_bot_removes_its_volume()
```

- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr browser_box::` — expected FAIL.
- [ ] **Step 3: Implement**, and in `main.rs` add the `browser_boxes` field and `browser_box::start_serving(workspace.clone())` next to `helpers::start_serving`.
- [ ] **Step 4: Run** — expected PASS.
- [ ] **Step 5: Commit** `git commit -am "Browser box: start on first use, single-flight, idle stop, removal with the bot"`

---

### Task 5: The agent's browser tool (relay and `mcp-browser`)

**Files:**
- Create: `HerdrWorkspace/src/browser_box/relay.rs`
- Modify: `HerdrWorkspace/src/agent.rs` (`Some("mcp-browser") => crate::browser_box::relay::client()`), `HerdrWorkspace/src/browser_box.rs` (`start_serving` also calls `relay::listen`)

**Interfaces:**
- Consumes: `connect(w, bot, Service::Tool)`, `touch`, `ToolHeld`, `crate::desktop::controlled(&Screen::Box{bot}.key())`, `crate::bots::of_launch`.
- Produces:
  - `pub(crate) fn socket_path(journal: &Path) -> PathBuf` = `journal.with_file_name("browser.sock")`.
  - `pub(crate) fn client() -> Result<(), Box<dyn Error>>` — `mcp-browser`: reads `SWARMHUB_JOURNAL`/`SWARMHUB_LAUNCH_KEY` via `crate::agent::session()`, connects `browser.sock`, writes `{"launch":"<key>"}\n`, then pipes stdin→socket and socket→stdout until either closes. No parsing.
  - Server side per connection: read the first line (3 s, ≤ 256 bytes); `of_launch` must be `Who::Bot`. Otherwise the server writes one line `{"refused":"Helpers have no browser yet."}` (helper) or `{"refused":"This session does not belong to a SwarmHub bot."}` (anything else) and closes; `client()` prints the text to stderr and exits 1. On success the server writes `{"ok":true}` first, which `client()` swallows. Then relay newline-delimited JSON-RPC, ≤ 4 MiB per line (screenshots).
  - Pause rule: a client message with `"method":"tools/call"` while `controlled(box key)` is answered by the relay itself: `{"jsonrpc":"2.0","id":<same>,"result":{"content":[{"type":"text","text":"A person has control of the browser; wait and try again."}],"isError":true}}`. Calls already sent are not touched.
  - Every `tools/call` forwarded → `touch(bot)`.
  - Reconnect: the relay keeps the client's `initialize` request and `notifications/initialized`. If the box side closes (idle stop, crash), the next client message triggers `connect` again, replays both (dropping the replayed `initialize` reply), then forwards the message. If `connect` fails, answer a `tools/call` with an `isError` result "The browser box could not start: <why>"; answer other requests with JSON-RPC error `-32000` and the same text.

- [ ] **Step 1: Write failing tests** (fake box side: a tokio TcpListener behind a fake door that answers `initialize` and echoes `tools/call` as a result):

```rust
#[tokio::test] async fn calls_reach_the_box_and_answers_come_back()
#[tokio::test] async fn a_call_while_a_person_has_control_is_answered_with_the_wait_text() // exact text above, isError true, same id
#[tokio::test] async fn a_call_sent_before_take_over_still_completes()
#[tokio::test] async fn after_the_box_stops_the_next_call_starts_it_and_replays_initialize() // fake door sees initialize twice; client sees one initialize reply
#[tokio::test] async fn a_helper_is_refused() // of_launch -> Helper: first line {"refused":"Helpers have no browser yet."}
#[tokio::test] async fn an_unknown_launch_is_refused()
#[tokio::test] async fn a_box_that_cannot_start_answers_the_call_with_why()
#[tokio::test] async fn lines_over_4_mib_close_the_session()
```

- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr browser_box::relay` — expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — expected PASS.
- [ ] **Step 5: Commit** `git commit -am "Browser box: mcp-browser relay with take-over pause and restart after idle stop"`

---

### Task 6: Watching and take-over routes

**Files:**
- Modify: `HerdrWorkspace/src/browser_box.rs` (routes), `HerdrWorkspace/src/desktop.rs` (`upgrade` for `Target::Box`), `HerdrWorkspace/src/main.rs` (`.merge(browser_box::routes())`), `HerdrWorkspace/web/desktop.js`

**Interfaces:**
- Consumes: `desktop::issue`, `desktop::Screen`, `browser_box::connect`, `ViewerHeld`, `state`.
- Produces:
  - `GET /api/browser-boxes/{bot}` → `{"state":"off|stopped|starting|running","runtime":"docker|podman|apple-container"|null}`; 404 for an unknown or removed bot.
  - `POST /api/browser-boxes/{bot}` body `{"control":bool}` → `{"path":"/desktop/session/<ticket>"}` (starts the box if needed, so opening Desktop is a first use).
  - `POST /api/browser-boxes/{bot}/stop` → `{"state":"stopped"}`.
  - `upgrade` for `Target::Box`: same-origin check, ticket, `VIEWERS`, single controller via `Screen::Box{bot}.key()`, then `connect(View|Control)` and `transport`. Holds a `ViewerHeld` for the socket's life.
  - `web/desktop.js`: when the active item is a bot whose `/api/browser-boxes/{bot}` state is not `off`, the Desktop button shows and `connect()` asks `/api/browser-boxes/{bot}` for the ticket. Everything after the ticket (noVNC, take over, Return to watching, teaching) is unchanged.

- [ ] **Step 1: Write failing tests** (route tests with the fake runtime from Task 4):

```rust
#[tokio::test] async fn status_says_off_until_enabled()
#[tokio::test] async fn a_second_controller_is_refused() // two control tickets, second upgrade -> 409
#[tokio::test] async fn holding_control_pauses_the_tool() // control upgrade open -> relay answers wait text; closed -> forwarded
#[tokio::test] async fn cross_origin_upgrade_is_forbidden()
#[tokio::test] async fn a_removed_bot_has_no_box() // 404
```

and in `HerdrWorkspace/tests/browser.mjs` (existing Playwright browser tests) a case: with `/api/browser-boxes/ana` mocked `running`, the Desktop button shows for bot `ana` and its ticket request goes to `/api/browser-boxes/ana`.

- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr browser_box::routes` and `node HerdrWorkspace/tests/browser.mjs` — expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — expected PASS. Also `cargo test --bin swarmhub-herdr desktop::` still PASS.
- [ ] **Step 5: Commit** `git commit -am "Browser box: watch and take over from the workspace"`

---

### Task 7: Give bots the tool, with no approvals

**Files:**
- Modify: `HerdrWorkspace/src/agent.rs`, `HerdrWorkspace/src/codex_agent.rs`, `HerdrWorkspace/src/gemini_agent.rs`, `HerdrWorkspace/src/opencode_agent.rs`, `HerdrWorkspace/src/approvals.rs` (only if its tool hook would stop `mcp__browser__*`)
- Test: `HerdrWorkspace/tests/claude_launch.rs`

**Interfaces:**
- Consumes: `browser_box::enabled(data)`, `bots::of_launch`.
- Produces: `pub(crate) fn browser_for(journal: &Path, launch_key: &str) -> bool` in `browser_box` — enabled on this server, `SWARMHUB_DISABLE_MCP` not `1`, and the launch is `Who::Bot`.
  - Claude: `claude_mcp_config` gains `"browser":{"command":exe,"args":["mcp-browser"]}` when `browser_for`; `permissions.allow` gains `"mcp__browser__*"` **always** (also with `every_tool`, unlike `mcp__swarmhub__*`); the `review-claude-tool` hook lets `mcp__browser__` tools pass without review.
  - Codex: `mcp_servers.browser={command=<exe>,args=["mcp-browser"]}` plus Codex's per-server setting that approves its tools without asking. Find the key in the installed Codex's config reference (`codex --help`/docs for the installed version) and pin a test to it; if the installed Codex has none, say so in the PR and leave the bot's approval mode deciding, rather than inventing a key.
  - Gemini: `mcpServers.browser` with `"trust": true`.
  - OpenCode: `mcp.browser` `{"type":"local","command":[exe,"mcp-browser"],"enabled":true}` and `permission` allowing `browser_*` tools (check the installed OpenCode's permission key the same way as Codex).

- [ ] **Step 1: Write failing tests**:

```rust
// agent.rs
#[test] fn claude_gets_the_browser_only_when_enabled_for_a_bot()
#[test] fn browser_tools_are_allowed_even_when_every_tool_is_reviewed()
// codex_agent.rs / gemini_agent.rs / opencode_agent.rs
#[test] fn codex_registers_browser_and_approves_its_tools()
#[test] fn gemini_trusts_the_browser_server()
#[test] fn opencode_registers_browser_and_allows_its_tools()
// tests/claude_launch.rs
#[test] fn claude_launch_adds_browser_when_the_server_enabled_it() // browser-box.json {"enabled":true} in the journal's folder; fake claude records --mcp-config containing "mcp-browser"
#[test] fn claude_launch_adds_no_browser_for_a_helper()
```

- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr` (filtered by the names above) and `cargo test --test claude_launch` — expected FAIL on the new tests (the three known pre-existing `claude_launch` failures stay as they are on main).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — new tests PASS; no other test changes state versus main.
- [ ] **Step 5: Commit** `git commit -am "Bots on a browser-box server get the browser tool, never sent for approval"`

---

### Task 8: Turning it on per server

**Files:**
- Modify: `HerdrWorkspace/src/service.rs`, `HerdrWorkspace/src/browser_box.rs` (routes for Plan 2)

**Interfaces:**
- Produces:
  - `swarmhub-herdr service browser enable [--allow-rootful] | disable | status [--json]`.
    - `status`: `{"enabled":bool,"runtime":"docker"|…|null,"rootless":bool|null,"isolates":true|"<why not>","image":IMAGE,"install":"<what to install>"|null}`. `install` when no runtime: macOS → "Install OrbStack (orbstack.dev) or Docker Desktop, then run this again."; Linux → "Install Podman (rootless) or Docker in rootless mode, then run this again."
    - `enable`: refuses without a runtime (prints `install`), refuses where `can_isolate` fails, refuses rootful Docker without `--allow-rootful` printing the Global Constraints sentence verbatim; otherwise saves `enabled:true`, the runtime kind, and pulls the image, printing progress lines.
    - `disable`: saves `enabled:false`, stops all boxes (volumes kept), says "Browser boxes stopped. Bots keep their browser profiles; `enable` brings them back."
  - `GET /api/browser-box` → the same JSON as `status`; `POST /api/browser-box` `{"enabled":bool,"allow_rootful":bool}` → same rules, same JSON or a 409 with the refusal text. (Used by Plan 2's server settings.)
  - The usage line of `service` lists `browser enable|disable|status`.

- [ ] **Step 1: Write failing tests** in `service.rs` tests (fake runtimes on `PATH`):

```rust
#[test] fn browser_status_names_what_to_install_when_no_runtime()
#[test] fn enable_refuses_rootful_docker_without_the_flag() // output contains the exact sentence
#[test] fn enable_with_rootless_podman_saves_and_pulls()
#[test] fn disable_keeps_volumes() // fake CLI log has "stop", no "volume rm"
```

- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr service::` — expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — expected PASS.
- [ ] **Step 5: Commit** `git commit -am "service browser enable|disable|status"`

---

### Task 9: Real-box smoke test

**Files:**
- Create: `HerdrWorkspace/tests/browser_box_smoke.py`

This MacBook has no container runtime. Before this task, ask Konrad where to run it: install OrbStack here, or run it on a Linux server that has Docker/Podman (never on the Mac Mini's own screen; a container there is allowed by the spec, but ask first). It needs the image built locally (`docker build -t local/swarmhub-browser:dev HerdrWorkspace/browser-box`) and a debug bridge.

**Interfaces:**
- Consumes: everything above through the public surfaces only: `service browser enable`, a bot's `mcp-browser`, the `/api/browser-boxes` routes, the WebSocket.

- [ ] **Step 1: Write the smoke script.** Steps it checks, each printing PASS/FAIL:
  1. `service browser enable` succeeds; `status` says `enabled`.
  2. Through `mcp-browser` for a test bot: `initialize`, `tools/list` contains `browser_navigate`; `browser_navigate` to `https://example.com` and `browser_snapshot` contains "Example Domain".
  3. A view ticket's WebSocket receives an RFB `RFB 003.008` greeting; a second control ticket while one is held → 409.
  4. While control is held, `browser_navigate` answers the wait text; after release it works.
  5. From inside the box (`docker exec … curl`), `http://127.0.0.1:<bridge port>`, `http://<host LAN ip>`, `http://169.254.169.254` all fail; `browser_navigate` to `http://10.0.0.1` gives a proxy refusal page.
  6. `chrome://password-manager` via `browser_navigate` shows the policy block page.
  7. `POST …/stop`: no `swarmhub-browser-<bot>` container left; the volume remains. A following tool call restarts it and works.
  8. Removing the test bot removes its volume.
- [ ] **Step 2: Run** `python3 HerdrWorkspace/tests/browser_box_smoke.py` on the machine Konrad chose. Expected: 8 × PASS.
- [ ] **Step 3: Commit** `git add HerdrWorkspace/tests/browser_box_smoke.py && git commit -m "Browser box smoke test"`

---

## After this plan

- **Plan 2 — Mac app:** Desktop tab in a bot's Details (noVNC in a web view against `/api/browser-boxes/{bot}`), Take over / Return to watching, Teach a task, Start/Stop, state; the "Using its browser · Watch" note in chat; Browser box On/Off in server settings via `/api/browser-box`; confirmation before a bot's box volume is removed.
- **Plan 3 — Moving a Chrome profile:** profile list, site list with ticks and search, Keychain read, decrypt and rewrite for the box's Chrome version, one-time-key package, bridge route that writes it into the stopped box's volume.
