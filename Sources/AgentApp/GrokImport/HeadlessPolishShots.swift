import AppKit
import SwarmHubCore
import SwiftUI

/// More shots of `--render-setup`: a chat with messages between bots of several colours, folded and with one
/// unfolded, and the same exchange in the chat of the bot that wrote. All synthetic and in memory, like
/// `HeadlessHerdrShots`: nothing connects and nothing of the real app is read.
@MainActor enum HeadlessPolishShots {
    static let messages = ["polish-messages-folded", "polish-messages-unfolded", "polish-messages-sender"]
    /// A bot whose agent waits at a question in its terminal: the card above the message box, on this Mac and on a
    /// server reached by an address; and the sidebar, where its row is marked.
    static let waiting = ["polish-waiting-terminal", "polish-waiting-browser", "polish-waiting-sidebar"]
    /// Every control with a chosen or an on state, with each of the app's own accents: a gallery of them, Settings →
    /// General, and a chat with a question whose option was picked.
    static let accents = ["Clay", "Sage", "Graphite"]
    static let controls = accents.flatMap { accent in ["polish-controls-\(accent.lowercased())", "polish-settings-\(accent.lowercased())"] } + ["polish-choices-chat", "polish-details-tabs"]
    static let names = messages + waiting + controls
    /// The README's own screens (`--only readme`), named after the files in `docs/screenshots`: the whole window with the
    /// helper tree, the main bot's chat, a plan at work, a chat whose bot wakes up, and what waits for the person.
    /// `scripts/readme-screenshots.sh` renders them light and dark and puts them there.
    static let readme = ["readme-workspace", "readme-chat-main-bot", "readme-chat-steps", "readme-chat-waking", "readme-helpers-sidebar", "readme-helper-view", "readme-approvals"]

    /// What a waiting agent's terminal shows in the shots. Made up.
    static let screen = """
        ╭─────────────────────────────────────────────────────────────╮
        │ Would you like to run the following command?                │
        ╰─────────────────────────────────────────────────────────────╯

          Reason: May I connect to the build box to read its registry settings?

          $ ssh build-box 'cat /etc/registry/settings.toml'

        › 1. Yes, proceed (y)
          2. Yes, and don't ask again for commands that start with `ssh build-box` (p)
          3. No, and tell Codex what to do differently (esc)

          Press enter to confirm or esc to cancel
        """

    /// What one bot asks of another in the shots: a long message, as bots write them.
    static let brief = """
        Please set up the registry MCP on the build box. What I need:

        1. Install the server from the team's package index, pinned to the version in `tools.lock`.
        2. Register it for both agent programs, with the read-only token from the vault.
        3. Run the client once and check that registration succeeds and the MCP responds.
        4. Write down what you changed in `docs/build-box.md`.

        Do not restart the build agents while a build is running. If the token is missing, stop and tell me: I will ask for one.

        When you are done, answer with the version you installed and the three tools it lists.
        """

    /// Three bots of different colours around Patch, one of them with a white face (black on a light window).
    struct Cast { let store: AppStore; let jarvis: Bot, infra: Bot, boppy: Bot, research: Bot; let unfolded: UUID }

