# Mac Chrome as a bot's browser: design

Date: 2026-12-05. Status: for Konrad's approval (builder check done 2026-12-05).

## Intent

Konrad wants the bot that holds the server's Browser Box to also be able to work in **his own Chrome on
his Mac**, with his sign-ins. To the bot it should look exactly like Browser Box: the same tools and the
same password blanking. It must work even though that bot runs on another server (DMT).

Konrad's decisions (2026-12-05):

1. Use the Mac's Chrome the same way as Browser Box, even when the bot is on a separate server.
2. Only one bot uses it: the bot that already holds that server's Browser Box (`/api/browser-box/bot`).
3. The extension connects **straight to that server**, so it works while the SwarmHub app is closed.
   Konrad accepts the risk of a signed-in Chrome holding a connection to a server.
4. Approach: our own small Chrome extension that tunnels Chrome's DevTools protocol (CDP) to the server.
   The server runs the same Playwright MCP against it (option 1 of 3, below).

## Goals

- The holder bot can switch its browser between **Box** (today) and **Konrad's Chrome**. The tool list is
  the one the relay already offers (`tools.json`, with `browser_run_code_unsafe` hidden, as `relay.rs` `NOT_OFFERED` does today).
- Passwords: `secrets.rs` keeps blanking the box's own saved passwords, but it does not know Konrad's
  Chrome passwords. **Konrad, 2026-12-05: accept the gap.** In Chrome mode there is no extra masking, so
  a bot that reads a filled-in password field may see it.
- Pairing is one-time:
  - the app (Details → Browser, holder bot) shows a pairing code and the server address;
  - the extension takes both and swaps them for a long-lived token.
- Konrad always sees when the bot is in control and can stop it at once.

## Non-goals

- A different tool set (screenshots or clicks of our own). That was rejected as option 3.
- Driving Chrome on a Mac without the extension: no remote-debugging port and no AppleScript.
- More than one bot per server, or more than one Chrome per server.
- Chrome Web Store publishing in the first version.

## Anti-goals: failures even if it "works"

- The bot sees or acts in Konrad's **other** tabs (mail, bank) without being given them.
- A server, or anyone who reaches it, can drive Chrome without a valid pairing.
- Chrome is left attached when the bot is done, or after the server is gone.

## Approaches considered

1. **Own extension tunnelling CDP over a WebSocket to the server; the server runs Playwright MCP against
   it. Chosen.** It reuses the relay, the tool list and password blanking. New pieces: the extension, one
   WebSocket endpoint, and a CDP shim (below).
2. **Microsoft's "Playwright MCP Bridge" extension.** It only connects to a Playwright MCP on the same
   Mac, which needs a helper process on the Mac. That breaks decision 3.
3. **An extension with its own tools (like Claude in Chrome).** Bots would get tools different from
   Browser Box, which breaks decision 1.

## How it works

```
bot agent ─stdio─ mcp-browser ─ browser.sock ─ bridge relay (secrets.rs) ─┐
                                                                          │ Box mode: box:5902 (today)
                                                                          │ Chrome mode:
                                         Playwright MCP (in a box container, Chrome-less)
                                           --cdp-endpoint http://127.0.0.1:9222
                                           └ socat → mounted unix socket → bridge CDP shim
                                                                          │ wss (paired token)
                                                         SwarmHub extension in Konrad's Chrome
                                                           chrome.debugger ↔ bot's tabs only
```

- **Extension (Manifest V3).**
  - **Permissions:** `debugger`, `tabs`, `tabGroups`, `storage`, `alarms`.
  - **Connection:** the service worker keeps one WebSocket to `wss://<server>/api/browser-chrome/socket`,
    with the token in the first message, never in the URL. A 20 s keepalive holds the MV3 worker open.
    It reconnects with backoff.
  - **Tabs:**
    - the bot works only in tabs inside a Chrome tab group named "SwarmHub · <bot name>", created on
      first use;
    - Konrad can drag a tab into the group to hand it over;
    - `chrome.debugger.attach` is only ever called on tabs in that group.
  - **Stopping:** Chrome's own "… is debugging this browser" bar (its wording is fixed by Chrome) shows while attached, and
    Cancel on it stops the bot. The extension's popup shows Connected / In control / Paused, plus a
    **Pause** switch that detaches everything and refuses new attaches until it is switched back on.
- **CDP shim on the bridge (new, Rust).** Playwright expects a whole browser: `Browser.getVersion`,
  `Target.setAutoAttach`, `Target.createTarget` and so on. `chrome.debugger` gives per-tab sessions.
  - The shim answers the browser-level calls itself and maps them onto the group's tabs:
    - `createTarget` creates a tab in the group;
    - `closeTarget` closes it;
    - each attached tab gets a session id, and per-session commands and events are forwarded through
      the extension.
  - This mirrors what Microsoft's Playwright MCP Bridge does in its relay (Apache-2.0; we may port its
    logic, with attribution).
