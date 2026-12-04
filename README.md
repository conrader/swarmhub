# SwarmHub

[![Latest release](https://img.shields.io/github/v/release/conrader/swarmhub?style=flat-square&label=release)](https://github.com/conrader/swarmhub/releases/latest)
![macOS 14 or later](https://img.shields.io/badge/macOS-14%2B-14161A?style=flat-square&logo=apple)
[![MIT license](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
[![GitHub stars](https://img.shields.io/github/stars/conrader/swarmhub?style=flat-square)](https://github.com/conrader/swarmhub)

SwarmHub is an open-source Grok Bot alternative for Mac. Run Claude Code, Codex, Antigravity CLI (beta), or OpenCode as persistent bots on your Mac or an SSH server. Follow tool steps in chat, hand work to another bot, or bring over an existing Grok Bot conversation.

**Browser Box** gives the bot you choose a private Chrome. Watch it live or take over from the Mac app.

**$0 · Free forever (MIT).** Use your existing subscriptions or API keys. Your provider bills separately.

**[Download for Mac](https://github.com/conrader/swarmhub/releases/latest)** · [Quick start](#quick-start) · [Website](https://swarmhub.org) · [Features](docs/FEATURES.md) · [Guide](docs/guide.md)

<img src="docs/readme/social-preview.png" alt="Jarvis creates a Legal bot and proposes a Payments bot in SwarmHub. The Homebrew install command appears beside the chat." width="880">

## Quick start

1. **Install on your Mac.** Download the `.dmg` from the [latest release](https://github.com/conrader/swarmhub/releases/latest), open it, and drag SwarmHub to Applications. The signed, Apple-notarized build runs on Apple silicon and Intel Macs with macOS 14 or later. You can also install with Homebrew:

   ```sh
   brew install --cask conrader/swarmhub/swarmhub
   ```

2. <a id="try-the-sample"></a>**Try a handoff.** The local sample takes about 30 seconds and uses no model quota.

   - Close the setup window on a fresh install and choose **Look around with sample bots**.
   - Patch opens with a release-notes request. Choose **Hand off to Scout**, then **Read Patch’s draft**.
   - Expand **Jarvis** to inspect its **tests** and **rename** sessions.

3. **Connect your own agents.** Install and sign in to Claude Code, Codex, Antigravity CLI (beta), or OpenCode on the Mac or the macOS or Linux server where your bots will run. Follow [Set up your own bots](#set-up-your-own-bots).

4. **Try Browser Box.** Turn it on and pick the **Browser bot** in **Settings → Servers → Browser Box**. On a Linux workspace server with rootless Docker, you can also turn it on from the server with this command.

   ```sh
   swarmhub-herdr service browser enable
   ```

   If Docker runs as root, enabling Browser Box gives the SwarmHub account root-equivalent access. Confirm in the app or explicitly allow it with `--allow-rootful`.

   A globe badge marks the browser bot. Open its **Details → Desktop** to watch Chrome or click **Take over** to use it yourself.

Coming from Grok Bot? Choose **Bring my Grok bot** to import instructions and recent chat history. See [Switching from Grok Bot](#switching-from-grok-bot).

If the sample fits your workflow, [star SwarmHub on GitHub](https://github.com/conrader/swarmhub) to help other developers find it.

## Recent releases

[SwarmHub 0.8.155](docs/releases/v0.8.155.md) (build 189, workspace server 0.2.63).

- **Routine decisions and recommendations.** Bots handle routine decisions and mark the recommended option on single-choice cards.
- **Independent review.** Bots ask a helper from a different AI provider to review changes before merging to `main`.
- **Parallel helpers.** Helpers can work in their own Git worktrees. By default, up to 6 run at once, and hard tasks get 2 hours before a silent helper is stopped.

[SwarmHub 0.8.154](docs/releases/v0.8.154.md) (build 188, workspace server 0.2.62) uses one workspace server per app. Choose **Change server…** in **Settings → Servers** to replace it.

- **Comms.** Trigger events are batched by bot and held while it sleeps. Change a trigger’s limits in place through the workspace API. Hand-offs survive automatic restarts and the app’s **Restart** button.
- **Chat.** Busy or slow bots can send a short acknowledgement. Messages sent in quick succession are joined, and **Tab** inserts the suggested next message. Stale choice cards close and appear greyed out.
- **Reliability.** The server keeps helper and job results for later delivery and masks secrets in history. The Details panel keeps its width across chats and relaunches.

## Why SwarmHub

| Where you work | When it fits | How you review the work |
| --- | --- | --- |
| Terminal with an agent CLI | You want direct control of one shell session in a project folder. | Read the CLI output in that session. |
| Cursor | You want an agent to edit the code that is open in your editor. | Inspect its changes and commands beside your code. |
| Web chat | You want to discuss a question, a screenshot, or an uploaded file in a browser. | Read the reply against what you put in the conversation. |
| Grok Bot | You want a hosted bot team in the cloud. | Read each bot's replies in the Grok Bot app. |
| **SwarmHub** | You want named CLI bots (Claude Code, Codex, Antigravity CLI (beta), OpenCode) on your Mac or SSH server that keep running and pass work to each other. Open source under MIT, $0 forever, with built-in Grok Bot import. | Open a bot’s chat, expand its tool steps, and answer pending approvals in **Needs Attention**, when supported. |

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/diagrams/overview-dark.svg">
  <img src="docs/diagrams/overview-light.svg" alt="The Mac app talks to the SwarmHub bridge on the Herdr server; the bridge talks to Herdr Core, which runs the agent programs; the agents report back through hooks." width="1080">
</picture>

1. **You write to a bot.** The Mac app sends the message to the bridge over HTTP, with the server's access key. The bridge answers on its own machine only, so a server is reached through an SSH port forward, which the app can open itself.
2. **The bridge hands it to Herdr Core,** which types it into the bot's agent: a terminal running Claude Code, Codex or another agent program. If the bot has no agent yet, one is started first, with the bot's instructions.
3. **The agent works.** Hooks that the bridge gave the agent program report each tool call and, for Codex and for Claude Code templates that turn it on, the reply so far. The app follows them on one events connection and shows the reply as it is written, with the tool calls as steps under it.
4. **The reply is saved** by the agent program's own Stop hook when the turn ends, and the bridge sends it to the app.

A message you send while the agent answers goes into the running answer (steer). **Stop** presses the agent's own interrupt key.

The full picture, with the message flow, the security boundaries and a map of the code, is in [Architecture](docs/architecture.md).

## What you can do

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/chat-main-bot.png">
  <img src="docs/screenshots/light/chat-main-bot.png" alt="SwarmHub Mac chat showing a team of specialist bots with inline approval cards." width="760">
</picture>

- **Browser Box.** You choose one browser bot in Settings, and a globe badge marks its avatar. Open its **Details → Desktop** to watch, take over, or import passwords for selected sites from a Chrome export. Chrome fills them in, and the browser tool masks their plain-text values in its answers.
- **Pick up where you left off.** Bot and group chats open at the earliest unread reply.
- **Needs Attention.** Find open choices, drafts, and approvals across your bots. Dismiss an item or hide it until it changes. **Clear All** clears failed sends and CI failures.
- **Choice deadlines.** If nobody answers a card by its deadline, the server sends its explicit safe default once. A default never grants consent.
- **AI usage limits.** The **AI usage limits** popover shows Claude and Antigravity usage and limits alongside Codex.
- **Fleet notes and quiet messages.** Set a fleet note in server settings to share a fact on every bot’s next turn. Quiet messages between bots can wait for the next turn. Mark a message urgent to wake its recipient.
- **Missions.** Give a bot recurring work on a schedule, with an optional daily budget. Read cycle reports, track progress, and pause or resume the mission.
- **Fleet health.** The workspace rotates idle sessions with large contexts and flags sleeping bots with active missions and goals stuck waiting.
- **Antigravity for Gemini models.** Antigravity CLI (beta) replaces Gemini CLI. Existing Gemini CLI bots move to Antigravity with their chats. Install Antigravity CLI on the bot’s machine, then sign in through SwarmHub.
- **Auto mode and per-bot autonomy levels.** Auto mode is on by default: bots work inside their sandboxes and an automatic command reviewer handles routine wider-access requests. Set **Details → Approvals → Autonomy** per bot (or across the whole server) to **Asks first**, **Asks when it matters**, or **Does not ask**.
- **Server-kept & multi-bot `/goal` loops.** Start `/goal` with optional `--steps`, `--budget` / `--goal-budget`, and file attachments; the server steps the goal even while your Mac sleeps. Lead bots can fan out up to 4 parallel sub-tasks with a shared Goal Scratchpad, cross-provider review gate, and inline **Approve & Run** under **Asks first** autonomy.
- **Structured MCP tools and on-demand helpers for Claude Code, Codex, and OpenCode.** These runtimes automatically register SwarmHub's local stdio MCP server (`swarmhub-herdr mcp`), giving bots typed tools for teammate handoffs, check-ins, promises, goal reporting, server triggers, and spawning/steering/stopping short-lived coding helpers on demand. Helpers show under their parent bot with live steps and terminal peek.
- **Zero-token triggers & external alerts.** Watch GitHub checks, service health, signed webhooks from GitHub, Sentry, Linear, PagerDuty or Microsoft Teams (narrowed by field filters), new mail in an IMAP mailbox (Gmail, iCloud, Outlook, Fastmail…, filtered by sender and subject), and web pages, JSON endpoints or RSS/Atom feeds (a changed page, a phrase appearing, a changed value, new items) without burning tokens until something happens (cooldown deduplication, daily action caps, consecutive-failure circuit breaker), and send ntfy or Slack alerts when SwarmHub is closed.
- **Finish a task in Mac chat.** Pasted screenshots (`⌘V`) and other image messages appear as soon as you press Send. If a send fails, retry from the message. Review permission requests, answer terminal prompts, and open published files or Pages in chat.
- **Choose where bots run.** Use this Mac or a remote macOS or Linux workspace server over SSH, with **Set up on server** and dynamic local port forwarding.
- **Keep a team of bots.** Each bot has its own name, avatar, instructions, AI runtime, and model—switch models mid-thread without losing context, or export/import shareable Team Packs without secrets.
- **Let the main bot build the team.** Each server has one main bot, marked with a star. It creates other bots, at once or after asking you. Any other bot that wants a new bot asks the main bot.
- **Tell your bots about yourself once.** Use **Get to know me** to start an optional introduction. What it learns is kept as **About you**, a short text every bot reads. Nothing is added without your OK, and you can edit it in **Settings → General**.
- **Work on projects on other servers.** Add the servers your projects live on, name folders on them as projects, and choose for each bot which it may use.
- **Share skills.** A server's library of skills, agents, MCP servers, plugins and hooks ([skillshare](https://skillshare.runkids.cc)) is managed in the app: sync it, switch things on and off, install skills from a repository after a security check, update and remove them.
- **Update in place.** **Settings → Software Update** updates the Mac app through Sparkle and can update the workspace server (`swarmhub-herdr`) and Herdr Core. See [Updates](docs/updates.md).
- **iPhone companion.** The bot list mirrors the Mac sidebar’s pins, sections, animated avatars, working state, and helpers under their bots.
- **Also in the app:** group chats with `@Name`, scheduled routines, import from Grok Bot, and local sample bots.

Details: [Features](docs/FEATURES.md).

## Set up your own bots

The native app requires macOS 14 or later. The machine that runs your bots needs at least one agent CLI installed and signed in: Claude Code, Codex, Antigravity CLI (beta), or OpenCode.

1. **Open SwarmHub.** On a fresh install the setup window opens by itself. Later, open it with **Set up…** in the quick switcher (⌘K). To run from source instead, use `./scripts/run.sh` from a checkout on a Mac with Xcode.
2. **Choose where bots run.** Pick **This Mac** or **A server**, then **Continue**. On a Mac that is not set up yet, **Set Up This Mac** installs Herdr Core and the SwarmHub service. For a server, enter the SSH host you use in Terminal and press **Connect**; if the workspace is not installed there yet, **Set up on server** installs it. See the [server setup guide](docs/guide.md#get-started).
3. **Create the main bot.** Choose **Create a bot**, name it, and pick its **AI** and **Model**. **Model** starts on **Recommended**, shown with a model name or **agent default**. On Codex that is a model from the Sol family (IDs such as `gpt-6.2-sol`) when your account offers one, then Terra, then the first model listed. On Claude Code it is Sonnet when offered. On OpenCode it is the default of the provider you connected there, such as OpenRouter, or you can pick a listed model such as DeepSeek or Qwen. Create the bot to open its chat immediately, or use **More options** for the optional steps.
4. **Send a first task.** In the new bot’s chat, choose **Draft release notes**, edit the changes, and press Send. The finished reply shows elapsed time, observed tool calls, and the launch model when the server reports it. Compare the answer with [the sample output](docs/guide.md#release-notes-example). Your agent provider handles billing.

## Migration

### Switching from Grok Bot

Choose **Bring my Grok bot**, select a bot, and review the available history. You can import recent messages from the local cache. The archive stays readable on your Mac. The bot’s new agent gets the imported bot’s instructions and reads the imported conversation before its first reply, so it can carry on; a long conversation is summarised first.

## Screens

Rendered by the app (`AgentApp --render-setup`) with sample content. No real server, name or key appears in them.

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/setup-where.png">
        <img src="docs/screenshots/light/setup-where.png" alt="The setup window: where should your bots run? This Mac, A server, a ready-made server marked Coming soon, and Advanced." width="400">
      </picture>
      <br><sub>The setup window: where bots run.</sub>
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/setup-main-bot.png">
        <img src="docs/screenshots/light/setup-main-bot.png" alt="The setup window: the main bot, its AI and model." width="400">
      </picture>
      <br><sub>The main bot, its AI and its model.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/helper-view.png">
        <img src="docs/screenshots/light/helper-view.png" alt="A helper, opened read-only: its task, steps, latest reply and terminal." width="400">
      </picture>
      <br><sub>A helper, opened read-only.</sub>
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/projects.png">
        <img src="docs/screenshots/light/projects.png" alt="Settings, Servers, Projects: two project servers as cards, one with two projects, one that cannot log in." width="400">
      </picture>
      <br><sub>Project servers and projects.</sub>
    </td>
  </tr>
</table>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dark/chat-steps.png">
    <img src="docs/screenshots/light/chat-steps.png" alt="A chat while the bot works: the line under its name says Working, Running a command, step 2, and the command." width="760">
  </picture>
</p>
<p align="center"><sub>While the bot works, the chat names the step it is on.</sub></p>

## Documentation

| Document | What it covers |
| --- | --- |
| [Agent QA on Mac](docs/agent-qa.md) | Drive a sample workspace, explore UI behavior, and replay findings with screenshots. |
| [Guide](docs/guide.md) | Setup and everyday use. |
| [Architecture](docs/architecture.md) | The pieces, how a message travels, what is enforced in code, the security boundaries, where the code is. |
| [The bridge's manual](HerdrWorkspace/README.md) | Running the bridge, its HTTP API, agent templates, helpers, projects, the browser workspace. |
| [How bots communicate](docs/bot-communication.md) | Server-side handoffs, check-ins, limits and promises. [Implementation](docs/architecture.md#communication-the-target-and-today). |
| [Approvals](docs/approvals.md) | Autonomy levels, Auto mode, and command reviewer design. |
| [Features](docs/FEATURES.md) · [Limits](docs/ROADMAP-AND-LIMITS.md) | What the Mac app does, and what it does not. |
| [Technical reference](docs/reference.md) | Build, files on disk, command-line flags, card syntax. |
| [Updates](docs/updates.md) | Software Update, how a server updates itself, what is trusted, release steps. |
| [Changelog](docs/CHANGELOG.md) | History. |

## Status

- The native apps are for Mac and [iPhone](Apps/iOS/README.md); the iPhone app is a companion that reads and continues the Mac's bots over Tailscale. There is no Windows, Linux or Android app yet. External alerts when SwarmHub is closed use ntfy or Slack webhooks (**Settings → Servers**). The workspace server also serves a [browser workspace](HerdrWorkspace/README.md) to the same agents.
- On this Mac, setup installs Herdr Core and the workspace service; install and sign in to your agent CLI (or install Codex or OpenCode from **Settings → Servers**). To switch to a remote workspace server, use **Settings → Servers → Change server…**. If it needs the workspace service, choose **Set up on server**. See [Updates](docs/updates.md). "Get a ready-made server from us" in the setup window is marked "Coming soon".
- All agents on a server run as one account. The per-bot choices (projects, helpers) are bookkeeping, not isolation: see [Trust and security](docs/architecture.md#trust-and-security).
- Bots can hand work to teammates, fan out multi-bot `/goal` sub-tasks, spawn on-demand helpers, plan check-ins, or watch GitHub PRs, health, webhooks, web pages and feeds with zero-token triggers. Open **Details → Team activity** to see who owns the work. [Bot communication](docs/bot-communication.md) · [Approvals](docs/approvals.md)
- Paste screenshots (`⌘V`) or attach files and documents in chat; supported agent runtimes receive attached screenshots and files alongside your prompt.

## Repository

| Path | What it is |
| --- | --- |
| `Sources/AgentApp`, `Tests/AgentAppTests` | The Mac app (Swift, SwiftUI) and its tests (`swift test` on a Mac). |
| `HerdrWorkspace/` | The bridge and the browser workspace (Rust). |
| `scripts/` | Build, run, packaging and release scripts for the Mac app and the bridge, and the Grok Bot export tools. |
| `Resources/` | The app's Info.plist, entitlements, icons and avatars. |
| `Vendor/BotAvatarsKit` | The vendored avatar library. |
| `docs/` | Guide, architecture, reference, feature list, limits, changelog; the diagrams and screens on this page. |
| `Apps/iOS` | SwarmHub for iPhone: bots, chats, missions and approvals over Tailscale; see its [README](Apps/iOS/README.md). |

## Credits

Bot avatars use [BotAvatarsKit](https://github.com/Jakubantalik/Libraries.dev/tree/a27566557b4def79bcdcedc71858c0fb28020b6d/packages/bot-avatars/ports/ios/BotAvatarsKit) by **Jakub Antalik (Libraries.dev)**, licensed under [MIT](Vendor/BotAvatarsKit/LICENSE).

[Third-party notices](THIRD-PARTY-NOTICES.md) · [Project license](LICENSE)