    static func cast() -> Cast {
        let store = SetupPreview.makeStore(backendFactory: { _ in MockBackend() }); store.isSetupPreview = false
        store.saveHerdrServer(store.herdrServers[0], token: nil)
        func bot(_ name: String, _ title: String, _ shape: String, _ colour: AvatarColour) -> Bot {
            let bot = Bot(name: name, title: title, backend: .herdr); bot.avatarMark = AvatarMark(shape: shape, colour: colour.rawValue); bot.avatarMarkMigrated = false
            return bot
        }
        let jarvis = bot("Jarvis", "Chief of staff", "teardrop", .black), infra = bot("Patch", "Servers and backups", "hex", .cyan)
        let boppy = bot("Scout", "Product", "squircle", .brown), research = bot("Legal", "Sources and links", "star", .violet)
        jarvis.canManageBots = true
        store.bots = [jarvis, infra, boppy, research]
        store.defaults.set(AppStore.introStarted, forKey: AppStore.herdrIntroKey(jarvis.id))
        func id(_ bot: Bot) -> String { bot.id.uuidString.lowercased() }
        func passed(_ text: String, _ kind: String, from sender: Bot) -> ChatMessage {
            var metadata = [HerdrBotRelay.Key.kind: kind, HerdrBotRelay.Key.asker: id(kind == HerdrBotRelay.answer ? infra : sender), HerdrBotRelay.Key.name: sender.name]
            if kind == HerdrBotRelay.answer { metadata[HerdrBotRelay.ExchangeKey.from] = id(sender) }
            return ChatMessage(role: .user, content: text, metadata: metadata)
        }
        // The reply of the report: its steps began while a word was half written.
        let said = "I installed the registry server, pinned to the locked version, and registered it for both agent programs. Next I run the client once to check that registration succeeds and the MCP responds.\n\nIt does: the client lists three tools (`search`, `fetch`, `publish`)."
        let reply = ChatMessage(role: .assistant, content: said, createdAt: .now - 300)
        var steps = ToolActivity()
        let cut = said.utf16.count - said[said.range(of: "on succeeds")!.lowerBound...].utf16.count
        for (index, command) in ["registry-client register --all", "registry-client ping", "registry-client tools", "git diff --stat docs/build-box.md"].enumerated() {
            steps.apply(ToolEvent(phase: .started, name: "bash", preview: command, callID: "\(index)"), at: .now - 280 + Double(index * 6), textOffset: cut)
            steps.apply(ToolEvent(phase: .completed, name: "bash", callID: "\(index)"), at: .now - 276 + Double(index * 6))
        }
        steps.finish(at: .now - 256); reply.activity = steps
        let first = passed(HerdrBotRelay.message(from: jarvis.name, brief), HerdrBotRelay.message, from: jarvis)
        infra.messages = [first, reply,
                          AppOnlyLine.line(HerdrMessageLine.sent.render(infra.name, research.name, "Which version of the registry server does the team's package index list as stable today? I need the exact number for `tools.lock`.")),
                          passed(HerdrBotRelay.reply(from: research.name, "2.4.1 is the newest stable version. 2.5.0 is out as a release candidate only, so I would not pin it yet."), HerdrBotRelay.answer, from: research),
                          passed(HerdrBotRelay.message(from: boppy.name, "Can the build box also publish the design tokens after each build? No hurry."), HerdrBotRelay.message, from: boppy),
                          ChatMessage(role: .assistant, content: "Yes. I added a step that publishes the tokens when a build passes.")]
        jarvis.messages = [ChatMessage(role: .user, content: "Have Patch set up the registry MCP on the build box."),
                           ChatMessage(role: .assistant, content: "I asked Patch to do it and to report back with the version."),
                           AppOnlyLine.line(HerdrMessageLine.sent.render(jarvis.name, infra.name, brief)),
                           passed(HerdrBotRelay.reply(from: infra.name, "Done. Version 2.4.1 is installed and registered for both agent programs; the client lists `search`, `fetch` and `publish`. Nothing was restarted."), HerdrBotRelay.answer, from: infra),
                           ChatMessage(role: .assistant, content: "Patch finished: the registry MCP runs on the build box, version 2.4.1.")]
        // In Jarvis's chat the answer is addressed to Jarvis.
        jarvis.messages[3].metadata[HerdrBotRelay.Key.asker] = id(jarvis)
        return Cast(store: store, jarvis: jarvis, infra: infra, boppy: boppy, research: research, unfolded: first.id)
    }

