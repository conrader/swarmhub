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

    private struct SendResult {
        var session: SessionRef?
        var taskID: Int?
        var baseline: Int?
        let delivery: MessageDelivery
    }

    private var chatReads: [String: UUID] = [:]
    private var identityReads: [String: UUID] = [:]
    private var noticeReads: [String: UUID] = [:]
    private var writes: [String: Task<Void, Never>] = [:]
    @Published private(set) var connectionID = UUID()

    private func api(for connection: UUID) -> WorkspaceAPI? {
        connection == connectionID ? api : nil
    }

    private func resetPairing() {
        connectionID = UUID()
        chatReads.removeAll()
        identityReads.removeAll()
        noticeReads.removeAll()
        writes.removeAll()
        chats.removeAll()
        journal = nil
        journalProblem = nil
        bots = []
        mainBot = nil
        browserBot = nil
        missions = [:]
        approvals = []
        problem = nil
        approvalsProblem = nil
        serverVersion = nil
        layout = nil
        avatars = [:]
        workspace = nil
        helperLists = [:]
        folds = [:]
        health = ConnectionHealth()
        openAtLaunch = nil
        refreshing = false
    }

    private let journalDirectory: URL
    private var journal: ChatJournal?
    private var journals: [URL: ChatJournal] = [:]
    @Published private(set) var journalProblem: String?

    private func openJournal(for api: WorkspaceAPI) {
        let file = ChatJournal.file(for: api, directory: journalDirectory)
        let selected = journals[file] ?? ChatJournal(file: file)
        journals[file] = selected
        journal = selected
        restore(selected)
    }

    private func restore(_ journal: ChatJournal) {
        do {
            try journal.read()
            try journal.flush()
            journalProblem = nil
        } catch { journalProblem = Self.storageProblem }
        for (id, saved) in journal.saved {
            var chat = chats[id] ?? Chat()
            let recovered = saved.restored()
            if chat.session == nil { chat.select(recovered.session) }
            chat.outbox = recovered.outbox
            chat.draft = recovered.draft
            chat.draftRevision = recovered.draftRevision
            chat.dismissedSendFailures = recovered.dismissedSendFailures
            chat.rebuild()
            chats[id] = chat
        }
    }

    private static let storageProblem = "Chat storage is unavailable. Keep this app open to preserve unsaved text."

    func retryChatStorage(in connection: UUID) {
        guard connection == connectionID, let journal, journalProblem != nil else { return }
        if !journal.loaded { restore(journal) }
        else {
            do { try journal.flush(); journalProblem = nil }
            catch { journalProblem = Self.storageProblem }
        }
    }

    @discardableResult
    private func save(_ chat: Chat, for id: String) -> Bool {
        guard let journal else { return false }
        do { try journal.save(chat, for: id); journalProblem = nil; return true }
        catch { journalProblem = Self.storageProblem; return false }
    }

    private let keychain = KeychainCredentials()
    private let defaults: UserDefaults
    private static let addressKey = "workspaceAddress", tokenAccount = "workspace-token"

    /// Debug builds only: a bot chat to open at launch, for screenshots (`-OpenBot NAME`).
    @Published var openAtLaunch: String?
    /// A pairing link opened from the Camera app, waiting for the setup screen (or for confirmation to switch).
    @Published var pendingPairing: Pairing?

    /// `api`: a server to use as it is, without the saved one (tests).
    init(defaults: UserDefaults = .standard, api given: WorkspaceAPI? = nil, journalDirectory: URL? = nil) {
        self.journalDirectory = journalDirectory ?? URL.applicationSupportDirectory.appendingPathComponent("ChatJournal", isDirectory: true)
        self.defaults = defaults
        if let given {
            address = given.base.absoluteString
            api = given
            openJournal(for: given)
            return
        }
        #if DEBUG
        // Debug builds only: connect from launch arguments, without the Keychain (`-ServerAddress URL -ServerToken HEX`).
        let arguments = UserDefaults(suiteName: nil) ?? .standard
        if let typed = arguments.string(forKey: "ServerAddress"), let url = WorkspaceAPI.address(typed),
           let token = arguments.string(forKey: "ServerToken") {
            address = url.absoluteString
            let savedAPI = WorkspaceAPI(base: url, token: token)
            api = savedAPI
            openJournal(for: savedAPI)
            openAtLaunch = arguments.string(forKey: "OpenBot")
            return
        }
        #endif
        if let saved = defaults.string(forKey: Self.addressKey), let url = WorkspaceAPI.address(saved),
           let token = try? keychain.read(Self.tokenAccount) {
            address = saved
            let savedAPI = WorkspaceAPI(base: url, token: token)
            api = savedAPI
            openJournal(for: savedAPI)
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
            activate(candidate, workspace: workspace)
            await refresh(in: connectionID)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    /// Install a verified pairing before its directory request can suspend.
    func activate(_ candidate: WorkspaceAPI, workspace: Workspace) {
        if journal?.file != ChatJournal.file(for: candidate, directory: journalDirectory) {
            resetPairing()
            openJournal(for: candidate)
        }
        address = candidate.base.absoluteString
        api = candidate
        self.workspace = workspace
        serverVersion = workspace.bridge?.version
    }

    func disconnect() {
        try? keychain.remove(Self.tokenAccount)
        defaults.removeObject(forKey: Self.addressKey)
        resetPairing()
        api = nil
    }

    // MARK: Reading

    func refresh(in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        retryChatStorage(in: connection)
        func current() -> Bool { connection == connectionID && !Task.isCancelled }
        refreshing = true
        defer { if connection == connectionID { refreshing = false } }
        health.began(at: .now)
        do {
            async let directory = api.bots()
            async let pending = api.approvals()
            async let feed = api.botHistory(bot: "", after: nil, limit: 1)
            async let agents = api.workspace(codejobs: true)
            async let arrangement = api.layout()
            async let holder = api.browserBot()
            let found = try await directory
            guard current() else { return }
            bots = Self.ordered(found.bots, main: found.main)
            mainBot = found.main
            // The server answered: that is what the banner is about. The reads below fill in the list; one that is
            // slow or fails (a bot's helpers above all) does not make the server unreachable.
            problem = nil
            health.succeeded(at: .now)
            // Approvals are read on their own: a reading that fails must not stop the bots and missions.
            do {
                let list = try await pending.pending
                guard current() else { return }
                approvals = list
                approvalsProblem = nil
            } catch {
                guard current() else { return }
                approvalsProblem = error.localizedDescription
            }
            if let all = (try? await feed)?.missions {
                guard current() else { return }
                missions = Dictionary(all.map { ($0.bot, $0) }, uniquingKeysWith: { $1 })
            }
            // An older workspace has no layout: the list is then newest first, as the Mac shows it unarranged.
            // A layout that can't be read this time keeps the one on screen.
            do {
                let value = try await arrangement
                guard current() else { return }
                layout = value
            } catch {}
            // An older server without the route: nobody wears the globe.
            let holds = (try? await holder)?.bot
            guard current() else { return }
            if browserBot != holds { browserBot = holds }
            if let read = try? await agents {
                guard current() else { return }
                workspace = read
                let lists = await Self.helpers(of: bots, in: read, api: api)
                guard current() else { return }
                helperLists = lists
            }
        } catch WorkspaceAPI.Failure.unreachable(_) {
            guard current() else { return }
            // Shown by the banner only once it lasts (`ConnectionHealth`): one dropped request does not flash it.
            health.failed(at: .now)
        } catch {
            guard current() else { return }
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
    func helperTranscript(_ session: SessionRef, in connection: UUID) async throws -> [ChatLine] {
        guard let api = api(for: connection) else { return [] }
        let page = try await api.history(session)
        return connection == connectionID ? Transcript.lines(from: page.items) : []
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

    private func liveSession(of bot: Bot, in workspace: Workspace?) -> SessionRef? {
        guard let workspace, let agent = Self.liveAgent(of: bot, in: workspace) else { return nil }
        return SessionRef(core: workspace.core, address: agent.address, createdMs: agent.createdMs)
    }

    private func resolveSession(_ bot: Bot, api: WorkspaceAPI, connection: UUID) async throws -> SessionRef? {
        let roster = try await api.workspace()
        guard connection == connectionID, !Task.isCancelled else { throw CancellationError() }
        if let live = liveSession(of: bot, in: roster) { return live }
        return Self.profile(of: bot, in: try await api.profiles())?.sessions.first
    }

    func loadChat(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        let read = UUID()
        chatReads[bot.id] = read
        func current() -> Bool { !Task.isCancelled && chatReads[bot.id] == read }
        do {
            let session: SessionRef?
            if let chat = chats[bot.id], chat.loaded || chat.session != nil { session = chat.session }
            else if let live = liveSession(of: bot, in: workspace) { session = live }
            else { session = try await resolveSession(bot, api: api, connection: connection) }
            guard current() else { return }
            let page: HistoryPage?
            if let session { page = try await api.history(session) } else { page = nil }
            guard current() else { return }
            var chat = chats[bot.id] ?? Chat()
            if chat.session != session { noticeReads[bot.id] = nil }
            chat.select(session)
            if let page { chat.apply(page) }
            chat.loaded = true
            chat.problem = nil
            if chats[bot.id] != chat { chats[bot.id] = chat; save(chat, for: bot.id) }
        } catch {
            guard current() else { return }
            chats[bot.id, default: Chat()].problem = error.localizedDescription
        }
    }

    /// The visible transcript can keep polling its cached destination during a slow roster read.
    func refreshChatIdentity(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), let previous = chats[bot.id], previous.loaded || previous.session != nil else { return }
        let read = UUID()
        identityReads[bot.id] = read
        do {
            let session = try await resolveSession(bot, api: api, connection: connection)
            guard !Task.isCancelled, identityReads[bot.id] == read, var chat = chats[bot.id],
                  chat.session == previous.session, chat.session != session else { return }
            chatReads[bot.id] = nil
            noticeReads[bot.id] = nil
            chat.select(session)
            chat.loaded = session == nil
            chat.problem = nil
            chats[bot.id] = chat
            save(chat, for: bot.id)
            if session != nil { await loadChat(bot, in: connection) }
        } catch { /* Continue reading the last known session. */ }
    }

    func loadNotices(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), chats[bot.id]?.loaded == true else { return }
        let read = UUID()
        noticeReads[bot.id] = read
        guard let feed = try? await api.botHistory(bot: bot.id, limit: 40),
              !Task.isCancelled, noticeReads[bot.id] == read, var chat = chats[bot.id] else { return }
        chat.applyNotices(feed.items)
        if let newest = feed.items.last?.id { chat.readTarget = max(chat.readTarget ?? 0, newest) }
        if chats[bot.id] != chat { chats[bot.id] = chat }
    }

    var outstandingReceipts: [String: [Chat.Outgoing]] {
        chats.compactMapValues { chat in
            let items = chat.outbox.filter(\.tracksReceipt)
            return items.isEmpty ? nil : items
        }
    }

    func trackReceipts(in connection: UUID) async {
        guard connection == connectionID else { return }
        await withTaskGroup(of: Void.self) { group in
            for (botID, items) in outstandingReceipts {
                for item in items {
                    group.addTask {
                        while !Task.isCancelled {
                            await self.refreshReceipt(item, for: botID, in: connection)
                            try? await Task.sleep(for: .seconds(4))
                        }
                    }
                }
            }
        }
    }

    /// The exclusive before cursor fetches the page ending at the receipt, even
    /// after the task has left the latest page or the bot has switched sessions.
    func refreshReceipt(_ item: Chat.Outgoing, for botID: String, in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection), let journal, let session = item.session, let id = item.taskID, id > 0,
              chats[botID]?.outbox.contains(where: { $0.id == item.id && $0.tracksReceipt }) == true else { return }
        let page = try? await api.history(session, before: id == Int.max ? nil : id + 1)
        guard let row = page?.items.first(where: { $0.id == id && $0.kind == "task" }) else { return }
        // Once the view's epoch ends, only a terminal receipt can improve its journal.
        if connection != connectionID && row.state != "sent" && row.state != "not_sent" { return }
        if self.journal === journal {
            guard !Task.isCancelled || connection != connectionID, var chat = chats[botID], chat.settle(item, with: row) else { return }
            if chats[botID] != chat { chats[botID] = chat; save(chat, for: botID) }
        } else if var chat = journal.saved[botID]?.restored(interrupted: false), chat.settle(item, with: row) {
            try? journal.save(chat, for: botID)
        }
    }

    func allowAnotherSend(_ id: String, for bot: Bot, in connection: UUID) {
        guard connection == connectionID, var chat = chats[bot.id], let i = chat.outbox.firstIndex(where: { $0.id == id }),
              chat.outbox[i].needsReview else { return }
        chat.outbox[i].reviewed = true
        if chat.draft.isEmpty {
            chat.draft = chat.outbox[i].text
            chat.draftRevision += 1
        }
        chats[bot.id] = chat
        save(chat, for: bot.id)
    }

    func hasConfirmedSendFailure(for bot: Bot, in connection: UUID) -> Bool {
        connection == connectionID && chats[bot.id]?.hasConfirmedSendFailure == true
    }

    func dismissSendFailure(_ id: String, for bot: Bot, in connection: UUID) {
        guard connection == connectionID, var chat = chats[bot.id], chat.dismissSendFailure(id) else { return }
        chats[bot.id] = chat
        save(chat, for: bot.id)
    }

    /// Runs in the visible chat's task. Leaving it or advancing its target cancels
    /// the request/backoff. A slow receipt never holds the next transcript refresh.
    func acknowledgeWhileOpen(_ bot: Bot, through target: Int, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        while !Task.isCancelled, connectionID == connection, let chat = chats[bot.id],
              chat.readTarget == target, target > max(chat.acknowledgedThrough, bot.readThrough) {
            do {
                try await api.markRead(bot: bot.id, through: target)
                guard !Task.isCancelled, connectionID == connection else { return }
                if let previous = chats[bot.id]?.acknowledgedThrough {
                    chats[bot.id]?.acknowledgedThrough = max(previous, target)
                }
                return
            } catch {
                // The server applies max(read_through, target), including if a lost
                // response already advanced it. Retrying this receipt is idempotent.
                do { try await Task.sleep(for: .seconds(4)) } catch { return }
            }
        }
    }

    /// The history line to mark read through: the newest line, never behind what the server already has.
    nonisolated static func readMark(newest: Int?, of bot: Bot) -> Int { max(newest ?? bot.readThrough, bot.readThrough) }

    /// Marks the bot's conversation read up to its newest line, without opening it.
    func markRead(_ bot: Bot, in connection: UUID) async {
        do { try await sendRead(bot, in: connection) } catch {
            if connection == connectionID { problem = error.localizedDescription }
        }
    }

    /// Every unread bot; one problem line names the bots that could not be marked.
    func markAllRead(in connection: UUID) async {
        var failed: [String] = []
        var reason: String?
        for bot in bots where bot.unread > 0 {
            do { try await sendRead(bot, in: connection) } catch {
                failed.append(bot.name)
                reason = reason ?? error.localizedDescription
            }
        }
        if connection == connectionID, let reason { problem = Self.markAllProblem(failed: failed, reason: reason) }
    }

    nonisolated static func markAllProblem(failed: [String], reason: String) -> String {
        "Couldn’t mark \(failed.joined(separator: ", ")) as read: \(reason)"
    }

    private func sendRead(_ bot: Bot, in connection: UUID) async throws {
        guard let api = api(for: connection), bot.unread > 0 else { return }
        let newest = try await api.botHistory(bot: bot.id, limit: 1).items.last?.id
        guard connection == connectionID else { return }
        try await api.markRead(bot: bot.id, through: Self.readMark(newest: newest, of: bot))
        if connection == connectionID, let index = bots.firstIndex(where: { $0.id == bot.id }) { bots[index].unread = 0 }
    }

    func loadOlder(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), let chat = chats[bot.id], let session = chat.session, let cursor = chat.before,
              chat.loadingOlder == nil else { return }
        let requestID = UUID()
        chats[bot.id]?.loadingOlder = requestID
        func current() -> Bool {
            connection == connectionID && chats[bot.id]?.session == session && chats[bot.id]?.loadingOlder == requestID
        }
        defer { if current() { chats[bot.id]?.loadingOlder = nil } }
        do {
            let page = try await api.history(session, before: cursor)
            guard current(), !Task.isCancelled, var updated = chats[bot.id] else { return }
            updated.apply(page, before: cursor)
            updated.lastOlderPage = requestID
            chats[bot.id] = updated
            save(updated, for: bot.id)
        } catch {
            if current(), !Task.isCancelled { chats[bot.id]?.problem = error.localizedDescription }
        }
    }

    // MARK: Sending

    func setDraft(_ draft: String, for bot: Bot, in connection: UUID) {
        guard connection == connectionID else { return }
        var chat = chats[bot.id] ?? Chat()
        chat.draft = draft
        chat.draftRevision += 1
        chats[bot.id] = chat
        save(chat, for: bot.id)
    }

    /// Keep a copy and register the write synchronously in tap order. The next draft may be
    /// edited while this one is in flight. Only the matching acknowledged draft is cleared.
    @discardableResult
    func submit(_ text: String, to bot: Bot, in connection: UUID) -> Task<Void, Never>? {
        guard let api = api(for: connection) else { return nil }
        let message = text
        retryChatStorage(in: connection)
        var chat = chats[bot.id] ?? Chat()
        guard let journal, chat.canSend(message) else { return nil }
        let item = Chat.Outgoing(id: "local" + UUID().uuidString, text: message,
                                 atMs: Int64(Date.now.timeIntervalSince1970 * 1000), draftRevision: chat.draftRevision)
        chat.outbox.append(item)
        chat.rebuild()
        chats[bot.id] = chat
        guard save(chat, for: bot.id) else {
            chat.outbox[chat.outbox.count - 1].delivery = .failed("The iPhone could not save this send.")
            chat.rebuild()
            chats[bot.id] = chat
            save(chat, for: bot.id)
            return nil
        }
        let previous = writes[bot.id]
        let write = Task {
            await previous?.value
            guard connectionID == connection else { return }
            let receipt: SendResult
            do {
                receipt = try await deliver(message, to: bot, api: api, connection: connection, item: item)
            } catch {
                // All fallible reads and local validation precede the POST. Write errors
                // are classified at the POST itself, where a lost response is ambiguous.
                receipt = SendResult(delivery: .failed(error.localizedDescription))
            }
            let active = self.journal === journal
            guard var latest = active ? chats[bot.id] : journal.saved[bot.id]?.restored(interrupted: false),
                  let index = latest.outbox.firstIndex(where: { $0.id == item.id }) else { return }
            latest.lastCompletedWrite = item.id
            latest.outbox[index].session = receipt.session
            latest.outbox[index].taskID = receipt.taskID
            latest.outbox[index].delivery = receipt.delivery
            latest.outbox[index].baseline = receipt.baseline
            if receipt.delivery == .accepted || (receipt.delivery == .queued && receipt.taskID != nil) { latest.clearAcknowledgedDraft(item) }
            latest.rebuild()
            if active {
                chats[bot.id] = latest
                save(latest, for: bot.id)
                if connection == connectionID && !latest.sending { writes[bot.id] = nil }
            } else {
                // A response can arrive after switching accounts. Keep it with its original pairing.
                try? journal.save(latest, for: bot.id)
            }
        }
        writes[bot.id] = write
        return write
    }

    func send(_ text: String, to bot: Bot, in connection: UUID) async {
        guard let write = submit(text, to: bot, in: connection) else { return }
        await write.value
        if connectionID == connection { await loadChat(bot, in: connection) }
    }

    private func writeFailure(_ error: Error, session: SessionRef? = nil) -> SendResult {
        switch error as? WorkspaceAPI.Failure {
        case .notSent(_, let id):
            return SendResult(session: session, taskID: id, delivery: .failed(error.localizedDescription))
        case .unconfirmed(_, let id):
            return SendResult(session: session, taskID: id, delivery: .uncertain(error.localizedDescription))
        case .unauthorized, .forbidden:
            return SendResult(session: session, delivery: .failed(error.localizedDescription))
        default:
            return SendResult(session: session, delivery: .uncertain(error.localizedDescription))
        }
    }

    private func deliver(_ text: String, to bot: Bot, api: WorkspaceAPI, connection: UUID, item: Chat.Outgoing) async throws -> SendResult {
        // Keep the queued state throughout preflight. Cross this durable boundary immediately before the POST.
        func beginPost(session: SessionRef?, baseline: Int?) throws {
            guard connectionID == connection, !Task.isCancelled, var chat = chats[bot.id],
                  let index = chat.outbox.firstIndex(where: { $0.id == item.id }) else { throw CancellationError() }
            chat.outbox[index].session = session
            chat.outbox[index].baseline = baseline
            chat.outbox[index].delivery = .sending
            chat.rebuild()
            guard save(chat, for: bot.id) else { throw CocoaError(.fileWriteUnknown) }
            chats[bot.id] = chat
        }
        var workspace = try await api.workspace()
        guard connection == connectionID else { throw CancellationError() }
        if let agent = Self.liveAgent(of: bot, in: workspace) {
            // Wait for the turn it is on, like the Mac app: typing into a working agent would cut into it.
            var agent = agent
            for _ in 0..<45 where agent.status?.state == "working" {
                try await Task.sleep(for: .seconds(2))
                guard connection == connectionID else { throw CancellationError() }
                workspace = try await api.workspace()
                guard connection == connectionID else { throw CancellationError() }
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
                guard connectionID == connection else { throw CancellationError() }
                let session = SessionRef(core: workspace.core, address: agent.address, createdMs: agent.createdMs)
                // Only this preflight describes the intended session immediately before this POST.
                // A failed read leaves legacy receipts without a text-matching baseline.
                let baseline = (try? await api.history(session)).map { $0.items.last?.id ?? 0 }
                guard connectionID == connection else { throw CancellationError() }
                try beginPost(session: session, baseline: baseline)
                do {
                    let receipt = try await api.message(agent, core: workspace.core, text: text)
                    let delivery: MessageDelivery = receipt.taskId == nil && baseline == nil && receipt.delivery == .accepted
                        ? .uncertain("The server did not identify this task and its prior history was unavailable.")
                        : receipt.delivery
                    return SendResult(session: session, taskID: receipt.taskId, baseline: baseline, delivery: delivery)
                } catch { return writeFailure(error, session: session) }
            }
        }
        let profiles = try await api.profiles()
        let body = try JSONSerialization.data(withJSONObject: try Self.launchBody(for: bot, text: text, workspace: workspace, profiles: profiles))
        guard connectionID == connection else { throw CancellationError() }
        try beginPost(session: nil, baseline: nil)
        do {
            let launched = try await api.launch(body)
            let session = SessionRef(core: launched.core ?? workspace.core, address: launched.address, createdMs: launched.createdMs)
            return SendResult(session: session, taskID: launched.taskId, baseline: 0, delivery: launched.delivery)
        } catch { return writeFailure(error) }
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

    func answer(_ option: String, to choices: ChatLine.Choices, from bot: Bot, in connection: UUID) async {
        await send(Transcript.answer(option, to: choices.prompt, from: bot.name), to: bot, in: connection)
    }

    // MARK: Approvals and missions

    func decide(_ approval: Approvals.Pending, _ decision: String, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        do {
            try await api.decide(approval: approval.id, decision)
            guard connection == connectionID else { return }
            approvals.removeAll { $0.id == approval.id }
        } catch {
            guard connection == connectionID else { return }
            problem = error.localizedDescription
            if let fresh = try? await api.approvals(), connection == connectionID { approvals = fresh.pending }
        }
    }

    func missionPage(_ bot: Bot, in connection: UUID) async -> MissionPage? {
        guard let api = api(for: connection) else { return nil }
        let page = try? await api.mission(bot: bot.id)
        guard connection == connectionID else { return nil }
        if let mission = page?.mission { missions[bot.id] = mission }
        return page
    }

    func changeMission(_ bot: Bot, _ action: String, in connection: UUID) async -> String? {
        guard let api = api(for: connection) else { return nil }
        do {
            try await api.changeMission(bot: bot.id, action)
            _ = await missionPage(bot, in: connection)
            return nil
        } catch { return error.localizedDescription }
    }
}
