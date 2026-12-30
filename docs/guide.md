# SwarmHub guide

How to set up the Mac app and use it. The app chats with agents that Herdr Core runs. It reaches them through the SwarmHub bridge, a service that runs beside Herdr Core on the same machine.

The app uses plain words for these parts, and so does this guide where it quotes the app. A bot's agent program is its **AI** and goes by a short name ("Claude", "Codex"). The bridge is "the SwarmHub service" in the setup window and "the workspace" in Software Update.

<a id="how-it-works"></a>

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="diagrams/overview-dark.svg">
  <img src="diagrams/overview-light.svg" alt="The Mac app talks to the SwarmHub bridge on the Herdr server; the bridge talks to Herdr Core, which runs the agent programs." width="1080">
</picture>

A bot in the app is one agent on a Herdr server: an agent program such as Claude Code or Codex, running in a terminal there. Your message goes from the app to the bridge, Herdr Core types it into the agent, and the reply comes back as it is written. [Architecture](architecture.md) has the details.

## Get started

### 1. Decide where your bots work

Bots work on a computer that runs two programs: Herdr Core, which keeps each bot's AI program running, and the SwarmHub service (the bridge), which the app talks to. That computer is this Mac or a server.

**This Mac.** You install nothing by hand. Choose **This Mac** in the setup window and press **Set Up This Mac**; [This Mac](#this-mac) says what that does. The next step, **Your AIs**, installs and signs in an AI such as Claude Code or Codex.

**A server.** In the setup wizard or Settings → Servers → Add a server, enter the SSH destination and test the connection. If the workspace is missing, choose **Set up on server**. The app installs the workspace for that SSH account and checks the connection again. During a bot move, the same installer is called **Set up over SSH**. For manual setup, follow [Run locally](../HerdrWorkspace/README.md#run-locally) there: `swarmhub-herdr service run` starts an installed service, starts Herdr Core when it is not running, and keeps the access key in `~/.config/swarmhub-herdr/token`, which is where the app looks for it. The setup window's **Your AIs** step then installs and signs in the server's AIs. An AI program asks a person a question the first time it works in a new folder; `swarmhub-herdr service prepare` on the server answers those for the bots' folder ([what it does](#what-setting-up-this-mac-does), under the switch), or open each program once in that folder and answer yourself.

**Signing in over SSH.** When the server offers password login, enter your SSH username and password in SwarmHub’s **Sign In** window. You can retry there if the password is rejected. SwarmHub remembers the password until you quit. For key-based login, use a key the server already accepts. If needed, select its private key on the Mac under **Connection details → SSH key file**. Signing in with a password does not generate or install an SSH key.

### 2. Start the app

Build and run from a checkout on a Mac with Xcode:

```sh
./scripts/run.sh
```

The packaged build is on the [releases page](https://github.com/conrader/swarmhub/releases). From 0.8.0 on it is the app this guide describes. Versions up to 0.6.8 are the earlier app, from before it moved to Herdr Core; their bots do not carry over.

### 3. Connect

On a fresh install, choose your agent access and press **Set up on this Mac** for local setup or **Connect my own server** for SSH. Later, open it from the quick switcher (⌘K): **Set up…**, or **Add a server…** once every server has its main bot. The empty main window has a **Set up** button too.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="screenshots/dark/setup-where.png">
  <img src="screenshots/light/setup-where.png" alt="The setup window: where should your bots run? This Mac, A server, a ready-made server marked Coming soon, and Advanced." width="480">
</picture>

The screens in this guide are rendered by the app with sample content.

1. **Where.** Choose **This Mac** or **A server**, which the app reaches with your SSH login. **Advanced** holds a third way, **A server by address**, for a server whose port you already forwarded to this Mac. "Get a ready-made server from us" is marked "Coming soon" and cannot be chosen.
2. **Connect.** This Mac needs nothing typed and is checked as soon as you press **Continue**; when it is not set up yet, the window says what it will install and the button reads **Set Up This Mac** ([This Mac](#this-mac)). For a server, enter the host or SSH alias you use in Terminal, such as `studio` or `deploy@studio`, then press **Connect**. The app tries your Mac’s SSH settings first. If the server accepts passwords and your key doesn’t sign you in, SwarmHub asks for your username and password. It remembers a successful password for this app session. After quitting, you can sign in again from **Settings → Servers → Check connection**. If you need to choose a key file, open **Connection details**. Unlock a passphrase-protected key with `ssh-add` first. For a server by address, give the address and the access key. **Connection details** holds what few people type: the access key (the app finds it by itself on this Mac and over SSH), the port, and a name for the server. When the check fails, the window says what is wrong and the button reads **Try again**.
3. **Your AIs.** One row per AI the server knows: Claude Code, Codex, Gemini CLI, OpenCode and Antigravity CLI. **Install** puts an AI on the server: Claude Code with Anthropic's own installer, into `~/.local/bin` (the server needs curl and bash), and Codex, Gemini CLI and OpenCode with npm (the server needs Node.js). **Sign in** runs the AI's own sign-in on the server and shows it here: open the sign-in page on any device, sign in, and copy the code back when the AI asks for one. A check mark means it is signed in. **Continue** opens once one AI is ready, and the main bot starts on a signed-in one. OpenCode shows **Ready**: its provider is set up in OpenCode itself.
4. **Main bot.** Choose **More options** to continue through the optional steps, or create the bot here to go straight to chat. Create the server's main bot: an avatar, a name, an **AI** and a **Model**. Or choose a bot that is already on that server. Instructions are added later, in the bot's settings.
5. **More bots.** Local first-run setup starts with one main bot. When adding a server separately, this optional step lets you select additional bots explicitly.
6. **Projects.** Optional, and only on a server that can add project servers. If your projects are on another server, add it here and name a first project; see [Projects on other servers](#projects-on-other-servers). To skip it, press the last button.

The window ends in the main bot's chat.

To try a sample before connecting a server, close the setup window and choose **Look around with sample bots** in the empty main window. Patch opens at step one of the release-notes example. Choose **Hand off to Scout** and **Read Patch’s draft**, then **Make shorter** or **Approve**. Use the walkthrough menu above the composer to try a CI failure, a morning brief, or a bot proposal. Under **Jarvis**, choose **tests** or **rename** to see the helper’s task, steps and reply. Its terminal button opens the recorded output in Details. Select **Steer via Jarvis** to write to the parent. These examples work offline.

Open **Needs Attention** to review Patch’s test command and Jarvis’s proposal for a Payments bot. Choosing **Always allow in /srv/shop** adds the rule to Patch’s **Details → Approvals**. Choosing **Create bot** adds Payments to the sample sidebar. You can also switch Patch’s model from its chat header and check its CI watcher under **Details → Routines**.

More detail on the ways to connect: [Use the Mac app](../HerdrWorkspace/README.md#use-the-mac-app), and the drawing under [Where bots run](architecture.md#where-bots-run).

<a id="the-first-conversation"></a>

### Choose an agent and model

| Access | Recommended for a new bot |
| --- | --- |
| Codex | Sol when offered, then Terra, then the first listed model. |
| Claude Code | Sonnet when offered, then the first listed model. Sign in to Claude Code, from **Your AIs**, with the account whose plan you want to use. |
| Both | Start with a single main bot. Choose Codex or Claude Code for it and for each additional bot you need. |
| API provider | OpenCode’s configured default. Pick an explicit provider/model entry to use another model, such as DeepSeek or Qwen. |
| Personal Google account (including Google AI Pro or Ultra) | Antigravity CLI. Sign in from **Your AIs**, or from a bot's Overview. |
| Gemini CLI (beta) | Auto uses the CLI’s model choice. Use this client with an account or API configuration supported by Google for Gemini CLI. |

If you installed Antigravity CLI after setting up SwarmHub, open the setup window again and choose **Add** beside it in **Your AIs**, or use **Settings → Servers**. Choose the new runtime in the bot’s Model panel. Google moved personal Gemini CLI sign-in to Antigravity. [Google’s account and migration guide](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals)

**Gemini (beta)** is the standalone Gemini CLI. It is listed last and is never chosen for you while another AI is installed. Where you choose it, the app says what it cannot do yet: its reply arrives all at once, it asks for permission in its terminal (**Open terminal**) and not in the chat, and a model change applies the next time it starts. If you refuse a step there, press **Stop** in the chat before the next message. More in [Run Gemini CLI (beta)](../HerdrWorkspace/README.md#run-gemini-cli-beta).

For subscription billing, check the account in Claude Code. An `ANTHROPIC_API_KEY` in its environment can take precedence over the subscription. [Claude Code subscription sign-in](https://support.claude.com/en/articles/11145838-use-claude-code-with-your-pro-max-or-ultra-plan)

For API access, install OpenCode V2.3 or later on the machine running your bots. Connect OpenRouter or configure another provider there, including a custom OpenAI-compatible endpoint. SwarmHub checks for `opencode2` first when both executable names are available. Run `opencode2 models` (or `opencode models` for a V2 install under that name) on the workspace machine to see the model IDs. If discovery fails, the bot’s **Details → More → Model** panel shows the reason and offers **Reload models**. In SwarmHub, choose **API provider**. Select a listed model, or use **Enter a provider/model ID** for a configured endpoint. The service installs a starter template for OpenCode and discovers its catalog. Credentials stay with OpenCode. [OpenCode provider setup](https://opencode.ai/docs/providers/)

Tell the main bot what role you need, or choose **New bot** yourself. Use **Recommended** to follow the recommendation at each fresh agent launch. Pick a specific model to pin that bot to it. You can change either choice later in **Details → More → Model**.

To put several bots on another AI or model at once, tell the main bot ("set all bots to sol 6.2", or name the bots), or open **Settings → Servers → All bots on …** and choose there. You can call the model what you like: the app matches it against the models your server offers, and changes nothing when it finds none or cannot tell two apart. A card above the main bot's composer says what was changed, with **Undo**. The new choice answers the next direct message in the same chat. A reply in progress finishes on its original model. When the new AI needs another session, SwarmHub hands over the earlier conversation before the next message. Secrets in the chat are blanked in what it reads. If the chat cannot be handed over, your message still goes, and the chat says why.

To move bots between servers, open **Settings → Servers**, select their current server, and choose **Move bots to another server…**. Pick or connect a destination, then choose the bots and their AI and model. Busy bots stay on the source so they can finish. The move can carry over recent chat context and stop idle source agents. **Undo** restores the moved bots’ previous server, AI, model, and project access.

### Release notes example

Choose **Draft release notes** in a new bot’s chat. Edit the changes or send the example as written. Here is a reference answer for those three example changes.

- Choose a model for each bot when you set it up.
- Bring recent Grok Bot conversations into SwarmHub from this Mac.
- Set up bots locally even when another server is using the default port.

A finished live reply shows time spent on the successful attempt and the number of tool calls observed for that turn. A steered turn has one summary on its final reply. Each reply keeps its own session label. The footer identifies a launch record or a model confirmation when that information was saved. Earlier replies use **Session model**. A tool count appears when SwarmHub received activity for that reply. Check your provider’s usage view for quota or charges.

### Optional introduction

Choose **Get to know me** in the main bot’s **+** menu whenever you want to introduce yourself. The bot asks a few short questions, one per reply.

When an answer tells the bot something lasting about you, a card above the composer says "Jarvis would like to remember this about you", with **Remember** and **Don’t save**. What you keep goes into **About you**, a text (up to 4,000 characters) that every bot is given with its instructions, so no bot has to ask again. Read and edit it under **Settings → General**. Only a main bot suggests additions, and nothing is added without your OK.

After its first exchange, a main bot can also offer the introduction above its composer.

## This Mac

Choose **This Mac** in the setup window and your bots work on the Mac you are sitting at. The first time, the window lists what it will install and waits for **Set Up This Mac**. Nothing is installed before you press it.

### What setting up this Mac does

1. **Fetches the SwarmHub service** for this Mac's processor (Apple silicon or Intel) from the SwarmHub release, and checks it against the release key the app carries before it is used. A download that is not the signed release is thrown away. The program goes to `~/.local/bin/swarmhub-herdr`.
2. **Installs Herdr Core** when it is not on the Mac yet: from Herdr's own releases, and only a build that Herdr signed with its Apple developer identity. A Herdr Core that is already there is used as it is.
3. **Makes an access key** for the app (`~/.config/swarmhub-herdr/token`, readable by you only) and a folder for your bots' work, `swarmhub-agents` in your home folder.
4. **Writes a starter template** for each supported AI program it finds on the Mac (Claude Code, Codex, OpenCode, Gemini CLI or Antigravity CLI), in Herdr Core's templates folder (`~/.config/herdr-core/templates/swarmhub-claude.md`, `swarmhub-codex.md`, `swarmhub-opencode.md`, `swarmhub-gemini.md`, `swarmhub-antigravity.md`), and a starter list of models. It installs no AI program and signs in to none.
5. **Starts the service and keeps it running**: a background item of your account (`~/Library/LaunchAgents/com.konrad.agentapp.service.plist`) starts it now, at every login, and again if it stops. macOS shows a "Background Items Added" notice. Your bots keep working while the app is closed.

**Answer my AIs' first questions for me** is a switch in the same window, on unless you turn it off. An AI program asks a person two things the first time, in a window no chat shows, so a bot's first message would wait forever:

- Claude Code asks whether it may work in a new folder. With the switch on, SwarmHub tells Claude Code to trust the bots' folder, and only that folder: one entry in Claude Code's own settings file, `projects["<your home>/swarmhub-agents"].hasTrustDialogAccepted` in `~/.claude.json`, which is the entry Claude Code's documentation names for doing this by hand. Everything else in that file stays exactly as it was, and a copy of the file as it was is kept beside it (`~/.claude.json.before-swarmhub`). In a folder it trusts, Claude Code also uses settings files it finds there.
- Codex asks to review the three commands SwarmHub gives it to show its steps and save its replies. With the switch on, the service tells Codex at each start that exactly those three commands are trusted. Nothing is written into Codex's settings.

Gemini CLI (beta) needs neither answer. Its hooks are a small settings file SwarmHub keeps in each bot's own folder, and that folder is trusted only for the session SwarmHub starts, whatever the switch says. To sign in to Gemini, choose **Sign in** in **Your AIs**, or **Sign in here** when a chat asks. Gemini CLI asks how to sign in; choose one, open the sign-in page, and paste the code it shows back into Gemini. The sheet closes once Gemini is ready, and a message that waited is sent.

Nothing else is answered for you: an AI's questions about running a command or changing a file stay yours, and no permission or sandbox setting is changed. If a program's settings are not in a form SwarmHub knows, it changes nothing and the program may ask you to review its settings when it starts.

When the Mac is ready, **Your AIs** shows each AI and whether it is signed in, without starting a bot. SwarmHub starts Codex bots with the optional startup update check disabled. A question an AI asks the first time it starts shows above the chat's message box, with **Answer here**. OpenCode’s API-backed template starts when you send its first task.

### What you need

- macOS 14 or later, and an internet connection for the setup.
- At least one AI program. **Your AIs** installs one where it can and signs you in to it.
- Port 8787 free on the Mac, or another port chosen under **Connection details**.

### Updating it

**Settings → Software Update** lists This Mac with your servers: its version, **Update** when a newer service is published, and **Go Back**. An update is checked and tried the same way as on a server, and your bots' AI programs keep running through it ([Updates](updates.md)).

### Removing it

**Settings → Servers → This Mac → Advanced → Stop and Remove…** ends your bots' running AI programs, stops the service, removes the background item, the starter templates it wrote, the access key and the program, and takes back what it told Claude Code and Codex to trust. It keeps your conversations (`~/.local/state/swarmhub-herdr`), your bots' files (`~/swarmhub-agents`) and Herdr Core, which other apps may use. The same from Terminal: `~/.local/bin/swarmhub-herdr service remove`.

## Everyday use

### Chat

Type a message and send it. The reply appears as the bot writes it, with each tool call as a step under it. Until there is text, the line under the reply says what it is waiting for: the AI is starting, the bot is working, a tool step is running, or the bot is waiting for you in its terminal.

Opening a chat starts that bot if it is not running, so the first reply does not wait for the AI to start. The header says **Starting …** and then **Ready**; **Ready** means a reply starts at once. You can write while it starts: the message is delivered as soon as the bot is ready. To turn this off for one bot, open its Details, **Model**, **Advanced**, and switch off **Keep _name_ ready**.

- **Stop** in the composer (**Chat → Stop Answer**, ⌘.) interrupts the answer. The bot stays open for the next message.
- When the composer says **Add to this answer…**, send a follow-up to steer the current turn. Its receipt changes to **Delivered** when the workspace confirms delivery. **Queue the next message…** means the active turn cannot accept guidance and the follow-up will run after it finishes.
- A row marked as not sent offers **Retry**.

For a priced OpenCode session, click **/goal** and **Budget…**, enter a USD amount, and choose whether it applies to this goal’s steps or the entire session. **Apply** edits the draft. Sending it starts the goal. You can also type `/goal --goal-budget 2.00 review the changes` or use `--budget 2.00` for the session ceiling. SwarmHub checks the reported estimate between steps. The current step can exceed a limit. A missing cost reading can pause the next step.

<a id="change-a-model"></a>

### Change what a bot runs on

Click the model button in the chat header or press ⌘6 to open its Model settings. **Started on** identifies the model recorded at session launch. **Last confirmed** identifies a model the workspace verified. When a change is pending, **Next direct turn** shows what will handle your next new message. Choose the AI and model from the lists supplied by the server. The next direct message uses your choice automatically. A reply already in progress finishes first. When the switch needs a different provider session, the new agent reads the chat so far. **Advanced → Start fresh** clears the agent’s context when you want a new conversation.

**New bots run on**, in **Settings → Servers**, chooses the AI that new bots start on.

### Bot settings

**Chat → Bot Settings…** (⌥⌘,) has the bot's avatar, name, instructions and **Notify me when it replies**. **Advanced** holds its role, **Main bot**, **Ask me before creating bots** (for a main bot), **Other bots can message it**, **Can use helpers**, and the projects it may use. What a bot runs on is in its Details, not here.

### Create more bots

- **File → New Bot…** (⌘N), or **+** at the top of the sidebar, creates a bot yourself.
- Ask the server's main bot for one; **New bot…** in the **+** menu of its composer starts the request for you. The main bot creates the bot or asks you first. A bot it suggests shows above the composer with **Create** and **Not now**. A bot it created by its own decision shows there with **Keep** and **Remove**.
- **Add a bot for each AI**, in **Settings → Servers → Connection**, adds one bot for each AI the server has that no bot uses yet.

### Bots that write to each other

A bot can write to another bot on its server by name. The app puts the message into that bot's chat as a card with the sender's face, and the reply back into the sender's chat, so you can read both sides. This happens while the app runs. Limits keep two bots from answering each other for ever; at a limit the bots are told to bring the matter to you. To stop a bot from getting such messages, turn off **Other bots can message it** in its settings, under **Advanced**. **Stop** in a bot's chat ends the exchanges it is part of.

Open **Details → More → Team** (⌘2) to see a bot’s open exchanges, scheduled check-ins, CI watches and promises. Recent exchanges include completed handoffs. Expand one to read the message. Switching bots keeps the tab open and loads the selected bot’s activity.

### Helpers

A bot can hand parts of its work to helpers. In **Details → More → Model**, **Bot model** selects the bot’s chat model. **Coding model** selects the AI and model used by new helpers this bot spawns. Choose **Server settings by difficulty** to use the server defaults again. A running helper keeps its model. **Auto mode** lets new agents using the standard Claude and Codex templates handle routine workspace edits, builds and tests automatically. It is on by default and applies separately to each bot and its helpers; turn it off for one bot in **Details → Approvals**. Helpers show under the bot in the sidebar while they run; select one to read its task, steps, replies and terminal. To choose what each difficulty runs on, open **Settings → Servers**, choose the server, then **Helpers**. To stop one bot from using helpers, turn off **Can use helpers** in its settings, under **Advanced**.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="screenshots/dark/helpers-sidebar.png">
  <img src="screenshots/light/helpers-sidebar.png" alt="The sidebar: three helpers under the main bot with their state, model and time, and a script that runs in the background." width="300">
</picture>

Each helper has its bot's face. A dotted ring turns round it while the helper works, and a small mark shows that it has answered, failed or waits for you. Under the name you read the state and the model, such as **Working · Opus**, and beside it how long it has worked. Click the row to open the helper, or the terminal button to look at its terminal beside the chat. A script that the bot left running has a row with a dotted circle instead of a face.

The bot says **Its helpers are working** while it has nothing to do itself. After you send a message it says **Waking up…** until it begins.

### Skills

What your bots know how to do is kept in a library on the server. A separate program there, [skillshare](https://skillshare.runkids.cc), looks after it. The library holds five kinds of things:

- **Skills**: instructions a bot follows for one kind of job.
- **Agents**: ready-made helpers a bot can hand a job to.
- **MCP servers**: outside tools and services a bot can use.
- **Plugins**: add-ons for the AI program itself.
- **Hooks**: small commands the AI program runs at set moments.

A sync brings the library to the AI programs on that server, and through them to your bots. The library belongs to the server, so every bot on it shares it. A bot picks up a change the next time it starts fresh.

**Settings → Servers → Skills** and the **Skills** tab of a bot's Details (⌘7) say where the library stands: that everything is in sync, or how many changes are waiting, with one **Sync now** button. The tiles count what is in it. **Open library** opens the whole library, in three parts.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="screenshots/dark/skills.png">
  <img src="screenshots/light/skills.png" alt="Settings: a server's library with three changes waiting for a sync, a Sync now button and a count for each kind of thing." width="480">
</picture>

**Overview** repeats that summary, lists each AI the library is shared with and what is waiting for it, and offers **Share with another AI…**. Sharing asks first: from then on that AI gets your library in every session on the server, including the ones you start yourself. If a part of the library could not be read, the Overview says which part and why, and does not call the library in sync.

**Library** lists everything, grouped by where it stands: Needs sync, Update available, In sync and Off. Choose a kind at the top, or search. Click a thing to read it:

- A skill shows its instructions as a page, with its other files to choose from. An agent shows its file.
- An MCP server, a plugin or a hook shows its settings. Passwords and keys stay on the server: you see only their names.
- Every thing shows which AIs have it and which are waiting for it.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="screenshots/dark/skills-library.png">
  <img src="screenshots/light/skills-library.png" alt="The library: skills, agents, MCP servers, plugins and hooks in the groups Needs sync, Update available, In sync and Off." width="640">
</picture>

**Servers** shows skillshare on each of your servers: its version, whether the AIs there are in sync, the state of the library's repository, and anything skillshare warns about. When a newer skillshare is out, **Update skillshare…** installs it after you confirm.

#### Turn things on and off

Open a skill, an agent or a hook and use its switch. The app changes the library and then syncs, so your bots get the change. If the sync fails, the app says that the change is in the library and your bots do not have it yet; **Sync now** tries again. MCP servers and plugins have no switch.

#### Install skills

In **Library**, choose **Install…** and name a repository, such as `owner/repo`. The server downloads it and checks every skill in it. Nothing is installed yet, and nothing from the download is run. You then see each skill with the result of the check:

- A skill that passed is ticked. One the library already has is marked **Replaces the one you have**.
- A skill the check blocked is left out, and you see what was found: how serious it is, in which file and line, and the line itself. **Install anyway…** asks first. A skill installed this way stays exactly at the version that was checked until you install it again.
- **Ask a bot to review** sends the findings to a bot you pick. It is told to read and report, not to install. Its answer comes in its chat.

**Install** installs what is ticked and syncs. **Cancel** removes the download from the server.

#### Update and remove

The library looks for newer versions when you open it, at most every ten minutes, and when you choose **Check for updates**; this can take a minute. Things with a newer version are listed under **Update available**: open one and choose **Update**, or use **Update all**. If the security check refuses a new version, that thing stays as it is and the app says so.

**Remove…** asks first. A removed skill, agent or hook goes to skillshare's trash on the server for 7 days. **Show changes** shows what a sync would change in a thing, line by line.

#### The library's repository

If the library is kept in a Git repository, the bottom of the Overview says how the two compare, for example “3 changes not saved to the repository, 2 to pull”. **Pull** brings the repository's changes to the server. **Commit and push…** saves the server's changes and sends them to the repository, and **Sync both ways…** does both; each asks first, because others who use the repository get what you send. If the same file changed in both places, nothing is changed: you see both versions side by side, choose one for each file, and confirm.

#### A project's own library

A folder on the server itself can have a library of its own (a skillshare project). When the folder your bots work in has one, or one of a bot's projects on that server does, the bot's **Skills** tab offers **Which library**: the one all bots on the server share, **Your bots’ folder**, or that project's. A library of the bots' folder reaches only the bots, not the sessions you start yourself elsewhere on the server.

#### Older servers

A server that has not been updated yet shows its skills as a list of switches, as before, and says that an update brings the full library. Update it under **Settings → Software Update**. A server without skillshare says so.

#### What the app leaves to the server

Use `skillshare` on the server to add or change MCP servers, plugins and hooks, to follow a whole repository, to install agents from a repository, to bring something back from the trash, to back up and restore, and to change how an AI program receives the library. The library is about the server your bots run on; skillshare on your project servers is not shown.

### Projects on other servers

Your projects may live on other servers than the one your bots run on. Open **Settings → Servers**, choose the server your bots run on, then **Projects**, and press **Add a server**.

1. Copy the line the app shows and paste it into `~/.ssh/authorized_keys` of the account on the project server.
2. Type the SSH address (such as `deploy@10.0.0.7`) and a short name, and press **Add server**.
3. The first time, the app shows the server's fingerprint. Compare it with the server's own (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on that server) and press **Trust this server**.
4. Press **Add its first project** (later **Add a project**) and give a name and the folder.

Then open a bot's settings, **Advanced**, or the **Overview** tab of its Details, and switch on the projects it may use. The bot can run commands and change files in those folders, so choose with care.

### Groups

**File → New Group…** (⇧⌘N) puts several bots in one thread. Write `@Name` to address one member; a message without a mention goes to every member.

To share a group, open its **Members** panel and choose **Export Team Pack…**. Choose **Skills & handoffs…** under a member to add reusable instructions or copy a saved workspace skill. Add a handoff rule to specify when another member should take over. These instructions accompany that member’s messages in the group, including existing conversations. When the member requests a configured handoff, the group shows a receipt and SwarmHub delivers the task and the recipient’s group skills to that teammate’s own chat. Both bots must be on the same workspace and the recipient must accept messages. The pack includes the group name, members, roles, instructions, avatars, model choices, and each member’s group skills and handoff rules. A copied skill travels with its instructions and works without the source library. Recipients are matched to the newly imported members. On the receiving Mac, choose **File → New Group… → Import Team Pack…**, select the file, expand a bot to review its instructions, then choose the workspace and press **Import group**. The import creates new bots with empty chats. Projects, logins, approval grants and schedules stay with the source workspace. The destination needs the selected AI to run each bot.

<a id="files-and-voice"></a>
<a id="files"></a>

### Files

Drop or attach images, movies, text files, PDF, RTF, DOC or DOCX files. In a bot or group chat, press ⌘V in the message field to attach a copied image. PNG, JPEG, GIF and WebP keep their original format. TIFF screenshots are converted to PNG. Click an attachment to preview it before sending. Published images appear in the reply, and movies have playback controls inside the chat. Video attachments share the existing 8 MB total upload limit per message.

### Import from Grok Bot

When Grok Bot is on this Mac, **Settings → Servers** shows a **Grok Bot** card. **Import from Grok Bot…** there, or in the **+** menu at the top of the sidebar, reads Grok Bot's bots and history on this Mac. Each bot becomes a bot here with its old history as a read-only archive. The bot reads that history before its next reply, so it can carry on where it stopped; a long history is summarised first, which takes a moment once. To keep a bot from getting it, turn off the switch under **Grok history** at the top of its chat. If the bot could not be given its history, your message is sent anyway and a line in the chat says why; **Try again** is in the same place.

### More servers

**Settings → Servers → Add a server** adds another server: choose where it is, fill in its fields and press **Connect and add**. Each bot runs on one server. With more than one server, a bot's Details show **Server** under **Model**, **Advanced**.

### Updates

In **Details → Approvals**, **Control level** shows the selected bot’s saved mode for new sessions and its configured command reviewer. Choose **Edit** to change them. **Scoped rules** lists saved commands for that bot. Choose **Allow here for 1 hour** on a command request to give it a deadline. You can see the expiry time and revoke the permission from this list. In **Details → Routines**, **Shared skills** shows enabled skills from that server’s library. Choose **Manage** to open Skills and inspect the library or its project-specific settings.

**Settings → Software Update** answers whether everything is up to date: the app, and for each server its workspace (the bridge) and Herdr Core. When something is behind, **Review updates** appears above the chat list, and the page has one button, **Update Now** or **Update All**, that installs what is ready: the servers first, then the app.

- The app updates through Sparkle. It checks once a day in the background; **Install updates automatically** is off unless you turn it on. An app run from source does not update itself.
- A server installs a new workspace itself, from a signed release. Only the workspace restarts; your bots keep running.
- Herdr Core is updated by Herdr's own updater, started from the server's ••• menu.

How this works, what is trusted, and the one-time install by hand on a server whose workspace cannot update itself yet: [Updates](updates.md).

## Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| ⌘, | Settings |
| ⌘N | New Bot |
| ⇧⌘N | New Group |
| ⇧⌘O | Import Template |
| ⌘K | Quick Switcher |
| ⌃⌘S | Show or Hide Sidebar |
| ⇧⌘I | Show or Hide Details |
| ⇧⌘H | Show or Hide Hidden Chats |
| ⌘1, ⌘2, ⌘6, ⌘8, ⌘7, ⌘3 | Open Overview, Team, Model, Routines, Skills or Media in Details |
| ⌘5 | Members, in a group |
| ⌥⌘↑, ⌥⌘↓ | Previous Chat, Next Chat |
| ⌥⌘, | Bot Settings |
| ⌘. | Stop Answer |
| ⌘/ | Keyboard Shortcuts |
| Return, ⇧Return | Send the message, start a new line |

## When something is wrong

- **"SwarmHub installs what your bots need to run here."** Nothing answers on this Mac yet. Read what will be installed and press **Set Up This Mac** ([This Mac](#this-mac)).
- **"This Mac could not be set up."** The line under it says why: no internet connection, a release that was not signed with the SwarmHub release key (it is not used), or "Another program on this Mac already uses port 8787" (open **Connection details**, choose another port, try again).
- **"Sign in to one AI to continue."** In **Your AIs**, press **Install** or **Sign in** beside an AI, then **Continue**.
- **A chat says "Sign in to …".** The bot's AI is signed out. Press **Sign in here** and finish the sign-in in the sheet. Your message is sent when it is done.
- **The access key is refused.** The key in the app is not the one the bridge runs with. Empty the access key field so the app reads the key again, or paste the current one. The field is under **Connection details** in the setup window and under **Advanced** in **Settings → Servers → Connection**.
- **The bridge answers without Herdr Core.** Start Herdr Core on that machine.
- **The server has no AI to start.** Add an agent template to Herdr Core.
- **A watched PR has a failed check.** Open **Activity** on Mac or **Needs attention** in the browser. On iPhone Safari you can also tap **Review** inside a chat. Under **Failed pull request checks**, open the GitHub run or choose **Mark reviewed** to clear the item across devices. The bot still receives its follow-up.
- **A bot needs permission.** In the bot’s chat, review the tool, working directory, and arguments. In **Needs Attention**, each card shows the requesting bot, working folder, arguments and available decisions. Choose **Always allow in** followed by the folder name to remember the exact command for that bot and folder. From another chat, open **Activity** (⇧⌘A) and choose **Inspect** for the request. With its arguments visible, ⌘Return allows it once and ⌘Delete denies it. On iPhone, open your workspace in Safari and unlock it. Tap **Review** in a chat with pending workspace activity to inspect and decide a request. **Allow once** or **Deny** sends one decision to the running task. Codex may ask you to trust its permission hook first. New local starter templates include the hook. With a custom template, enable `--workspace-approvals` on its agent wrapper.
- **Find a published Page.** Press ⌘K and type its title to open the revision shared in a saved chat. Choose **Pages** to browse a workspace or **Search Pages in…** to search its current titles and text. You can also open the library from a workspace bot’s **Details → More → Media**.
- **Open a report or file.** Choose **Open** under the reply. Pages open for reading. Files open in Quick Look with **Save a copy**. The server that ran the task must be reachable.
- **A reply never arrives.** The bot may be waiting at a prompt in its terminal; the chat header then says **Waiting for you in its terminal**. Choose **Answer here** to use the bot’s terminal inside chat. **Done** detaches from the terminal and leaves the bot running. If the first message was never delivered, choose **Retry** once the bot is ready.
- **"This server needs an update."** Open **Settings → Software Update**. A server whose workspace cannot update itself yet needs one install by hand: [First install on a server](updates.md#first-install-on-a-server).

<a id="build--contribute"></a>

## Release history

Open **Settings → What’s New** and expand a version to read its release notes. The notes are included in the app and are available offline.

## Build and contribute

See the [technical reference](reference.md) for the build, and [Architecture](architecture.md) for how the parts fit together.