    static func render(write: (String, Data?) -> Void, png: @MainActor (AnyView, AppStore, NSSize) async -> Data?) async {
        let cast = cast(), chat = NSSize(width: 860, height: 760)
        cast.store.selectedBot = cast.infra
        write(messages[0], await png(AnyView(ChatView(bot: cast.infra).frame(width: chat.width, height: chat.height)), cast.store, chat))
        let tall = NSSize(width: chat.width, height: 1_000)
        write(messages[1], await png(AnyView(ChatView(bot: cast.infra, unfolded: [cast.unfolded]).frame(width: tall.width, height: tall.height)), cast.store, tall))
        cast.store.selectedBot = cast.jarvis
        let small = NSSize(width: chat.width, height: 520)
        write(messages[2], await png(AnyView(ChatView(bot: cast.jarvis).frame(width: small.width, height: small.height)), cast.store, small))

        // Patch's agent has waited at a question for almost four hours.
        let store = cast.store, infra = cast.infra, asked = Date.now - (3 * 3600 + 49 * 60)
        var steps = ToolActivity()
        for (index, command) in ["registry-client register --all", "registry-client ping"].enumerated() {
            steps.apply(ToolEvent(phase: .started, name: "bash", preview: command, callID: "\(index)"), at: asked - 40 + Double(index * 9))
            steps.apply(ToolEvent(phase: .completed, name: "bash", callID: "\(index)"), at: asked - 36 + Double(index * 9))
        }
        steps.apply(ToolEvent(phase: .started, name: "bash", preview: "ssh build-box 'cat /etc/registry/settings.toml'", callID: "9"), at: asked)
        let reply = ChatMessage(role: .assistant, content: "The server is registered. I will read the build box's own settings next, to compare them.", createdAt: asked - 60, isStreaming: true,
                                metadata: [TurnKey.agent: HerdrTurnStatus.blocked(program: "Codex").code], turnState: .incomplete)
        reply.activity = steps
        infra.messages = [ChatMessage(role: .user, content: "Check that the build box uses the same registry settings as the laptops.", createdAt: asked - 70), reply]
        store.selectedBot = infra
        store.herdrPrompts[infra.id] = HerdrPrompt(program: "Codex", question: HerdrPrompt.question(from: screen), agent: .init(address: "t7", createdMs: 1), since: asked)
        let waitingSize = NSSize(width: chat.width, height: 640)
        write(waiting[0], await png(AnyView(ChatView(bot: infra).frame(width: waitingSize.width, height: waitingSize.height)), store, waitingSize))
        // The same on a server the app reaches by an address: its page in the browser is the way to the terminal.
        let typed = HerdrServer(id: "typed", name: "Studio server", kind: .address, address: "http://10.0.0.5:8787")
        store.saveHerdrServer(typed, token: nil); store.setHerdrServer(typed.id, for: infra)
        write(waiting[1], await png(AnyView(ChatView(bot: infra).frame(width: waitingSize.width, height: waitingSize.height)), store, waitingSize))
        store.selectedBot = cast.jarvis; infra.manualUnread = true
        let sidebar = NSSize(width: SidebarMetrics.width.ideal, height: 420)
        write(waiting[2], await png(AnyView(SidebarView(selection: .constant(cast.jarvis)).frame(width: sidebar.width, height: sidebar.height)), store, sidebar))

        // Chosen and on states, accent by accent.
        let gallery = NSSize(width: 620, height: 640)
        for accent in accents {
            store.defaults.set(accent, forKey: "accent")
            write("polish-controls-\(accent.lowercased())", await png(AnyView(ControlsGallery().frame(width: gallery.width, height: gallery.height).background(AppColor.panel)), store, gallery))
            write("polish-settings-\(accent.lowercased())", await png(AnyView(SettingsSimplePane().background(AppColor.panel)), store, NSSize(width: 760, height: 620)))
        }
        store.defaults.removeObject(forKey: "accent")
        // A question in a reply, answered: the picked option, and the small actions under the messages.
        let asking = ChatMessage(role: .assistant, content: "The build box can publish the tokens in two ways.\n\n```choices\nWhich one should I set up?\n- After every build\n- Once a night\n- Only when I ask\n```")
        asking.metadata["picked.1"] = "Once a night"
        let open = ChatMessage(role: .assistant, content: "One more thing before I start.\n\n```choices\nMay I restart the build agents tonight?\n- Yes, after 22:00\n- No, wait for me\n```")
        infra.messages = [ChatMessage(role: .user, content: "Publish the design tokens from the build box."), asking, ChatMessage(role: .user, content: "Once a night"), open]
        store.herdrPrompts[infra.id] = nil; store.setHerdrServer("", for: infra); store.selectedBot = infra
        write(controls[6], await png(AnyView(ChatView(bot: infra).frame(width: chat.width, height: 700)), store, NSSize(width: chat.width, height: 700)))
        store.infoTab = .model
        write(controls[7], await png(AnyView(InfoTabBar(tabs: store.infoTabs(for: infra), selection: .model) { _ in }.frame(width: 360).padding(.vertical, 8).background(AppColor.panel)), store, NSSize(width: 360, height: 64)))
    }
}

