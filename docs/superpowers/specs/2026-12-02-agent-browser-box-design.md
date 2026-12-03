# A browser for each bot: the browser box

Status: approved by Konrad · 2026-12-02 · branch `feat/agent-browser-box`

## Intent

A bot needs a browser of its own: to read and act on websites, sign in where it has to, and fill in forms. Konrad wants to
**watch what is on its screen, take over** when it needs a person, and **move a Chrome profile with its passwords** into
it so the bot starts signed in. It must **run on a Mac or on any server**, and the browser must live in a **container
isolated from everything else** on that machine.

For now the box holds **the browser only**. The agent keeps running where it runs today (in Herdr Core, on the host) and
drives the browser in the box from outside.

## Goals

- One **browser box** per bot: a Linux container with Chrome and a private screen, kept between sessions (its profile
  survives a restart, so sign-ins last).
- The bot's agent can **use it as a tool** (open a page, read it, click, type, take a screenshot), whatever program it
  runs on: Claude Code, Codex, Gemini CLI, OpenCode.
- A person can **watch** the box's screen live and **take over** keyboard and mouse, from the Mac app and from the
  browser workspace. Taking over pauses the agent's browser tool until the person hands back.
- A person can **move a Chrome profile into the box**: sign-ins (cookies) and saved passwords, plus bookmarks.
- Works where the bridge runs: **macOS** (Apple's `container`, or Docker/OrbStack) and **Linux** (Docker or Podman).
  *As built (plan 1):* Docker-compatible runtimes only (OrbStack, Docker Desktop, Docker Engine). Podman is refused until
  its network isolation is verified like Docker's (its host bridge gets the internal network's gateway address), and
  Apple's `container` is refused because it cannot attach a second network or publish a loopback-only port.
- The existing desktop features keep working on the new screen: one controller at a time, view-only watchers, **Teach a
  task**.

## Non-goals (for now)

- Putting the agent itself, its terminal or its files in the box.
- A browser for helpers. Helpers of a bot do not get the box in the first version (see "Left to the builder").
- Using the host's own desktop or the person's own Chrome. Nothing here drives the Mac's screen.
- Replaying recorded clicks (parked earlier in this work).

## Anti-goals (a failure even if it works)

- The box can reach the bridge, Herdr Core, the host's other services, or the local network. It may reach the internet
  and nothing else.
- One bot can reach another bot's browser, or anyone on the machine can drive a box without the bridge's say-so.
- Passwords or cookies leave the person's Mac in the clear, are written into SwarmHub's history, or are shown to the
  agent as text.
- The feature turns itself on. It is off until a person enables it for a server.
- A box keeps running and using memory after the bot stopped needing it.

## Constraints

- Container runtimes: Apple's `container` (macOS 26, Apple silicon), any Docker-compatible CLI (Docker Desktop,
  OrbStack, Colima, Docker Engine), Podman. This MacBook has none installed today; setup must say what to install.
