import Foundation
import SwiftUI

/// The phone's view of one workspace server: its bots, their chats, missions and the approvals waiting.
@MainActor final class MobileStore: ObservableObject {
    @Published private(set) var api: WorkspaceAPI?
    @Published private(set) var address = ""
    @Published var bots: [Bot] = []
    @Published var mainBot: String?
    /// The bot that holds the server's Browser Box: it wears the globe in the list.
    @Published var browserBot: String?
    @Published var missions: [String: Mission] = [:]
    @Published var approvals: [Approvals.Pending] = []
    @Published var problem: String?
    @Published var approvalsProblem: String?
    @Published var refreshing = false
    @Published private(set) var serverVersion: String?
    @Published private(set) var chats: [String: Chat] = [:]
    /// The Mac's arrangement of the list, from a workspace that keeps it.
    @Published private(set) var layout: PhoneLayout? { didSet { if layout != oldValue { avatars = [:] } } }
    /// Each bot's resolved avatar, by bot id, until the layout changes: rows read it, never recompute it.
    private var avatars: [String: BotListModel.Avatar] = [:]
    /// The server's agents, for each bot's working state.
    @Published private(set) var workspace: Workspace?
    /// The helpers of each bot's running agent, by bot id.
    @Published private(set) var helperLists: [String: HelperList] = [:]
    @Published private(set) var health = ConnectionHealth()
    /// Sections folded or opened on this phone, by section id; the Mac's folds otherwise.
    @Published var folds: [String: Bool] = [:]

    struct Chat: Equatable {
        var session: SessionRef?
        var lines: [ChatLine] = []
        var before: Int?
        var loaded = false
        var sending = false
        var problem: String?
    }

    private let keychain = KeychainCredentials()
    private let defaults: UserDefaults
    private static let addressKey = "workspaceAddress", tokenAccount = "workspace-token"

    /// Debug builds only: a bot chat to open at launch, for screenshots (`-OpenBot NAME`).
    @Published var openAtLaunch: String?
    /// A pairing link opened from the Camera app, waiting for the setup screen (or for confirmation to switch).
    @Published var pendingPairing: Pairing?

    /// `api`: a server to use as it is, without the saved one (tests).
    init(defaults: UserDefaults = .standard, api given: WorkspaceAPI? = nil) {
        self.defaults = defaults
        if let given {
            address = given.base.absoluteString
            api = given
            return
        }
        #if DEBUG
        // Debug builds only: connect from launch arguments, without the Keychain (`-ServerAddress URL -ServerToken HEX`).
        let arguments = UserDefaults(suiteName: nil) ?? .standard
        if let typed = arguments.string(forKey: "ServerAddress"), let url = WorkspaceAPI.address(typed),
           let token = arguments.string(forKey: "ServerToken") {
            address = url.absoluteString
            api = WorkspaceAPI(base: url, token: token)
            openAtLaunch = arguments.string(forKey: "OpenBot")
            return
        }
        #endif
        if let saved = defaults.string(forKey: Self.addressKey), let url = WorkspaceAPI.address(saved),
           let token = try? keychain.read(Self.tokenAccount) {
            address = saved
            api = WorkspaceAPI(base: url, token: token)
        }
    }

    var connected: Bool { api != nil }

    // MARK: Connection