/// The app's own controls in both of their states, for the renders that check them.
private struct ControlsGallery: View {
    @State private var on = true; @State private var off = false; @State private var part = "Skills"
    private let single = "b"
    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            VStack(spacing: 8) {
                OptionCard(symbol: "laptopcomputer", colour: AppColor.sky, title: "This Mac", detail: "Bots run here while this Mac is on.", selected: true) {}
                OptionCard(symbol: "server.rack", colour: AppColor.sage, title: "A server", detail: "Bots keep running when this Mac sleeps.", selected: false) {}
            }
            SettingBlock(title: "Model") {
                TileGallery(items: [NamedChoice(id: "a", name: "Server model A", note: "Default"), NamedChoice(id: "b", name: "Server model B"), NamedChoice(id: "c", name: "Server model C")],
                            isSelected: { $0.id == single }, name: \.name, select: { _ in }) { NameTile(name: $0.name, note: $0.note) }
            }
            HStack(alignment: .center, spacing: 22) {
                SegmentedChoice(title: "Part", options: [("Helpers", "Helpers"), ("Skills", "Skills"), ("Projects", "Projects")], selection: $part).frame(width: 280)
                Toggle("On", isOn: $on).toggleStyle(.appleSwitch)
                Toggle("Off", isOn: $off).toggleStyle(.appleSwitch)
                Toggle("Small", isOn: $on).toggleStyle(.appleSwitch).controlSize(.small)
            }
            HStack(spacing: 12) {
                Button("Dismiss") {}
                Button("Create") {}.buttonStyle(.appleProminent)
                Button("Continue") {}.buttonStyle(.appleProminent).controlSize(.large)
                Button("Check") {}.buttonStyle(.appleProminent).controlSize(.small)
                Button("Create") {}.buttonStyle(.appleProminent).disabled(true)
                ChosenMark(selected: true); ChosenMark(selected: false); ChosenMark(selected: true, multiple: true); ChosenMark(selected: false, multiple: true)
            }
            HStack(spacing: 12) {
                OptionCard(symbol: "plus.bubble.fill", colour: AppColor.plum, title: "Codex", detail: "Also add a bot on this AI.", selected: true, multiple: true) {}
                OptionCard(symbol: "plus.bubble.fill", colour: AppColor.plum, title: "Claude", detail: "Also add a bot on this AI.", selected: false, multiple: true) {}
            }
        }.padding(24).frame(maxHeight: .infinity, alignment: .top)
    }
}

/// The README's screens. The cast is Jarvis, Patch, Scout and Legal with the helpers tests, rename and design; every
/// name, host, address and number is made up, and the store never saves or connects.
extension HeadlessPolishShots {
    struct Team { let store: AppStore; let server: HerdrServer; let jarvis: Bot, patch: Bot, scout: Bot, legal: Bot }