- On a Mac the container is a small Linux virtual machine, so the box is a Linux browser everywhere.
- Chrome on macOS encrypts saved passwords and cookies with a key held in the macOS Keychain ("Chrome Safe Storage").
  A Linux Chrome cannot read a copied Mac profile as it is. Moving a profile therefore means decrypting on the Mac (with
  the person's approval at the Keychain prompt) and writing it again in the form the box's Chrome reads.
- The box may run on any server a person points it at, the Mac Mini included (Konrad, 2026-12-02): it drives only a
  browser inside a container, never a Mac's own screen. It is off unless enabled per server.
- The agent can read whatever the browser shows. Any password Chrome fills in on a page can be read by the agent from
  that page. This is inherent to giving an agent a signed-in browser and is stated in the app where profiles are moved.

## Approaches considered

- **A. Our own browser box, built on SwarmHub's existing private screen** (chosen by Konrad). A container image we build
  and publish with Chrome, the X11 screen (Xvfb) and the screen sharer (x11vnc) the Linux desktop already uses, and a
  browser tool for agents inside it. The bridge starts and stops one box per bot through whichever container runtime the
  machine has. Watching, take-over and teaching carry over; the Mac app gains a Desktop view. Most work, but everything
  stays ours and fits how SwarmHub already works.
- **B. A ready-made browser image** (Kasm's Chrome, Selenium's Chrome with noVNC). Faster to start, but we would depend on
  another vendor's image, updates and viewer, lose our take-over rules and teaching, and embed a foreign viewer.
- **C. Plain Chrome with a separate profile, no container.** Not isolated, and no screen to watch on a server. Dropped.

## The design

### The box

- An image `swarmhub-browser` built from this repo (`HerdrWorkspace/browser-box/`), published to GitHub's container
  registry and used **by digest**, pinned in the bridge release, so a bridge only ever runs the image it was released
  with. Debian slim; Xvfb; x11vnc; Chrome (Google Chrome where it exists for the architecture, Chromium otherwise; see
  Left to the builder); Node and Playwright's MCP server; a tiny init that starts them in order and stops them all on
  exit.
- Inside, it reuses the runner logic of `run-desktop` (`desktop_runner.rs`): private Xauthority cookie, Xvfb on a fixed
  1280x800 screen, two x11vnc servers, view-only and control.
- **How the bridge reaches the box** *(builder's call, made in review)*: on a Mac the box is inside a Linux virtual
  machine, where a Unix socket on a shared folder cannot be reached from macOS, and rootless Podman remaps user ids. So
  the box publishes its three services (view-only screen, control screen, browser tool) as TCP ports on the host's
  loopback address only, each guarded by a random secret made per box start and held only by the bridge (VNC
  password for the screens, bearer token for the tool). Another process on the machine can see the ports but cannot use
  them without the secret. The bridge's desktop transport (`desktop.rs`) relays from those ports instead of the Linux
  desktop's sockets; tickets, the single-controller rule and view-only watchers stay as they are.
- Chrome runs with a profile in a **named volume per bot** (`swarmhub-browser-<bot id>`), with
  `--password-store=basic` so the profile's encryption does not depend on a keyring that does not exist in the box.
- The browser tool for agents is Playwright's MCP server, **running inside the box** and attached to that Chrome. The
  Chrome DevTools port never leaves the box.
- A Chrome policy in the image blocks the pages that reveal saved passwords (`chrome://password-manager`,
  `chrome://settings/passwords` and their aliases), since `--password-store=basic` has no operating-system prompt in
  front of them. *(Builder's call, made in review.)* The agent keeps Playwright's other tools, including running
  JavaScript on a page; a signed-in browser that a page can read is accepted (see Constraints).
- Runs as a non-root user, read-only root filesystem except the profile volume and a tmpfs, no added capabilities,
  memory and CPU limits (proposal: 2 GB, 2 CPUs), no host mounts other than the socket folder.
- Network: outbound internet only. The box must not reach the host, the bridge, Herdr Core, or private address ranges
  (10/8, 172.16/12, 192.168/16, 169.254/16, 100.64/10 for Tailscale, ::1, fc00::/7). How this is enforced differs per
  runtime (see Left to the builder); the bridge refuses to start a box on a runtime where it cannot.

### The bridge

- A new module `browser_box` with a small runtime adapter: `apple-container`, `docker` (any Docker-compatible CLI),
  `podman`. *(Builder's call, made in review.)* On Linux, rootless Podman or rootless Docker is preferred and setup
  recommends it; a rootful Docker is used only when the person enables the box on that server knowing it gives the
  bridge's account root-equivalent access, and setup says so in those words. It finds the runtime, pulls the pinned image, creates the per-bot volume, starts and stops boxes, and reports
  state.
- A box starts **on first use** (the agent's first browser call, or a person opening Desktop) and stops after a quiet
  period (proposal: 15 minutes with no agent call and no viewer), or when the bot is deleted (volume removed too, after
  a confirmation in the app).
- **Turning it on** is per server, by a person: `swarmhub-herdr service browser enable|disable|status` and the same in
  the app's server settings. Off by default.
- **The agent's tool**: when a bot whose server has the box enabled starts, its agent is given one more MCP server,
  `browser`, started the way SwarmHub's own MCP server is today: a stdio subprocess (`swarmhub-herdr mcp-browser`) that
  inherits the session's `SWARMHUB_JOURNAL` and `SWARMHUB_LAUNCH_KEY`, asks the bridge for its bot's box (starting it if
  needed), and relays calls to the box's tool port with the secret. The agent never sees the port or the secret. Each
  agent program gets it through the config it already takes (`--mcp-config` for Claude Code, Codex's config flags,
  Gemini and OpenCode settings), next to SwarmHub's own MCP server.
- **No approvals for browser actions** (Konrad, 2026-12-02): the agent's browser tool is allowed without asking, in every
  agent program and whatever the bot's approval settings, so browsing never stops for a prompt. Watching and take-over
  are the person's control.
- **Take-over pauses the tool**: while a person holds control, the bridge answers the agent's browser calls with "A
  person has control of the browser; wait and try again," and the agent's turn shows that it waits.
- **Watching** reuses `desktop.rs`: ticket, WebSocket, the 64 KiB frames, the single-controller rule, view-only
  watchers. The endpoint resolves to the bot's box sockets instead of a launch's folder. The `status` route says
  whether a box exists, runs, or is off.

### Moving a Chrome profile (Mac app)

- **Desktop → Move a Chrome profile…** lists the Chrome profiles on this Mac by their names.
- After the person picks one and confirms, the app reads Chrome's "Chrome Safe Storage" key (macOS asks the person to
  allow it), decrypts the profile's saved passwords and cookies, and makes a **transfer package**: the passwords,
  cookies and bookmarks in the form the box's Chrome reads, encrypted with a one-time key.
- The package goes to the bridge over the app's normal authenticated connection, is written into the bot's profile
  volume **while the box is stopped**, and the one-time key is thrown away. Nothing is written to SwarmHub's history,
  logs or the Vault.
- **Only the sites the person ticks move** (Konrad, 2026-12-02). The app lists the profile's sites (by the passwords and
  sign-ins it holds), none ticked to start with, with a search box; the passwords and cookies of the ticked sites go in
  the package, nothing else. Bookmarks move only when the person ticks "Bookmarks". The app shows a plain warning first:
  the bot will be signed in to these sites and can read what its browser shows. Moving again adds sites; a site can be
  removed from the box later.
- **First version (0.8.151): importing a passwords CSV exported from Chrome** (Konrad, 2026-12-04: the agent must be
  able to use the passwords from our Chrome). Desktop → Import passwords from Chrome export… reads the CSV into
  memory, lists its sites with none ticked, shows the warning, and sends only the ticked sites' logins to
  `POST /api/browser-boxes/{bot}/passwords`. The bridge stops the box (starting it once first when Chrome has not made
  its password database yet) and writes them into the profile's `Login Data` from a one-off container of the box
  image (no network, the profile volume only, logins on stdin), in Chrome's `basic` (`v10`) form. The box stays
  stopped. Nothing is logged or kept; the app offers to move the CSV to the Trash afterwards. Cookies, bookmarks and
  moving a profile straight from Chrome remain later additions, as does moving from a non-Mac machine.

### The Mac app

- A **Desktop** tab in a bot's Details, for bots on servers with the box enabled: the live screen (noVNC, already
  vendored in `web/vendor/novnc.js`, in a web view), **Take over / Return to watching**, **Teach a task**, the box's
  state (Stopped, Starting, Running, Off on this server) with Start and Stop, and **Move a Chrome profile…**.
- In chat, while the agent uses the browser, a one-line note above the message box ("Using its browser · Watch") opens
  the Desktop tab.
- Server settings: Browser box On/Off, which runtime was found, and what to install when none was.

### The browser workspace (web)

- The existing Details → Desktop view works for bots with a box, unchanged apart from the endpoint.

## Left to the builder

- **Chrome or Chromium.** Google Chrome is published for Linux x86-64; on Apple silicon the box is arm64. Check whether
  Google ships Chrome for Linux arm64 now. If not, use Chromium there, and note that Google sign-in sync does not work in
  Chromium builds (the profile move above does not depend on it).
- **Network blocking per runtime.** Docker and Podman: a dedicated network plus egress rules, or a filtering proxy the
  box must use. Apple `container`: check what its networking allows. The requirement is the anti-goal above; the
  mechanism is the builder's, and the bridge must refuse to run where it cannot enforce it.
- **The exact form of the transfer package** and how cookies and passwords are rewritten for the box's Chrome version
  (the `v10`/`basic` scheme on Linux, and the Cookies and Login Data database versions). Pin to the Chrome version in the
  image; refuse a profile from a Chrome version the importer does not know.
- **Helpers.** First version: none. If added: helpers share their bot's box, one tab each.
- Idle timeout, memory and CPU limits: the numbers above are proposals.
- Image build in CI, multi-architecture (amd64, arm64), signing.
- Tests: a runtime adapter test against a fake CLI; a real-box smoke test (start, the agent tool opens a page, a viewer
  sees it, take-over pauses the tool, network to 127.0.0.1 and the LAN refused, stop removes the box); the profile move
  against a test profile with a known password and cookie.

## Decided

- Browser actions are never sent for approval.
- Only ticked sites move from a Chrome profile.
- The box may run on any server a person enables it on, the Mac Mini included.