    /// Checks the address and token against the server, then keeps them: the token in this iPhone's Keychain.
    func connect(address typed: String, token typedToken: String) async -> String? {
        guard let url = WorkspaceAPI.address(typed) else { return WorkspaceAPI.Failure.badAddress.errorDescription }
        let token = typedToken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard token.count == 64, token.allSatisfy(\.isHexDigit) else { return "The access token is 64 letters and digits (0–9, a–f)." }
        let candidate = WorkspaceAPI(base: url, token: token)
        do {
            let workspace = try await candidate.workspace()
            try keychain.write(token, account: Self.tokenAccount)
            defaults.set(url.absoluteString, forKey: Self.addressKey)
            address = url.absoluteString
            api = candidate
            serverVersion = workspace.bridge?.version
            await refresh()
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func disconnect() {
        try? keychain.remove(Self.tokenAccount)
        defaults.removeObject(forKey: Self.addressKey)
        api = nil; bots = []; browserBot = nil; missions = [:]; approvals = []; chats = [:]; serverVersion = nil; problem = nil
        layout = nil; workspace = nil; helperLists = [:]; health = ConnectionHealth(); folds = [:]
    }

    // MARK: Reading

    func refresh() async {
        guard let api else { return }
        refreshing = true
        defer { refreshing = false }
        health.began(at: .now)
        do {
            async let directory = api.bots()
            async let pending = api.approvals()
            async let feed = api.botHistory(bot: "", after: nil, limit: 1)
            async let agents = api.workspace(codejobs: true)
            async let arrangement = api.layout()
            async let holder = api.browserBot()
            let found = try await directory
            bots = Self.ordered(found.bots, main: found.main)
            mainBot = found.main
            // The server answered: that is what the banner is about. The reads below fill in the list; one that is
            // slow or fails (a bot's helpers above all) does not make the server unreachable.
            problem = nil
            health.succeeded(at: .now)
            // Approvals are read on their own: a reading that fails must not stop the bots and missions.
            do { approvals = try await pending.pending; approvalsProblem = nil } catch { approvalsProblem = error.localizedDescription }
            if let all = (try? await feed)?.missions {
                missions = Dictionary(all.map { ($0.bot, $0) }, uniquingKeysWith: { $1 })
            }
            // An older workspace has no layout: the list is then newest first, as the Mac shows it unarranged.
            // A layout that can't be read this time keeps the one on screen.
            do { layout = try await arrangement } catch {}
            // An older server without the route: nobody wears the globe.
            let holds = (try? await holder)?.bot
            if browserBot != holds { browserBot = holds }
            if let read = try? await agents {
                workspace = read
                helperLists = await Self.helpers(of: bots, in: read, api: api)
            }
        } catch WorkspaceAPI.Failure.unreachable(_) {
            // Shown by the banner only once it lasts (`ConnectionHealth`): one dropped request does not flash it.
            health.failed(at: .now)
        } catch {
            problem = error.localizedDescription
            health.failed(at: .now)
        }
    }

    /// Each running bot's helpers, read side by side. A bot whose list can't be read shows none this time.
    nonisolated static func helpers(of bots: [Bot], in workspace: Workspace, api: WorkspaceAPI) async -> [String: HelperList] {
        await withTaskGroup(of: (String, HelperList?).self) { group in
            for bot in bots {
                guard let agent = liveAgent(of: bot, in: workspace) else { continue }
                group.addTask { (bot.id, try? await api.helpers(of: agent)) }
            }
            var lists: [String: HelperList] = [:]
            for await (id, list) in group { if let list { lists[id] = list } }
            return lists
        }
    }

    var serverName: String { api?.base.host ?? "the server" }

    func activity(of bot: Bot) -> BotActivity {
        BotListModel.activity(bot, workspace: workspace, helpers: helperLists[bot.id], approvals: approvals)
    }

    func helperRows(of bot: Bot, now: Date = .now) -> [HelperRow] {
        helperLists[bot.id].map { BotListModel.helperRows($0, now: now) } ?? []
    }

    func look(of bot: Bot) -> PhoneLayout.Look? { layout?.bots[bot.id.lowercased()] }

    /// The bot's avatar as the Mac draws it, resolved once per bot and layout.
    func avatar(of bot: Bot) -> BotListModel.Avatar {
        if let cached = avatars[bot.id] { return cached }
        let avatar = BotListModel.avatar(look(of: bot), botID: bot.id)
        avatars[bot.id] = avatar
        return avatar
    }

    /// A helper's conversation, read-only.
    func helperTranscript(_ session: SessionRef) async throws -> [ChatLine] {
        guard let api else { return [] }
        return Transcript.lines(from: try await api.history(session).items)
    }

    /// The main bot first, then the ones with unread lines, then by name.
    nonisolated static func ordered(_ bots: [Bot], main: String?) -> [Bot] {
        bots.sorted { a, b in
            if (a.id == main) != (b.id == main) { return a.id == main }
            if (a.unread > 0) != (b.unread > 0) { return a.unread > 0 }
            return a.name.localizedCaseInsensitiveCompare(b.name) == .orderedAscending
        }
    }

    /// The agent the server runs for this bot now, if any: same name, or the same id suffix after a rename.
    nonisolated static func liveAgent(of bot: Bot, in workspace: Workspace) -> Agent? {
        let live = workspace.agents.filter { $0.state == "live" && $0.parent == nil }
        return live.first { $0.name == bot.agentName } ?? live.first { suffix($0.name) == suffix(bot.agentName) && suffix($0.name) != nil }
    }

    nonisolated static func suffix(_ name: String) -> String? {
        guard let dash = name.lastIndex(of: "-") else { return nil }
        let tail = name[name.index(after: dash)...]
        return tail.isEmpty ? nil : String(tail)
    }

    nonisolated static func profile(of bot: Bot, in profiles: [Profile]) -> Profile? {
        profiles.first { $0.runtimeName == bot.agentName }
            ?? profiles.first { $0.runtimeName.flatMap(suffix) == suffix(bot.agentName) && suffix(bot.agentName) != nil }
    }

    /// The bot's newest session and its newest page, with the workspace's notices for the bot woven in.
    func loadChat(_ bot: Bot) async {
        guard let api else { return }
        var chat = chats[bot.id] ?? Chat()
        do {
            let workspace = try await api.workspace()
            let session: SessionRef?
            if let agent = Self.liveAgent(of: bot, in: workspace) {
                session = SessionRef(core: workspace.core, address: agent.address, createdMs: agent.createdMs)
            } else {
                session = Self.profile(of: bot, in: try await api.profiles())?.sessions.first
            }
            var lines: [ChatLine] = []
            if let session {
                let page = try await api.history(session)
                lines = Transcript.lines(from: page.items)
                chat.before = page.before
            }
            let since = lines.first?.atMs ?? 0
            var readThrough: Int?
            var noticeProblem: String?
            do {
                let notices = try await api.botHistory(bot: bot.id, limit: 40).items
                lines += notices.filter { $0.atMs >= since }.compactMap(Transcript.line)
                readThrough = notices.last?.id
            } catch {
                if chat.session == session {
                    lines += chat.lines.filter { $0.id.hasPrefix("b") && $0.atMs >= since }
                }
                noticeProblem = error.localizedDescription
            }
            lines.sort { $0.atMs < $1.atMs }
            // A message still on its way stays until the server has it.
            let waiting = chat.lines.filter { mine in
                mine.pending && mine.id.hasPrefix("local") && !lines.contains { $0.role == .person && $0.text == mine.text }
            }
            chat.session = session
            chat.lines = lines + waiting
            chat.loaded = true
            chat.problem = noticeProblem
            if let last = readThrough, last > bot.readThrough {
                try? await api.markRead(bot: bot.id, through: last)
            }
        } catch {
            chat.problem = error.localizedDescription
            chat.loaded = true
        }
        chats[bot.id] = chat
    }

    /// The history line to mark read through: the newest line, never behind what the server already has.
    nonisolated static func readMark(newest: Int?, of bot: Bot) -> Int { max(newest ?? bot.readThrough, bot.readThrough) }

    /// Marks the bot's conversation read up to its newest line, without opening it.
    func markRead(_ bot: Bot) async {
        do { try await sendRead(bot) } catch { problem = error.localizedDescription }
    }

    /// Every unread bot; one problem line names the bots that could not be marked.
    func markAllRead() async {
        var failed: [String] = []
        var reason: String?
        for bot in bots where bot.unread > 0 {
            do { try await sendRead(bot) } catch {
                failed.append(bot.name)
                reason = reason ?? error.localizedDescription
            }
        }
        if let reason { problem = Self.markAllProblem(failed: failed, reason: reason) }
    }

    nonisolated static func markAllProblem(failed: [String], reason: String) -> String {
        "Couldn’t mark \(failed.joined(separator: ", ")) as read: \(reason)"
    }

    private func sendRead(_ bot: Bot) async throws {
        guard let api, bot.unread > 0 else { return }
        let newest = try await api.botHistory(bot: bot.id, limit: 1).items.last?.id
        try await api.markRead(bot: bot.id, through: Self.readMark(newest: newest, of: bot))
        if let index = bots.firstIndex(where: { $0.id == bot.id }) { bots[index].unread = 0 }
    }

    func loadOlder(_ bot: Bot) async {
        guard let api, var chat = chats[bot.id], let session = chat.session, let before = chat.before else { return }
        do {
            let page = try await api.history(session, before: before)
            chat.lines = Transcript.lines(from: page.items) + chat.lines
            chat.before = page.before
            chats[bot.id] = chat
        } catch {
            chats[bot.id]?.problem = error.localizedDescription
        }
    }

    // MARK: Sending

    /// Types the person's message into the bot's agent, or starts its agent with the message as the first task.
    func send(_ text: String, to bot: Bot) async {
        let message = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let api, !message.isEmpty else { return }
        let local = ChatLine(id: "local\(UUID().uuidString)", role: .person, text: message, atMs: Int64(Date().timeIntervalSince1970 * 1000), pending: true)
        var chat = chats[bot.id] ?? Chat()
        chat.lines.append(local)
        chat.sending = true
        chat.problem = nil
        chats[bot.id] = chat
        do {
            try await deliver(message, to: bot, api: api)
        } catch {
            chats[bot.id]?.lines.removeAll { $0.id == local.id }
            chats[bot.id]?.problem = error.localizedDescription
        }
        chats[bot.id]?.sending = false
        await loadChat(bot)
    }

    private func deliver(_ text: String, to bot: Bot, api: WorkspaceAPI) async throws {
        var workspace = try await api.workspace()
        if let agent = Self.liveAgent(of: bot, in: workspace) {
            // Wait for the turn it is on, like the Mac app: typing into a working agent would cut into it.
            var agent = agent
            for _ in 0..<45 where agent.status?.state == "working" {
                try await Task.sleep(for: .seconds(2))
                workspace = try await api.workspace()
                guard let now = Self.liveAgent(of: bot, in: workspace) else { break }
                agent = now
            }
            if agent.status?.state == "blocked" {
                throw WorkspaceAPI.Failure.http(409, "\(bot.name) is waiting at a question in its terminal. Answer it on the Mac or in the browser workspace first.")
            }
            if agent.status?.state == "working" {
                throw WorkspaceAPI.Failure.http(409, "\(bot.name) is still working on its last turn. Try again when it has answered.")
            }
            if Self.liveAgent(of: bot, in: workspace) != nil {
                try await api.message(agent, core: workspace.core, text: text)
                return
            }
        }
        let profiles = try await api.profiles()
        let body = try JSONSerialization.data(withJSONObject: try Self.launchBody(for: bot, text: text, workspace: workspace, profiles: profiles))
        let launched = try await api.launch(body)
        if launched.firstMessage?.sent == false {
            throw WorkspaceAPI.Failure.http(502, "\(bot.name)'s agent started but did not take the message: \(launched.firstMessage?.reason ?? "no reason given").")
        }
    }

    /// What starts a bot's agent with the person's message, the way the Mac app starts it.
    nonisolated static func launchBody(for bot: Bot, text: String, workspace: Workspace, profiles: [Profile]) throws -> [String: Any] {
        let usable = workspace.templates.filter { $0.error == nil }
        // Like the Mac app: a bot's own template, never another one, so its work stays on its program and account.
        let chosen = bot.template.isEmpty ? usable.first : usable.first(where: { $0.name == bot.template })
        guard let template = chosen else {
            throw WorkspaceAPI.Failure.http(409, bot.template.isEmpty
                ? "The server has no agent program set up to start \(bot.name)."
                : "\(bot.name) runs on \(bot.template), which this server can't start right now. Check it in SwarmHub for Mac.")
        }
        let profile = profile(of: bot, in: profiles)
        var body: [String: Any] = [
            "name": profile?.runtimeName ?? bot.agentName,
            "template": template.name,
            "task": Transcript.firstTask(text, instructions: bot.instructions),
            "expected_core": workspace.core,
        ]
        if let profile { body["profile_id"] = profile.id }
        if !bot.projects.isEmpty { body["projects"] = bot.projects }
        if bot.id.count == 36, UUID(uuidString: bot.id) != nil { body["workspace_id"] = bot.id.lowercased() }
        if template.modelAgent != nil {
            let own = bot.model.isEmpty || bot.model == "@provider-default" ? nil : bot.model
            if let model = own ?? template.models?.first?.id { body["model_id"] = model }
        }
        return body
    }

    func answer(_ option: String, to choices: ChatLine.Choices, from bot: Bot) async {
        await send(Transcript.answer(option, to: choices.prompt, from: bot.name), to: bot)
    }

    // MARK: Approvals and missions

    func decide(_ approval: Approvals.Pending, _ decision: String) async {
        guard let api else { return }
        do {
            try await api.decide(approval: approval.id, decision)
            approvals.removeAll { $0.id == approval.id }
        } catch {
            problem = error.localizedDescription
            if let fresh = try? await api.approvals() { approvals = fresh.pending }
        }
    }

    func missionPage(_ bot: Bot) async -> MissionPage? {
        guard let api else { return nil }
        let page = try? await api.mission(bot: bot.id)
        if let mission = page?.mission { missions[bot.id] = mission }
        return page
    }

    func changeMission(_ bot: Bot, _ action: String) async -> String? {
        guard let api else { return nil }
        do {
            try await api.changeMission(bot: bot.id, action)
            _ = await missionPage(bot)
            return nil
        } catch { return error.localizedDescription }
    }
}
