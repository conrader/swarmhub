<div align="center">

# SwarmHub

**The open-source Grok Bot alternative for Mac.**  
Run Claude Code, Codex, Antigravity CLI (beta), or OpenCode as persistent bots on your Mac or an SSH server — with private Browser Box, parallel worktree helpers, live checklists, and an iPhone companion.

**`$0` · Free forever (MIT).** Use your existing subscriptions or API keys. Your provider bills separately.

[![Latest release](https://img.shields.io/github/v/release/conrader/swarmhub?style=flat-square&label=release)](https://github.com/conrader/swarmhub/releases/latest)
![macOS 14 or later](https://img.shields.io/badge/macOS-14%2B-14161A?style=flat-square&logo=apple)
[![MIT license](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
[![GitHub stars](https://img.shields.io/github/stars/conrader/swarmhub?style=flat-square)](https://github.com/conrader/swarmhub)
[![Website](https://img.shields.io/badge/website-swarmhub.org-5b93ff?style=flat-square)](https://swarmhub.org)

**[Download for Mac](https://github.com/conrader/swarmhub/releases/latest)** · **[Interactive Demo](https://swarmhub.org/#workspace)** · **[Quick Start](#quick-start)** · **[Features](https://swarmhub.org/features/)** · **[vs Grok Bot](https://swarmhub.org/vs/grok-bot/)**

<br>

<img src="docs/readme/social-preview.png" alt="SwarmHub: your coding agents, as a team of bots. Jarvis has the helpers tests on Opus, design on Gemini and rename under it, and a script that runs on web-1. The Homebrew install command stands beside the window." width="880">

</div>

---

## At a Glance (`v0.8.279`)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/readme/workspace-preview-dark.svg">
    <img src="docs/readme/workspace-preview-light.svg" alt="Drawing of the SwarmHub window. Under Jarvis, two helpers work, one has answered, and a python3 script runs on web-1. The chat shows a plan with two of four steps done. The terminal of a helper is open on the right." width="1000">
  </picture>
</p>

| Pillar | What's built in |
| --- | --- |
| **Browser Box & Chrome on this Mac** | Give one designated **Browser bot** (`🌐`) a private containerized Chrome with low-latency **TigerVNC live view** & floating **pop-out window**, gliding bot cursor + live step narration (`browser_narrate`), blind saved-password autofill (`browser_fill_saved_login`, origin- and password-field-locked), per-bot `/files` volume & workspace uploads, instant **Take over**, Openbox WM + MCP tools for native Chrome UI popups, and automatic foreground-tab activation. Or pair **Chrome on this Mac** (125+) scoped strictly to a `SwarmHub · <bot>` tab group. |
| **Multi-Runtime Agent Teams** | Run **Claude Code**, **Codex** (Sol / Terra), **Antigravity CLI (beta)**, and **OpenCode** (OpenRouter, DeepSeek, Qwen, …) on this Mac or a remote macOS/Linux SSH server. One **Main bot (`★`)** creates specialist bots; switch models mid-thread without losing context, share **About you** context, and export/import Team Packs without secrets. |
| **A Sidebar That Shows the Work** | Bots are sorted by who needs you: **Needs you**, **Working**, **Finished**, **Resting**, and **Sleeping**. Helpers stand under their bot with its face, a dotted ring that turns while they work, a live timer, and their state and model (`Working · Opus`, `Working · Gemini`). One click opens a helper's **terminal**. Scripts a bot left running have a row of their own. Above the message box the bot says what it does: its plan's current step, **Its helpers are working**, or **Waking up…**. |
| **Parallel Worktree Helpers & Cross-AI Review** | Offload long tasks to up to **6 concurrent helpers**, each in its own isolated Git worktree (`--worktree`, 2-hour timeout for hard tasks). Before merging to `main`, dispatch a prompt-free, fail-closed **cross-provider `--review`** helper from a different AI provider with secrets masked first. |
| **Needs Attention & Autonomy** | Answer single-choice cards (with `Recommended` picks and explicit safe deadlines that never grant consent), multi-select questions, drafts, and email review cards **inline** in Needs Attention. Dismiss, hide until changed, or **Clear All** with Undo. Per-bot **Autonomy** levels: `Asks first`, `Asks when it matters` (**Auto mode** with automatic command reviewer), or `Does not ask`. |
| **Live Bot Checklists, Fleet Todos & Second Brain** | Bots report structured **live checklists** directly in chat, aggregated in a global **Fleet Todos** view (`GET /api/fleet/todos`) on Mac and iOS. **Project Notes (Second Brain)** lets bots propose reviewed, immutable notes indexed with native SQLite **FTS5 BM25 + `snippet()`** search on read-only WAL snapshots. |
| **Responsive Chat & Inter-Bot Comms** | Typing-aware **5-second Burst-Hold** coalescing on Mac & iOS (**Send now** / **Cancel**), harness-level **`reply_to` threading** & unanswered-question protection, priority-lane inter-bot outbox (`reply > ask > handoff > checkin > background_outcome > tell`) with instant Stop-hook wakes, collapsible `Wakes bot` / `For bot info` cards, direct `@` mentions, Quick-Ack, Tab suggestions, native multi-message selection, and **Fleet Notes**. |
| **Zero-Token Triggers, `/goal` Loops & Missions** | Server-kept **`/goal` loops** (up to 4 parallel sub-tasks + shared Goal Scratchpad) and scheduled **Missions** with daily budgets keep running while your Mac sleeps. Zero-token triggers watch GitHub checks, service health, signed webhooks (GitHub, Sentry, Linear, PagerDuty, MS Teams), IMAP email, and web/JSON/RSS-Atom diffs — plus **ntfy** and **Slack** alerts when SwarmHub is closed. |
| **Native Mac & iPhone Companion** | Native SwiftUI Mac app with **menu bar icon & Dock visibility modes**, branded macOS notifications with bot avatars (critical events by default), **AI Usage Limits + Server Load** popover, Sparkle + in-place server updates, one-click **iPhone access** setup, and a high-FPS **iPhone companion** over Tailscale ([built with Xcode](Apps/iOS/README.md#install-it-on-your-iphone) for now; no App Store or TestFlight link yet). |

Full capability breakdown: [docs/FEATURES.md](docs/FEATURES.md) · [swarmhub.org/features](https://swarmhub.org/features/).

---

## Quick Start

1. **Install on your Mac** (macOS 14+, signed & Apple-notarized Universal binary for Apple silicon and Intel):

   ```sh
   brew install --cask conrader/swarmhub/swarmhub
   ```

   Or download the `.dmg` from the [latest release](https://github.com/conrader/swarmhub/releases/latest) and drag SwarmHub to Applications.

2. <a id="try-the-sample"></a>**Try a 30-second handoff (zero model quota).**
   - Close the setup window on a fresh install and choose **Look around with sample bots**.
   - Patch opens with a release-notes request. Choose **Hand off to Scout**, then **Read Patch’s draft**.
   - Expand **Jarvis** to inspect its **tests** and **rename** helper sessions.

3. **Connect your own agents.** Install and sign in to Claude Code, Codex, Antigravity CLI (beta), or OpenCode on your Mac or a macOS/Linux SSH server. See [Set up your own bots](#set-up-your-own-bots) or the [interactive Setup Guide](https://swarmhub.org/setup/).

4. **Let your bots use a browser (optional).** Choose **Set up** when the setup window offers it, or later in the main bot’s **Details → Desktop** or **Settings → Servers → Browser Box**. On a Mac, SwarmHub sets up what the browser needs by itself: no administrator password, and other programs are not changed. OrbStack, Docker Desktop, or rootless Docker is used if it is already there. The main bot gets the browser; you can choose another **Browser bot** in Settings. On a Linux workspace server with rootless Docker you can also enable it from the CLI:

   ```sh
   swarmhub-herdr service browser enable
   ```

   If Docker runs as root, confirm in the app or pass `--allow-rootful` explicitly. A globe badge marks the browser bot — open **Details → Desktop** to watch live, pop out a floating window, or click **Take over**.

5. **Coming from Grok Bot?** Choose **Bring my Grok bot** to import instructions and recent local chat history (with automatic secret filtering and summarization). See [Switching from Grok Bot](#switching-from-grok-bot) and [SwarmHub vs Grok Bot](https://swarmhub.org/vs/grok-bot/).

If SwarmHub fits your workflow, [star it on GitHub](https://github.com/conrader/swarmhub) to help other developers find it.

---

## Recent Releases

Full release timeline: [swarmhub.org/features/#recent-releases](https://swarmhub.org/features/#recent-releases) · [docs/CHANGELOG.md](docs/CHANGELOG.md)

<!-- latest-release: written by scripts/release_sync.py -->
### [SwarmHub 0.8.279](docs/releases/v0.8.279.md) *(build 311)*
- Adds native GitHub integration across the workspace server, macOS, iOS, and web: one-click Device Flow sign-in through the public SwarmHub GitHub App (plus fine-grained PAT fallback), AES-256-GCM Vault token storage, per-bot access tiers (`none`, `read`, `comment`, `write`) with numeric repository ID allowlists, conditional `github_list`/`github_read`/`github_propose` MCP & CLI tools, human-approved `github_draft` cards with body-only edits and head-SHA/secret checks, and authenticated private-PR CI watches and triggers.
- Eliminates multi-second workspace write-lock stalls by rewriting `circuit_breaker::refresh_artifacts` (14.9 s → 31 ms) and `rules::newest_task` (2.2 s → 1.4 ms) onto existing indexes, capping SQLite WAL size at 64 MiB (`PRAGMA journal_size_limit`), and fixing the chat header/footer so a bot actively working on your newest message never shows as "ready".
- Fixes `agy_acp` sessions getting stuck in `queued_behind_active_work` after answering when a background task or timer outlives the reply, and eliminates frequent Browser Box "Connecting" hangs over slower links across macOS, iOS, and the workspace server.

[Everything in 0.8.279](docs/releases/v0.8.279.md)
<!-- /latest-release -->

### Earlier Highlights (`v0.8.258` – `v0.8.275`)
- **New look** ([v0.8.258](docs/releases/v0.8.258.md), [v0.8.259](docs/releases/v0.8.259.md)): the whole Mac app redrawn in 12 languages, bots sorted by who needs you, plans as cards with their steps, setup in two steps, and helpers under their bot with its face and a turning ring.
- **More to see in the sidebar** ([v0.8.260](docs/releases/v0.8.260.md), [v0.8.262](docs/releases/v0.8.262.md)): background scripts in plain words with their running time, a count of working bots and helpers, a Heartbeat per bot, and the same status, checklists and `@` mentions on iPhone.
- **WhatsApp and payment cards** ([v0.8.263](docs/releases/v0.8.263.md), [v0.8.264](docs/releases/v0.8.264.md)): a WhatsApp number per bot with approved contacts, and cards in the Vault that Browser Box fills only after you approve that one purchase.
- **Better memory** ([v0.8.265](docs/releases/v0.8.265.md), [v0.8.266](docs/releases/v0.8.266.md), [v0.8.268](docs/releases/v0.8.268.md)): short and cross-language messages are found again, with passcodes and keys kept out.
- **"Waking up…"** ([v0.8.269](docs/releases/v0.8.269.md)): you see at once that a delivered message is being picked up. **About you** holds 4,000 characters ([v0.8.271](docs/releases/v0.8.271.md)).
- **Sessions that survive an update** ([v0.8.272](docs/releases/v0.8.272.md) – [v0.8.275](docs/releases/v0.8.275.md)): helpers and code reviews keep running while the server updates; main Claude bots are being prepared for the same.

### Earlier Highlights (`v0.8.158` – `v0.8.162`)
- **[v0.8.162](docs/releases/v0.8.162.md):** Live bot checklists & global Fleet Todos on Mac and iOS, 5-second Burst-Hold & `reply_to` threading, priority-lane inter-bot outbox with instant Stop-hook wakes, Browser Box native Chrome popups, and FTS5 Second Brain search.
- **[v0.8.161](docs/releases/v0.8.161.md):** Self-healing Browser Box SSH reconnects with Retry UI, OrbStack & Docker Desktop path detection, prompt-free cross-AI `--review` helpers, 6 concurrent helpers by default, and collapsible `Wakes bot` / `For bot info` inter-bot cards.
- **[v0.8.160](docs/releases/v0.8.160.md):** Per-bot Browser Box `/files` staging & workspace uploads, macOS menu bar icon & Dock visibility modes, one-click iPhone access setup, direct-chat `@` mentions, native multi-message text selection, and quieter 100k/90k context rotation.
- **[v0.8.159](docs/releases/v0.8.159.md):** Visible Browser Box cursor with click ripples + `browser_narrate` pill, blind saved-password autofill (`browser_fill_saved_login`), floating pop-out window without reloading, and inline choices directly in Needs Attention.
- **[v0.8.158](docs/releases/v0.8.158.md):** TigerVNC continuous updates for Browser Box, built-in Project Notes (Second Brain) with immutable revisions, authoritative delivery state + workspace server load alongside AI usage limits, and email review cards.

---

## Why SwarmHub

| Where you work | When it fits | How you review the work |
| --- | --- | --- |
| Terminal with an agent CLI | You want direct control of one shell session in a project folder. | Read the CLI output in that session. |
| Cursor | You want an agent to edit the code that is open in your editor. | Inspect its changes and commands beside your code. |
| Web chat | You want to discuss a question, a screenshot, or an uploaded file in a browser. | Read the reply against what you put in the conversation. |
| Grok Bot | You want a hosted bot team in the cloud. | Read each bot's replies in the Grok Bot app. |
| **SwarmHub** | You want named CLI bots (Claude Code, Codex, Antigravity CLI beta, OpenCode) on your Mac or SSH server that keep running, browse privately, spin up parallel worktree helpers, and pass work to each other. Open source under MIT, `$0` forever, with built-in Grok Bot import. | Open a bot’s chat, follow its live checklist and tool steps, inspect Browser Box live, and answer inline choices and approvals in **Needs Attention**. |

---

## How It Works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/diagrams/overview-dark.svg">
    <img src="docs/diagrams/overview-light.svg" alt="The Mac app talks to the SwarmHub bridge on the Herdr server; the bridge talks to Herdr Core, which runs the agent programs; the agents report back through hooks." width="1080">
  </picture>
</p>

1. **You write to a bot.** The Mac app sends the message to the bridge (`swarmhub-herdr`) over HTTP with the server's access key. The bridge listens locally on its host, so remote servers are reached over an SSH port forward that the app manages automatically.
2. **The bridge hands it to Herdr Core,** which delivers it into the bot's agent (Claude Code, Codex, Antigravity CLI, or OpenCode). If the bot has no running agent yet, one starts automatically with the bot's instructions and structured MCP tools (`swarmhub-herdr mcp`).
3. **The agent works.** Lifecycle hooks report each tool call, live checklist updates, and streaming replies over one events stream so the Mac and iPhone apps stay in sync.
4. **The reply is saved** by the agent's Stop hook when the turn finishes, immediately waking waiting teammates over `replies.sock` and pushing the final message to connected clients.

Sending a message while the agent is answering steers the running turn. **Stop** sends the agent's own interrupt key. Full message flow, security boundaries, and code map: [docs/architecture.md](docs/architecture.md).

---

## Screens

The app draws these itself (`AgentApp --render-setup`) with sample content: no real server, name, or key appears in them. See more at [swarmhub.org/features](https://swarmhub.org/features/).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/workspace.png">
    <img src="docs/screenshots/light/workspace.png" alt="The SwarmHub window: Jarvis over the list of bots with two active helpers and a background script under it, and its chat showing the completed helper." width="880">
  </picture>
  <br><sub>One window: who works, what runs under each bot, and the chat.</sub>
</p>

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/chat-steps.png">
        <img src="docs/screenshots/light/chat-steps.png" alt="A bot at work: its plan as a card with two steps done, one running and one to go, and the bot on the message box saying what it does." width="420">
      </picture>
      <br><sub>The plan as a card, step by step, while the bot works.</sub>
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/helper-view.png">
        <img src="docs/screenshots/light/helper-view.png" alt="A helper opened from the sidebar: its steps, its reply and its terminal." width="420">
      </picture>
      <br><sub>A helper of a bot: steps, reply, and terminal.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/approvals.png">
        <img src="docs/screenshots/light/approvals.png" alt="An email from Legal that waits for Send, and a card payment in Browser Box that the Vault asks about." width="420">
      </picture>
      <br><sub>Emails and Vault requests wait for your decision.</sub>
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/chat-main-bot.png">
        <img src="docs/screenshots/light/chat-main-bot.png" alt="The main bot's chat: it split the work between three helpers and reports the first result." width="420">
      </picture>
      <br><sub>The main bot splits the work and reports back.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/projects.png">
        <img src="docs/screenshots/light/projects.png" alt="Settings, Servers, Projects: two project servers as cards, one with two projects, one that cannot log in." width="420">
      </picture>
      <br><sub>Project servers over SSH and per-bot folder access.</sub>
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/skills-library.png">
        <img src="docs/screenshots/light/skills-library.png" alt="The skill library: skills, agents, MCP servers, plugins and hooks, grouped by what needs a sync." width="420">
      </picture>
      <br><sub>The server's skill library, with security checks before an install.</sub>
    </td>
  </tr>
</table>

> **iPhone Companion:** Mirror your Mac sidebar's pins, sections, animated avatars, live checklists, global Fleet Todos, helpers, and Needs Attention approvals over Tailscale. See it at [swarmhub.org/features](https://swarmhub.org/features/).
>
> **Get the app:** it isn't on the App Store or TestFlight yet, so for now you build it from source with Xcode on a Mac: [install steps](Apps/iOS/README.md#install-it-on-your-iphone). Then, in SwarmHub for Mac, choose **Settings → Servers → Enable iPhone access**, and scan the QR code with the iPhone.
>
> **No Xcode?** Your iPhone can still get alerts today. Install the free [ntfy app](https://docs.ntfy.sh/subscribe/phone/), subscribe to a topic with a hard-to-guess name, and enter `https://ntfy.sh/your-topic` on the Mac under **Settings → Servers → Alerts when SwarmHub is closed**. Alerts go one way, so you answer on the Mac. The bot's name and the start of its message pass through the ntfy server, and anyone who knows the topic's name can read them.
>
> The [browser workspace](HerdrWorkspace/README.md#install-the-browser-workspace) can't stand in for the app yet: the server answers browsers only at its own `localhost` address, so the Tailscale address doesn't open in Safari.

---

## Set Up Your Own Bots

The native Mac app requires macOS 14 or later. The machine that runs your bots needs at least one agent CLI installed and signed in: **Claude Code**, **Codex**, **Antigravity CLI (beta)**, or **OpenCode**.

1. **Open SwarmHub.** On a fresh install the setup window opens automatically (or open it anytime with **Set up…** in `⌘K`). To run from source on a Mac with Xcode, run `./scripts/run.sh`.
2. **Choose where bots run.** Pick **This Mac** or **A server**, then **Continue**. On this Mac, **Set Up This Mac** installs Herdr Core and the SwarmHub workspace service. For a remote macOS or Linux server, enter your SSH host and click **Connect** (**Set up on server** installs the workspace service automatically). See the [server setup guide](docs/guide.md#get-started).
3. **Create the main bot.** Choose **Create a bot**, name it, and pick its **AI** and **Model**. **Model** defaults to **Recommended** (Sol then Terra on Codex, Sonnet on Claude Code, or your connected OpenCode provider default such as OpenRouter, DeepSeek, or Qwen).
4. **Send a first task.** Try **Draft release notes** in the new bot's chat and compare with [the sample output](docs/guide.md#release-notes-example). Your agent provider handles billing.

### Switching from Grok Bot

Choose **Bring my Grok bot**, select a bot, and review available history from the local cache. The archive stays readable on your Mac; the new bot receives the imported instructions and a secret-filtered summary of recent conversation before its first reply so it can pick up seamlessly. See the full comparison at [swarmhub.org/vs/grok-bot](https://swarmhub.org/vs/grok-bot/).

---

## Documentation

| Document | What it covers |
| --- | --- |
| [Guide](docs/guide.md) | Setup and everyday use. |
| [Architecture](docs/architecture.md) | Components, message flow, security boundaries, and code map. |
| [Features](docs/FEATURES.md) · [Limits](docs/ROADMAP-AND-LIMITS.md) | Full capability list and current boundaries. |
| [How bots communicate](docs/bot-communication.md) | Server-side handoffs, check-ins, limits, and promises. [Implementation](docs/architecture.md#communication-the-target-and-today). |
| [Approvals](docs/approvals.md) | Autonomy levels, Auto mode, and automatic command reviewer design. |
| [Updates](docs/updates.md) | Sparkle app updates, self-updating workspace server, trust model, and release steps. |
| [The bridge's manual](HerdrWorkspace/README.md) | Running `swarmhub-herdr`, HTTP API, agent templates, helpers, projects, and the browser workspace. |
| [iPhone companion](Apps/iOS/README.md) | SwarmHub for iPhone over Tailscale: how to build and install it, connect it, and what it does. |
| [Agent QA on Mac](docs/agent-qa.md) | Drive a sample workspace, explore UI behavior, and replay findings with screenshots. |
| [Technical reference](docs/reference.md) | Build instructions, files on disk, CLI flags, and card syntax. |
| [Changelog](docs/CHANGELOG.md) | Full version history. |

## Status

- **Platforms:** Native apps for Mac and [iPhone](Apps/iOS/README.md) (companion over Tailscale, built from source until there is an App Store or TestFlight link). There is no Windows, Linux, or Android app yet. External alerts when SwarmHub is closed use ntfy or Slack webhooks (**Settings → Servers**). The workspace server also serves a [browser workspace](HerdrWorkspace/README.md) to the same agents.
- **Servers:** One workspace server per app; switch anytime via **Settings → Servers → Change server…** (or install Codex/OpenCode from **Settings → Servers**). See [Updates](docs/updates.md). "Get a ready-made server from us" in setup is marked "Coming soon".
- **Security model:** All agents on a server run as one OS account; per-bot project/helper settings are bookkeeping, not OS-level isolation. See [Trust and security](docs/architecture.md#trust-and-security).
- **Rich input:** Paste screenshots (`⌘V`) or attach files and documents in chat; supported agent runtimes receive them alongside your prompt.

## Repository

| Path | What it is |
| --- | --- |
| `Sources/AgentApp`, `Tests/AgentAppTests` | The Mac app (Swift, SwiftUI) and its tests (`swift test` on a Mac). |
| `HerdrWorkspace/` | The bridge (`swarmhub-herdr`) and the browser workspace (Rust). |
| `Apps/iOS/` | SwarmHub for iPhone: bots, chats, Fleet Todos, missions, and approvals over Tailscale; see [Apps/iOS/README.md](Apps/iOS/README.md). |
| `scripts/` | Build, run, packaging, and release scripts for the Mac app and bridge, plus Grok Bot export tools. |
| `Resources/` | The app's `Info.plist`, entitlements, icons, and avatars. |
| `Vendor/BotAvatarsKit` | The vendored avatar library. |
| `docs/` | Guide, architecture, reference, feature list, limits, release notes, diagrams, and screenshots. |

## Credits & License

Bot avatars use [BotAvatarsKit](https://github.com/Jakubantalik/Libraries.dev/tree/a27566557b4def79bcdcedc71858c0fb28020b6d/packages/bot-avatars/ports/ios/BotAvatarsKit) by **Jakub Antalik (Libraries.dev)**, licensed under [MIT](Vendor/BotAvatarsKit/LICENSE).

[Third-party notices](THIRD-PARTY-NOTICES.md) · [Project license (MIT)](LICENSE)