    private static func milliseconds(ago seconds: TimeInterval) -> Int64 { Int64((Date.now.timeIntervalSince1970 - seconds) * 1000) }

    /// Three helpers under Jarvis: one on Opus and one on Gemini at work, and one that has answered.
    static func teamHelpers() -> [HerdrClient.Helper] {
        [HerdrClient.Helper(address: "t43", createdMs: UInt64(milliseconds(ago: 252)), name: "tests", model: "opus", modelLabel: "Opus", difficulty: "hard",
                            task: "Add tests for the CSV importer's quoted fields and make them pass.", state: "live", status: .init(state: "working"), answered: false),
         HerdrClient.Helper(address: "t42", createdMs: UInt64(milliseconds(ago: 98)), name: "design", model: "gemini", modelLabel: "Gemini", difficulty: "medium",
                            task: "Propose how the importer should report partial failures.", state: "live", status: .init(state: "working"), answered: false),
         HerdrClient.Helper(address: "t41", createdMs: UInt64(milliseconds(ago: 640)), name: "rename", model: "sonnet", modelLabel: "Sonnet", difficulty: "easy",
                            task: "Rename `fetchAll` to `loadAll` everywhere in Sources/.", state: "live", status: .init(state: "done"), answered: true,
                            reply: .init(id: 9, text: "Renamed 14 call sites in 6 files; the build passes.", atMs: milliseconds(ago: 460)))]
    }