- **The shim speaks HTTP and WebSocket.** With `--cdp-endpoint http://…`, Playwright first fetches
  `/json/version` and then opens the WebSocket it names, so the shim serves both over the mounted socket.
- **Playwright MCP placement.** It runs in a box container started in "remote Chrome" mode: the same image
  and Playwright MCP version as today, with Chrome, Xvfb and VNC not started.
  - `box-init.sh` gets a mode switch. Playwright MCP's CDP endpoint is a socat listener on
    127.0.0.1:9222 inside the box, forwarding to a unix socket that the bridge mounts in.
  - The network rules don't change and no new host dependency is needed.
  - `box-init.sh` must skip Chrome, Xvfb and VNC and the wait for port 9222 in this mode. The relay
    needs its own connect and start path for Chrome mode: today `relay::reconnect` always calls
    `boxes.connect(Service::Tool)`, which starts the full box.
- **Mode per holder bot.** A server setting `browser: "box" | "chrome"`, stored in its own `bot_state` key
  (not in `Settings`, so a rollback still reads `Settings`). It is switched in Details → Browser.
  - Switching restarts the bot's relay session; the relay already replays `initialize`.
  - If Chrome mode is set while the extension is offline, tool calls answer "Konrad's Chrome isn't
    connected (open Chrome on the Mac)". There is no silent fallback to the box.
- **Pairing.**
  - **Code:** the app asks for a one-time code, valid for 10 minutes and good for one use.
  - **Who may pair (my call):** the bridge has one shared bearer token, so bots could also request a
    code. To stop that, the extension's pairing attempt shows the person an approval card in the app
    ("Pair Chrome on <Mac> with <bot>?"), and the pairing completes only on Allow. Bots cannot answer
    the person's approval cards.
  - **Token:** the extension sends the code over the socket's first message and receives a 256-bit
    token. The server stores only its hash.
  - **Limits:** one paired Chrome per server; pairing again replaces the old one.
  - **Unpairing:** an Unpair button in the app revokes the token and closes the socket.
- **Auth and transport.**
  - Server address: the server's HTTPS name. For DMT that is its Tailscale address
    (`*.ts.net`, served by `tailscale serve`/Funnel).
  - `local_browser` in `main.rs` needs a narrow exemption for this one route: an extension's WebSocket
    always sends `Origin: chrome-extension://<id>` and cannot set `Authorization`. The route accepts only
    the pinned extension id's origin, and authenticates by the token in the first message.
  - The socket is accepted only with a valid token and only over TLS.
    A plain `http` server address is refused by the extension, except `localhost`.
  - The socket carries only CDP for the group's tabs. The extension rejects any CDP method in a small
    deny list (`Browser.close`, `Target.*` for targets outside the group, `Storage.clearDataForOrigin`,
    and others).

- **Take-over (my call).** The extension's Pause, or Konrad clicking Cancel on Chrome's bar, becomes
  the relay's existing take-over state: screenshot only (`WHILE_TAKEN`). `browser_take_back` stays
  offered and asks Konrad, through the app, to unpause. There is no Desktop tab in Chrome mode; the
  real Chrome window is the desktop.
- **Popups (my call).** A tab opened by a group tab (`window.open`, `target=_blank`) joins the group
  automatically and is offered to Playwright as a new page.
- **Files (my call).** Out of scope for the first version. In Chrome mode `browser_file_upload` answers
  "not available in Konrad's Chrome yet". Downloads land in the Mac's Downloads folder, and the bot is
  told the file name only.

## Constraints

- Server rules: the bridge never runs git and never deletes in agent repos (not relevant here, but it
  still holds).
- Version skew:
  - New routes are additive; old apps hide the Chrome option when the server doesn't report it.
  - No new field in `Settings` or in trigger config.
- Builds on the mini (`mbuild`). The extension is plain JS with no bundler, shipped inside the app at
  `Resources/ChromeExtension/`. The app's Browser panel has "Install in Chrome…", which opens the folder
  plus instructions for loading the unpacked extension.
- Chrome 116+ (MV3 WebSocket keepalive).

## Left to the builder

- The exact CDP method deny list. The shim's coverage, measured against Playwright MCP 0.0.86's calls.
  Popup wording and its looks.
- Whether the remote-Chrome box shares the existing box's container or is its own; one per server either
  way.
- Reconnect backoff numbers; the handling of Chrome sleep and wake.