    static func team() -> Team {
        let store = SetupPreview.makeStore(backendFactory: { _ in MockBackend() }); store.isSetupPreview = false
        let server = HerdrServer(id: "studio", name: "studio-server", kind: .ssh, address: HerdrServer.loopback(port: HerdrServer.defaultPort), sshHost: "studio-server", sshUser: "deploy")
        store.saveHerdrServer(server, token: nil)
        // The round button in the corner shows this name's first letter.
        store.defaults.set("Sam", forKey: SidebarMetrics.accountNameKey)
        func bot(_ name: String, _ title: String, _ shape: String, _ colour: AvatarColour) -> Bot {
            let bot = Bot(name: name, title: title, backend: .herdr); bot.avatarMark = AvatarMark(shape: shape, colour: colour.rawValue); bot.avatarMarkMigrated = false
            return bot
        }
        let jarvis = bot("Jarvis", "Chief of staff", "squircle", .blue), patch = bot("Patch", "Code and releases", "hex", .green)
        let scout = bot("Scout", "Sources and links", "cloud", .orange), legal = bot("Legal", "Contracts", "teardrop", .violet)
        jarvis.canManageBots = true
        store.bots = [jarvis, patch, scout, legal]
        for bot in store.bots {
            store.setHerdrServer(server.id, for: bot)
            store.defaults.set(AppStore.introStarted, forKey: AppStore.herdrIntroKey(bot.id))
            store.herdrHelperReads[bot.id] = .polled
        }
        store.herdrHelpers[jarvis.id] = HerdrClient.Helpers(core: "core", parent: .init(address: "t40", createdMs: 1), limit: 6, stopAfterSeconds: 60, helpers: teamHelpers())
        let script = HerdrClient.BackgroundCommand(id: "b1", command: "ssh web-1 python3 scripts/import_catalog.py --watch", startedMs: milliseconds(ago: 754), summary: "Running a python3 script on web-1")
        presence(of: jarvis, state: "idle", commands: [script], store: store)
        presence(of: patch, state: "working", store: store)

        jarvis.messages = [
            ChatMessage(role: .user, content: "Get the importer ready for Friday: tests, the rename, and a plan for partial failures.", createdAt: .now - 300, metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.delivered.rawValue]),
            ChatMessage(role: .assistant, content: "Split three ways, each in its own Git worktree:\n\n- **tests** covers the quoted fields\n- **rename** moves `fetchAll` to `loadAll`\n- **design** proposes how to report partial failures\n\nThe catalogue import runs on `web-1` in the background. I review every result before it reaches `main`.", createdAt: .now - 240),
            ChatMessage(role: .user, content: "Good. Tell me when the rename is in.", createdAt: .now - 200, metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.delivered.rawValue]),
            ChatMessage(role: .assistant, content: "**rename** is done: 14 call sites in 6 files, and the build passes. **tests** and **design** are still working.", createdAt: .now - 60, turnState: .finished)]
        patch.messages = [ChatMessage(role: .user, content: "Ship the importer fix once the tests pass.", createdAt: .now - 95)]
        scout.messages = [ChatMessage(role: .user, content: "Which CSV rules do we follow?", createdAt: .now - 3_700),
                          ChatMessage(role: .assistant, content: "RFC 4180, with quoted line breaks allowed.", createdAt: .now - 3_600, turnState: .finished)]
        legal.messages = [ChatMessage(role: .user, content: "Check the supplier terms.", createdAt: .now - 7_400),
                          ChatMessage(role: .assistant, content: "Two clauses need a change. My notes are in the draft.", createdAt: .now - 7_200, turnState: .finished)]
        return Team(store: store, server: server, jarvis: jarvis, patch: patch, scout: scout, legal: legal)
    }

    private static func presence(of bot: Bot, state: String, commands: [HerdrClient.BackgroundCommand] = [], store: AppStore) {
        let agent = HerdrClient.Agent(address: "p-" + bot.name.lowercased(), name: bot.name.lowercased(), state: "live", createdMs: 1, template: "starter-one", status: .init(state: state), backgroundCommands: commands)
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: store.herdrServer(for: bot), agent: agent, program: "Claude Code")
    }

    static func renderReadme(write: (String, Data?) -> Void, png: @MainActor (AnyView, AppStore, NSSize) async -> Data?) async {
        let team = team(), store = team.store, chat = NSSize(width: 860, height: 760)

        // The whole window. A store that may save would also poll its server when the window appears.
        store.pauseSavingForRecovery()
        store.selectedBot = team.jarvis; store.showInfo = false
        write(readme[0], await SnapshotRenderer.contentPNG(store: store, size: NSSize(width: 1_280, height: 800), scheme: HeadlessSetup.scheme))
        write(readme[1], await png(AnyView(ChatView(bot: team.jarvis).frame(width: chat.width, height: chat.height)), store, chat))

        // A plan at work: the bot on the message box says its sentence, the card shows its steps.
        var activity = ToolActivity()
        activity.apply(ToolEvent(phase: .started, name: "read_file", preview: "Sources/Importer/CSVReader.swift", callID: "1"), at: .now - 80)
        activity.apply(ToolEvent(phase: .completed, name: "read_file", callID: "1"), at: .now - 78)
        activity.apply(ToolEvent(phase: .started, name: "bash", preview: "swift test --filter CSVReaderTests", callID: "2"), at: .now - 40)
        let working = ChatMessage(role: .assistant, content: "", createdAt: .now - 90, isStreaming: true, metadata: [TurnKey.agent: HerdrTurnStatus.working(program: "Claude Code").code], turnState: .incomplete)
        working.activity = activity
        let asked = team.patch.messages
        team.patch.messages = asked + [working]
        store.livePlans[team.patch.id] = TurnPlan(intro: "Shipping the importer fix", steps: [
            TodoStep(title: "Read the failing test", status: .done), TodoStep(title: "Fix the quoted fields", status: .done),
            TodoStep(title: "Run the importer tests", status: .inProgress), TodoStep(title: "Write the release note", status: .pending)])
        store.selectedBot = team.patch
        let steps = NSSize(width: chat.width, height: 560)
        write(readme[2], await png(AnyView(ChatView(bot: team.patch).frame(width: steps.width, height: steps.height)), store, steps))

        // The message has arrived and the bot has not begun: "Waking up…".
        store.livePlans[team.patch.id] = nil
        presence(of: team.patch, state: "idle", store: store)
        team.patch.messages = [ChatMessage(role: .user, content: "Ship the importer fix once the tests pass.", metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.delivered.rawValue])]
        let waking = NSSize(width: chat.width, height: 320)
        write(readme[3], await png(AnyView(ChatView(bot: team.patch).frame(width: waking.width, height: waking.height)), store, waking))
        team.patch.messages = asked
        presence(of: team.patch, state: "working", store: store)

        let sidebar = NSSize(width: 300, height: 620)
        store.selectedBot = team.jarvis
        write(readme[4], await png(AnyView(SidebarView(selection: .constant(team.jarvis)).frame(width: sidebar.width, height: sidebar.height)), store, sidebar))

        let helper = store.herdrHelpers[team.jarvis.id]?.helpers.last ?? teamHelpers()[2], opened = NSSize(width: 760, height: 720)
        let log = HerdrClient.HelperLog(tasks: [.init(id: 1, kind: "task", text: helper.task ?? "")],
                                        replies: [.init(id: 9, kind: "reply", text: "Renamed **14 call sites** in 6 files; the build passes.\n\n- `CSVReader.swift`\n- `ImportQueue.swift`")],
                                        tools: [.init(seq: 1, tool: "Grep", detail: "fetchAll", finished: true, failed: false), .init(seq: 2, tool: "Edit", detail: "Sources/Importer/CSVReader.swift", finished: true, failed: false),
                                                .init(seq: 3, tool: "Bash", detail: "swift build", finished: true, failed: false)],
                                        screen: "● Renamed 14 call sites in 6 files; the build passes.\n\n✻ Worked for 3m 0s\n❯ ")
        let choice = HerdrHelperSelection(botID: team.jarvis.id, helperID: helper.id)
        store.openHerdrHelper = choice
        write(readme[5], await png(AnyView(HerdrHelperView(bot: team.jarvis, selection: choice, helper: helper, core: "core", log: log).frame(width: opened.width, height: opened.height)), store, opened))
        store.openHerdrHelper = nil

        // What waits for the person: an email to send, and a card payment in Browser Box that the Vault asks about.
        let email = HerdrEmailDraft.Pending(message: 101, botId: team.legal.id.uuidString.lowercased(), botName: team.legal.name, session: .init(core: "core", address: "p-legal", createdMs: 1), state: .suggested,
            revision: 1, createdMs: milliseconds(ago: 120), to: ["supplier@example.com"], subject: "Two changes to the supplier terms",
            bodyPreview: "Hello, we would like to change two clauses before we sign: the notice period and the liability cap.",
            body: "Hello, we would like to change two clauses before we sign: the notice period and the liability cap.",
            gmailAccounts: [HerdrEmailDraft.Account(id: "g1", email: "team@example.com", label: "Work", canSend: true, canDraft: true)])
        let purchase = Data(#"{"id":"v1","bot":"Scout","name":"team_card","label":"Team card","description":"Domain renewal for one year","needsValue":false,"purchase":{"merchant":"Example Domains","amount":"12.00","currency":"USD","description":"Domain renewal","brand":"visa","last4":"4242","pageOrigin":"https://domains.example.com","frameOrigins":["https://pay.example.com"]}}"#.utf8)
        let cards = NSSize(width: 520, height: 680)
        if let request = try? JSONDecoder().decode(HerdrVault.Request.self, from: purchase) {
            let view = VStack(spacing: 16) {
                WorkspacePendingEmailDraftCard(server: team.server, draft: email, openBotChat: { _ in })
                HerdrVaultRequestSheet(server: team.server, request: request, done: {})
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: SidebarMetrics.cardRadius, style: .continuous))
            }.padding(20).frame(width: cards.width, height: cards.height, alignment: .top).background(AppColor.panel)
            write(readme[6], await png(AnyView(view), store, cards))
        } else { write(readme[6], nil) }
    }
}
