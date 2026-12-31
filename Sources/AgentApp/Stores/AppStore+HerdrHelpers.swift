import Foundation

/// A helper open in the detail column, in place of its bot's chat: `helperID` is `HerdrClient.Helper.id`.
struct HerdrHelperSelection: Hashable, Sendable {
    let botID: UUID
    let helperID: String
    var groupRuntime: String? = nil
    var source: HerdrHelperSource? = nil
    var archive: HerdrHelperSource? = nil
    struct Native: Hashable, Sendable {
        let thread: HerdrClient.NativeThread
        let core: String
        let owner: HerdrClient.AgentRef
        var server: HerdrServer
    }
    var native: Native? = nil
    var parent: HerdrHelperParent { .init(botID: botID, groupRuntime: groupRuntime, source: source, archive: archive) }
}

/// A bot can delegate from its direct chat and independently from each of its group sessions.
struct HerdrHelperParent: Hashable, Sendable {
    let botID: UUID
    var groupRuntime: String? = nil
    var source: HerdrHelperSource? = nil
    var archive: HerdrHelperSource? = nil

    func selection(for helper: HerdrClient.Helper) -> HerdrHelperSelection {
        .init(botID: botID, helperID: helper.id, groupRuntime: groupRuntime, source: source, archive: archive)
    }

    func children(of session: HerdrClient.AgentRef, core: String) -> Self {
        .init(botID: botID, groupRuntime: groupRuntime, source: .init(core: core, session: session), archive: archive)
    }
}

struct HerdrHelperSource: Hashable, Sendable {
    let core: String
    let session: HerdrClient.AgentRef
}

struct HelperBranch: Codable, Hashable {
    let core: String
    let owner: HerdrClient.AgentRef
    let child: HerdrClient.AgentRef
    let groupRuntime: String?
}

struct SidebarHelperSession: Identifiable {
    let id: HerdrHelperSelection
    let helper: HerdrClient.Helper
    let core: String
    let depth: Int
    var hasChildren: Bool
    let branch: HelperBranch
    let folded: Bool
}

extension Dictionary where Key == HerdrHelperParent {
    /// The direct chat's snapshot, used by the sidebar and per-bot details.
    subscript(botID: UUID) -> Value? {
        get { self[HerdrHelperParent(botID: botID)] }
        set { self[HerdrHelperParent(botID: botID)] = newValue }
    }
}

/// A successful read can contain zero helpers. A missing entry means the first read is pending.
enum HerdrHelperRead { case polled, streamed, unavailable }

/// Count workspace sessions once, including group sessions and nested helpers outside the selected chat.
struct ServerActivity: Equatable {
    var server: HerdrServer
    let agents: Int
    let helpers: Int

    init(server: HerdrServer, sessions: [HerdrClient.Agent]) {
        self.server = server
        var working = Set<HerdrClient.AgentRef>()
        var children = Set<HerdrClient.AgentRef>()
        for session in sessions where session.isLive && session.status?.state == "working"
            && session.warm != true && session.ready != false && session.firstMessage?.sent != false {
            working.insert(session.ref)
            if session.parent != nil { children.insert(session.ref) }
        }
        agents = working.count - children.count
        helpers = children.count
    }
}

enum HerdrHelperRoster: Equatable {
    case available(unattributed: Int, activity: ServerActivity? = nil), unavailable

    func activity(for server: HerdrServer) -> ServerActivity? {
        guard case .available(_, let activity) = self, activity?.server == server else { return nil }
        return activity
    }
}

struct HerdrHelperOverview {
    struct Row: Identifiable {
        let bot: Bot
        let helper: HerdrClient.Helper
        let groupName: String?
        let id: HerdrHelperSelection
    }

    struct NativeRow: Identifiable {
        struct ID: Hashable {
            let server: String
            let session: LiveTerminal.Source
        }

        let bot: Bot
        let groupName: String?
        let server: HerdrServer
        let target: LiveTerminal
        var id: ID { .init(server: server.id, session: target.id) }
    }

    var rows: [Row] = []
    var nativeRows: [NativeRow] = []
    var checking: [HerdrServer] = []
    var unavailable: [HerdrServer] = []
    var disconnected: [HerdrServer] = []
    var unattributed: [(server: HerdrServer, count: Int)] = []
    var hasConnectedServer = false
    var hasBots = false
    var confirmedEmpty: Bool {
        hasConnectedServer && rows.isEmpty && nativeRows.isEmpty && checking.isEmpty
            && unavailable.isEmpty && unattributed.isEmpty
    }
}

struct WorkspaceSteerTarget: Equatable {
    let session: HerdrClient.AgentRef
    /// Set when steering an in-progress human turn; `nil` when steering a working non-human turn (routine, outbox, mission).
    let task: Int?
}

/// A workspace read can confirm that a bot has no session, even when a cached model reading still has one.
struct HerdrAgentPresence: Equatable {
    var server: HerdrServer
    let session: HerdrClient.AgentRef?
    let vaultSessionStale: Bool?
    let isActive: Bool
    /// At a turn in its own session or in a group's. Unlike `isActive`, not while it starts or waits at a prompt.
    var isInTurn: Bool
    var steerableSession: WorkspaceSteerTarget? = nil
    let usage: HerdrClient.SessionUsage?
    let template: String?
    let program: String?
    let nextTemplate: String?
    let backgroundCommands: [HerdrClient.BackgroundCommand]
    /// False when the session runs without a terminal: its activity is shown in place of one.
    let hasTerminal: Bool

    init(server: HerdrServer, agent: HerdrClient.Agent?, program: String? = nil, nextTemplate: String? = nil) {
        self.server = server
        session = agent?.ref
        vaultSessionStale = agent?.vaultSessionStale
        usage = agent?.sessionUsage
        template = agent?.template
        hasTerminal = agent?.hasTerminal != false
        self.program = program
        self.nextTemplate = nextTemplate
        // Apart from `isActive`: a command that runs on is not the bot's work.
        backgroundCommands = agent?.isLive == true ? agent?.backgroundCommands ?? [] : []
        isInTurn = agent?.isInTurn == true
        isActive = agent?.isStarting == true || agent?.isInTurn == true || agent?.status?.state == "blocked"
    }

    func structurallyEquals(_ other: Self) -> Bool {
        server == other.server
            && session == other.session
            && vaultSessionStale == other.vaultSessionStale
            && steerableSession == other.steerableSession
            && isActive == other.isActive
            && isInTurn == other.isInTurn
            && template == other.template
            && program == other.program
            && nextTemplate == other.nextTemplate
            && backgroundCommands == other.backgroundCommands
            && hasTerminal == other.hasTerminal
    }

    /// True when two presence snapshots are identical except possibly for `server` auto-populating `directAddress`.
    func matchesAfterAutoPopulate(_ other: Self) -> Bool {
        guard server.matchesAfterAutoPopulate(other.server) else { return false }
        var normalized = self
        normalized.server = other.server
        return normalized == other
    }

    static func matchesAfterAutoPopulate(_ lhs: Self?, _ rhs: Self?) -> Bool {
        switch (lhs, rhs) {
        case (nil, nil): true
        case let (l?, r?): l.matchesAfterAutoPopulate(r)
        default: false
        }
    }
}

/// Helper agents of Herdr bots. A bot's agent starts them itself (`swarmhub-herdr helper start`, when the bot's
/// "Can start helper agents" switch told it how); the app shows them under the bot while the server lists them and
/// lets the person read one. Nothing here starts, steers or stops a helper.
extension AppStore {
    // MARK: The switch

    /// `UserDefaults`: a bot's own choice. Unset, every Herdr bot may start helpers: a helper is a sub-agent of its
    /// bot, and the server's helper settings limit what one runs on and how many an agent may have.
    static func herdrHelpersKey(_ botID: UUID) -> String { "herdrHelpers.\(botID.uuidString.lowercased())" }

    func startsHerdrHelpers(_ bot: Bot) -> Bool {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return false }
        return defaults.object(forKey: Self.herdrHelpersKey(bot.id)) as? Bool ?? true
    }

    func setStartsHerdrHelpers(_ on: Bool, for bot: Bot) { defaults.set(on, forKey: Self.herdrHelpersKey(bot.id)); objectWillChange.send() }

    // MARK: Reading them

    /// The one rule for "a helper works": Details lists exactly these under Active helpers, and the list, the bot on
    /// the message box and its Working place follow them. A helper that is only still open (blocked, failed, or done
    /// without an answer) works no more.
    ///
    /// While a listing cannot be read its last rows stay in the sidebar until `herdrHelperFailureLimit`, so they count
    /// for as long: a bot that rests must not stand over a sub-agent drawn as working.
    private func workingHelpers(of parent: HerdrHelperParent) -> (helpers: [HerdrClient.Helper], threads: [HerdrClient.NativeThread]) {
        guard let listing = herdrHelpers[parent] else { return ([], []) }
        // The threads of an ended session ended with it.
        return (listing.helpers.filter(\.hasOpenTask), parent.archive == nil ? listing.nativeThreads.filter(\.isWorking) : [])
    }

    private func activeCodingBotSets() -> (helpersWorking: Set<UUID>, unansweredDirect: Set<UUID>) {
        if let cached = lookupCaches.activeCodingBotsCache, cached.revision == herdrHelpersRevision {
            return (cached.helpersWorking, cached.unansweredDirect)
        }
        var helpersWorking: Set<UUID> = []
        var unansweredDirect: Set<UUID> = []
        for (parent, listing) in herdrHelpers {
            let working = workingHelpers(of: parent)
            if !working.helpers.isEmpty || !working.threads.isEmpty { helpersWorking.insert(parent.botID) }
            if listing.helpers.contains(where: { $0.isLive && $0.answered != true }) {
                unansweredDirect.insert(parent.botID)
            }
        }
        lookupCaches.activeCodingBotsCache = (herdrHelpersRevision, helpersWorking, unansweredDirect)
        lookupCaches.activeCodingBotsBuilds += 1
        return (helpersWorking, unansweredDirect)
    }

    /// The bots and helpers that work on `server` now. A bot counts for a turn of its own, not for a script it left
    /// running or for its helpers. The helpers are the ones Details lists, each once. Nil until the server was read:
    /// that is not the same as nobody working. A view that asks is drawn again when the answer may have changed.
    func workingAgents(on server: HerdrServer) -> WorkingAgentCounts? {
        let _ = (herdrPolling.fleet.presenceRevision, herdrPolling.fleet.helpersRevision, herdrPolling.quotas.serverRevision)
        let roster = helperRosters[server.id]
        let bots = herdrBots(on: server).filter { !$0.isReadOnlyArchive }
        let botIDs = Set(bots.map(\.id))
        var helpers: Set<LiveTerminal.Source> = []
        for (parent, listing) in herdrHelpers where botIDs.contains(parent.botID) {
            let working = workingHelpers(of: parent)
            helpers.formUnion(working.helpers.map { LiveTerminal.Source.agent($0.ref) })
            helpers.formUnion(working.threads.map { LiveTerminal(thread: $0, owner: listing.parent, core: listing.core).id })
        }
        let counts = WorkingAgentCounts(bots: bots.count(where: { herdrPresence(for: $0)?.isInTurn == true }), helpers: helpers.count)
        return counts.total > 0 || (roster != nil && roster != .unavailable) ? counts : nil
    }

    func activeCodingBotIDs() -> Set<UUID> { activeCodingBotSets().helpersWorking }

    /// A helper of the bot works now, as Details lists it. Its own agent does not count: that is the bot itself.
    func hasWorkingHelper(_ bot: Bot) -> Bool {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return false }
        return activeCodingBotSets().helpersWorking.contains(bot.id)
    }

    /// The shell commands the bot has running in the background, for its rows in the sidebar only: neither
    /// `hasWorkingHelper` nor `hasActiveCodingAgent` counts them.
    func backgroundCommands(of bot: Bot) -> [HerdrClient.BackgroundCommand] {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return [] }
        return herdrPresence(for: bot)?.backgroundCommands ?? []
    }

    /// The bot's own agent or a helper of it works, with or without an answer that runs in this app.
    func hasActiveCodingAgent(_ bot: Bot) -> Bool {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return false }
        return hasWorkingHelper(bot) || herdrPresence(for: bot)?.isActive == true
    }

    private func helperFoldsKey(for bot: Bot) -> String {
        "sidebar.foldedWorkspaceSessions." + bot.id.uuidString + "." + herdrServer(for: bot).id
    }

    private func foldedBranches(of bot: Bot) -> Set<HelperBranch> {
        guard let data = defaults.data(forKey: helperFoldsKey(for: bot)) else { return [] }
        return (try? JSONDecoder().decode(Set<HelperBranch>.self, from: data)) ?? []
    }

    func setHelperBranchFolded(_ closed: Bool, branch: HelperBranch, for bot: Bot) {
        var folds = foldedBranches(of: bot)
        guard closed != folds.contains(branch) else { return }
        if closed { folds.insert(branch) } else { folds.remove(branch) }
        let key = helperFoldsKey(for: bot)
        if folds.isEmpty { defaults.removeObject(forKey: key) }
        else if let data = try? JSONEncoder().encode(folds) { defaults.set(data, forKey: key) }
        objectWillChange.send()
    }

    func visibleHelperSessions(under root: HerdrHelperParent, for bot: Bot) -> [SidebarHelperSession] {
        let folds = foldedBranches(of: bot)
        return sidebarSessions(under: root) { folds.contains($0) }
    }

    func sidebarSessions(under root: HerdrHelperParent, isFolded: (HelperBranch) -> Bool = { _ in false }) -> [SidebarHelperSession] {
        guard let first = herdrHelpers[root] else { return [] }
        var pending = first.sidebarSessions.reversed().map { (root, $0, 0) }
        var seen: Set<HerdrClient.AgentRef> = [first.parent]
        var rows: [SidebarHelperSession] = []
        while let (parent, helper, depth) = pending.popLast() {
            guard seen.insert(helper.ref).inserted else { continue }
            let key = parent.children(of: helper.ref, core: first.core)
            let children = herdrHelpers[key]?.sidebarSessions ?? []
            let selection = parent.selection(for: helper)
            let branch = HelperBranch(core: first.core, owner: parent.source?.session ?? first.parent, child: helper.ref, groupRuntime: parent.groupRuntime)
            let closed = isFolded(branch)
            rows.append(.init(id: selection, helper: helper, core: first.core, depth: depth,
                              hasChildren: herdrHelpers[key]?.hasSidebarSessions == true, branch: branch, folded: closed))
            if !closed {
                pending += children.reversed().map { (key, $0, depth + 1) }
            }
        }
        return rows
    }

    func delegatingSession(for selection: HerdrHelperSelection) -> SidebarHelperSession? {
        guard let source = selection.source else { return nil }
        let root = HerdrHelperParent(botID: selection.botID, groupRuntime: selection.groupRuntime, archive: selection.archive)
        guard herdrHelpers[root]?.core == source.core else { return nil }
        return sidebarSessions(under: root).first { $0.helper.ref == source.session }
    }

    enum HelperBackDestination {
        case session(HerdrHelperSelection, String)
        case group(GroupChat)
        case chat(Bot)

        func delegatorName(for bot: Bot) -> String {
            if case .session(_, let name) = self { return name }
            return bot.name
        }

        var name: String {
            switch self {
            case .session(_, let name): name
            case .group(let group): group.name
            case .chat(let bot): bot.name
            }
        }
    }

    func backDestination(for selection: HerdrHelperSelection, of bot: Bot) -> HelperBackDestination {
        guard selection.botID == bot.id else { return .chat(bot) }
        let conversation = groupOwningHelper(selection, of: bot).map(HelperBackDestination.group) ?? .chat(bot)
        if let native = selection.native {
            guard native.server == herdrServer(for: bot) else { return conversation }
            if let list = herdrHelpers[selection.parent], list.core == native.core, list.parent == native.owner {
                let threads = list.nativeThreads.filter { $0.provider == native.thread.provider }
                if let child = threads.first(where: { $0.id == selection.helperID }), child.id != child.parent,
                   let parent = threads.first(where: { $0.id == child.parent }) {
                    let target = HerdrHelperSelection(botID: bot.id, helperID: parent.id, groupRuntime: selection.groupRuntime,
                                                     source: selection.source, archive: selection.archive,
                                                     native: .init(thread: parent, core: list.core, owner: list.parent, server: native.server))
                    return .session(target, parent.name)
                }
            }
            guard selection.source?.core == native.core, selection.source?.session == native.owner else { return conversation }
        }
        if let parent = delegatingSession(for: selection) { return .session(parent.id, parent.helper.name) }
        return conversation
    }

    func open(_ destination: HelperBackDestination, of bot: Bot) {
        switch destination {
        case .session(let selection, _): open(bot, helper: selection)
        case .group(let group): openAndFocusComposer(.group(group))
        case .chat(let owner): openAndFocusComposer(.bot(owner))
        }
    }

    func groupOwningHelper(_ selection: HerdrHelperSelection, of bot: Bot) -> GroupChat? {
        guard bot.id == selection.botID, let runtime = selection.groupRuntime else { return nil }
        return groups.first { $0.memberIDs.contains(bot.id) && approvalAgentNames(for: bot, in: $0).contains(runtime) }
    }

    func herdrHasUnansweredHelpers(_ bot: Bot, parent: HerdrClient.AgentRef? = nil) -> Bool {
        if parent == nil {
            return activeCodingBotSets().unansweredDirect.contains(bot.id)
        }
        return herdrHelpers.contains { key, list in
            key.botID == bot.id && list.parent == parent && list.helpers.contains { $0.isLive && $0.answered != true }
        }
    }

    private func groupHelperParents(of bot: Bot) -> [HerdrHelperParent: String] {
        var names: [HerdrHelperParent: String] = [:]
        for group in groups where group.memberIDs.contains(bot.id) {
            // Both the stored legacy session and the current send route can still own live children.
            let sessions = [turnSessionID(in: group, bot: bot), group.session(for: bot.id)].compactMap { $0 }
            for session in Set(sessions) {
                if let name = HerdrBackend.groupRuntimeName(sessionID: session, botID: bot.id) {
                    names[.init(botID: bot.id, groupRuntime: name)] = group.name
                }
            }
        }
        return names
    }

    var herdrHelperOverview: HerdrHelperOverview {
        var result = HerdrHelperOverview()
        let servers = herdrServers
        let watch = herdrHelperWatch(servers: servers, sshIsOpen: isHerdrServerConnected)
        var included: Set<String> = [], checking: Set<String> = [], unavailable: Set<String> = []
        var seenNative: Set<HerdrHelperOverview.NativeRow.ID> = []
        let parents = Dictionary(grouping: Set(herdrHelperReads.keys).union(herdrHelpers.keys), by: \.botID)
        for bot in bots where bot.backend == .herdr && !bot.isReadOnlyArchive {
            result.hasBots = true
            let server = herdrServer(for: bot, in: servers)
            guard watch[server.id] != nil else {
                if server.kind == .ssh && !result.disconnected.contains(server) { result.disconnected.append(server) }
                continue
            }
            included.insert(server.id)
            let direct = HerdrHelperParent(botID: bot.id)
            if herdrHelperReads[direct] == nil { checking.insert(server.id) }
            for parent in (parents[bot.id] ?? []).sorted(by: { ($0.groupRuntime ?? "") < ($1.groupRuntime ?? "") }) {
                if herdrHelperReads[parent] == .unavailable { unavailable.insert(server.id) }
                guard let listing = herdrHelpers[parent] else { continue }
                let groupName = helperGroupNames[parent] ?? parent.groupRuntime
                let working = workingHelpers(of: parent)
                for helper in working.helpers {
                    let id = parent.selection(for: helper)
                    result.rows.append(.init(bot: bot, helper: helper, groupName: groupName, id: id))
                }
                for thread in working.threads {
                    let row = HerdrHelperOverview.NativeRow(bot: bot, groupName: groupName, server: server,
                                                            target: LiveTerminal(thread: thread, owner: listing.parent, core: listing.core))
                    if seenNative.insert(row.id).inserted { result.nativeRows.append(row) }
                }
            }
        }
        for server in servers where included.contains(server.id) {
            switch helperRosters[server.id] {
            case .available(let count, _):
                if count > 0 { result.unattributed.append((server, count)) }
            case .unavailable: unavailable.insert(server.id)
            case nil: checking.insert(server.id)
            }
        }
        result.hasConnectedServer = !included.isEmpty
        result.checking = servers.filter { checking.contains($0.id) && !unavailable.contains($0.id) }
        result.unavailable = servers.filter { unavailable.contains($0.id) }
        return result
    }

    func herdrTerminalSession(for bot: Bot) -> HerdrClient.AgentRef? {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return nil }
        if let presence = herdrAgentPresence[bot.id] { return presence.server.matchesAfterAutoPopulate(herdrServer(for: bot)) ? presence.session : nil }
        return herdrAgentReadings[bot.id]?.session
    }

    func herdrPresence(for bot: Bot) -> HerdrAgentPresence? {
        guard let presence = herdrAgentPresence[bot.id], presence.server.matchesAfterAutoPopulate(herdrServer(for: bot)) else { return nil }
        return presence
    }

    func forgetHerdrAgentState(for bot: Bot) {
        for groupID in herdrPromptBook.groupSignIns.keys { herdrPromptBook.groupSignIns[groupID]?[bot.id] = nil }
        helperListingFailures = helperListingFailures.filter { $0.key.botID != bot.id }
        archivedHelperRevisions = archivedHelperRevisions.filter { $0.key.botID != bot.id }
        helperGroupNames = helperGroupNames.filter { $0.key.botID != bot.id }
        herdrStreamingParents = herdrStreamingParents.filter { $0.botID != bot.id }
        herdrStreamedHelpersAt = herdrStreamedHelpersAt.filter { $0.key.botID != bot.id }
        herdrStreamServers = herdrStreamServers.filter { $0.key.botID != bot.id }
        herdrHelpers = herdrHelpers.filter { $0.key.botID != bot.id }
        herdrHelperReads = herdrHelperReads.filter { $0.key.botID != bot.id }
        herdrAgentPresence[bot.id] = nil
        herdrReadingUpdated[bot.id] = nil
        herdrReadingConfigKeys[bot.id] = nil
        herdrAgentReadings[bot.id] = nil
        herdrReadiness[bot.id] = nil
    }

    /// Discover sidebar sessions on local, address and already-connected SSH servers. An open chat,
    /// work in progress or previously observed helpers can also reconnect an SSH workspace.
    /// An answered helper still live is read often so its terminal disappears when it stops.
    func herdrHelperWatch() -> [String: Bool] { herdrHelperWatch(servers: herdrServers, sshIsOpen: isHerdrServerConnected) }

    func herdrHelperWatch(servers: [HerdrServer], sshIsOpen: (String) -> Bool) -> [String: Bool] {
        var watch: [String: Bool] = [:]
        let live = Set(herdrHelpers.compactMap { key, list in
            let working = list.helpers.contains(where: \.isLive) || list.nativeThreads.contains(where: \.isWorking)
            return working ? key.botID : nil
        })
        let cached = Set(herdrHelpers.keys.filter { $0.archive == nil }.map(\.botID))
        for bot in bots where bot.backend == .herdr && !bot.isReadOnlyArchive {
            let server = herdrServer(for: bot, in: servers)
            guard watch[server.id] != true else { continue }
            let awaitsHelper = bot.promotedHelper.map { $0.awaitsReply && $0.serverID == server.id } ?? false
            let busy = awaitsHelper || isAnswering(bot) || herdrReadiness[bot.id]?.isStarting == true
                || herdrAgentPresence[bot.id].map { $0.server.matchesAfterAutoPopulate(server) && $0.isActive } == true || live.contains(bot.id)
            let isOpen = selectedGroup?.memberIDs.contains(bot.id) ?? (selectedBot?.id == bot.id)
            if server.kind != .ssh || server.usesDirectHTTPS || sshIsOpen(server.id) || isOpen || busy || cached.contains(bot.id) {
                watch[server.id] = busy
            }
        }
        return watch
    }

    /// Reads the watched bots' helpers until the app quits. One request per server finds each bot's agent and whether
    /// it has helpers at all; only an agent that has some costs a second one.
    func startHerdrHelperPolling(often: Duration = .seconds(3), seldom: Duration = .seconds(12)) {
        guard launchWorkEnabled, herdrHelperPoll == nil else { return }
        herdrHelperPoll = Task { [weak self] in
            let clock = ContinuousClock()
            var last: [String: ContinuousClock.Instant] = [:]
            var reading: [String: Task<Void, Never>] = [:]
            var archives: [String: HelperArchiveLoader] = [:]
            defer {
                for task in reading.values { task.cancel() }
                for loader in archives.values { loader.cancel() }
            }
            while !Task.isCancelled, let store = self {
                let servers = store.herdrServers
                let watch = store.herdrHelperWatch(servers: servers, sshIsOpen: store.isHerdrServerConnected)
                store.expireHerdrHelperRosters(watching: watch, at: clock.now)
                last = last.filter { watch[$0.key] != nil }
                for id in archives.keys where watch[id] == nil && reading[id] == nil {
                    archives.removeValue(forKey: id)?.cancel()
                }
                // Who holds each server's browser, for the globe on its avatar (once a minute at most).
                for server in watch.keys {
                    if let found = store.herdrServer(id: server) { Task { await store.refreshBrowserBoxHolder(on: found) } }
                }
                let background = AppForeground.shared.isBackground
                for (server, busy) in watch where reading[server] == nil {
                    let interval = PollCadence.interval(busy ? often : seldom, background: background)
                    guard last[server].map({ clock.now - $0 >= interval }) ?? true else { continue }
                    let loader = archives[server] ?? HelperArchiveLoader()
                    archives[server] = loader
                    reading[server] = Task {
                        await store.refreshHerdrHelpers(on: server, archives: loader)
                        last[server] = clock.now
                        reading[server] = nil
                    }
                }
                // In front it looks every second; behind, it sleeps until the next read is due (`PollCadence`).
                let pause = PollCadence.helperPollPause(now: clock.now, last: last, reading: Set(reading.keys), watch: watch,
                                                        often: often, seldom: seldom, background: background)
                if background { try? await AppForeground.shared.pause(pause / PollCadence.backgroundFactor) }
                else { try? await Task.sleep(for: pause) }
            }
        }
    }

    /// Triggers an immediate workspace/helper refresh for all watched servers (on wake, path change, or server edit),
    /// cancelling any stale pre-sleep poll wait so direct HTTPS resolves right away.
    func reconcileHerdrHelpers() {
        guard launchWorkEnabled else { return }
        herdrWorkspaceCaches.removeAll()
        if herdrHelperPoll != nil {
            herdrHelperPoll?.cancel()
            herdrHelperPoll = nil
            startHerdrHelperPolling()
        } else {
            let watch = herdrHelperWatch()
            for serverID in watch.keys {
                Task { [weak self] in await self?.refreshHerdrHelpers(on: serverID) }
            }
        }
    }

    /// How many reads of a server may fail in a row before its bots' helpers are taken off the screen.
    static let herdrHelperFailureLimit = 5
    private static let helperRosterLifetime: Duration = .seconds(25)

    /// An empty roster can confirm inactivity only while fresh. This also runs during a stalled refresh.
    func expireHerdrHelperRosters(watching watch: [String: Bool], at now: ContinuousClock.Instant) {
        helperRosterObserved = helperRosterObserved.filter { watch[$0.key] != nil }
        let fresh = helperRosters.filter { id, roster in
            guard watch[id] != nil else { return false }
            if case .available = roster, let observed = helperRosterObserved[id] {
                return now - observed < Self.helperRosterLifetime
            }
            return true
        }
        if fresh != helperRosters { helperRosters = fresh }
    }

    private enum HelperPollResult: Sendable { case success(HerdrClient.Helpers?), unavailable }

    /// The periodic poll owns one history fetch per server. Subsequent rosters can invalidate
    /// individual revisions without cancelling an entire cold-start backlog.
    @MainActor final class HelperArchiveLoader {
        private(set) var task: Task<Void, Never>?
        private(set) var targets: [HerdrHelperParent: HerdrClient.ArchivedHelperParent] = [:]
        private(set) var generation: UInt64 = 0
        private var runningServer: HerdrServer?

        func cancel() {
            task?.cancel()
            task = nil
            runningServer = nil
            targets = [:]
        }

        func update(on server: HerdrServer, targets: [HerdrHelperParent: HerdrClient.ArchivedHelperParent], discard: Bool) {
            if discard || targets.isEmpty || runningServer.map({ !server.matchesAfterAutoPopulate($0) }) == true {
                cancel()
            }
            self.targets = targets
        }

        func start(on server: HerdrServer, load: @escaping @MainActor (UInt64) async -> Void) {
            generation += 1
            runningServer = server
            task = Task(priority: .utility) { [weak self, generation] in
                defer {
                    // Cancellation can finish after a replacement has already started.
                    if self?.generation == generation {
                        self?.task = nil
                        self?.runningServer = nil
                    }
                }
                await load(generation)
            }
        }
    }

    /// One-off refreshes also await history. The periodic watch keeps polling live sessions independently.
    func refreshHerdrHelpers(on serverID: String, archives loader: HelperArchiveLoader? = nil) async {
        guard let server = herdrServer(id: serverID) else { loader?.cancel(); return }
        let started = ContinuousClock.now
        let previousPresence = herdrAgentPresence, previousHelpers = herdrHelpers, previousReads = herdrHelperReads
        let client = try? herdrClient(for: server)
        let read: (workspace: HerdrClient.Workspace, prefersLegacy: Bool)?
        var needsLogin = false
        do {
            read = try await client?.workspaceWithHelperParents(preferLegacy: legacyHelperParentServers.contains(server))
        }
        catch {
            read = nil
            needsLogin = server.kind == .ssh && HerdrTunnel.offersPassword(error)
        }
        guard !Task.isCancelled, var activeServer = herdrServer(id: serverID), activeServer.matchesAfterAutoPopulate(server) else { return }
        if let read {
            if read.prefersLegacy { legacyHelperParentServers.insert(activeServer) }
            else { legacyHelperParentServers.remove(activeServer) }
        }
        let workspace = read?.workspace
        herdrPolling.serverLoad(for: activeServer).record(workspace?.serverLoad)
        let request = needsLogin && !herdrTunnels.isOpen(serverID) ? activeServer : nil
        if sshLoginRequests[serverID] != request { sshLoginRequests[serverID] = request }
        if let workspace {
            if let statuses = workspace.taskStatuses { projectWorkspaceStatuses(statuses, on: activeServer, started: started) }
            let gainedQueue = botQueueCores[activeServer] == nil && workspace.botMessageQueue == true
            botQueueCores[activeServer] = workspace.botMessageQueue == true ? workspace.core ?? "" : nil
            if workspace.botChoiceReply == true { botChoiceReplyServers.insert(activeServer) }
            else { botChoiceReplyServers.remove(activeServer) }
            if workspace.steerQueueFallback == true { steerQueueServers.insert(activeServer) }
            else { steerQueueServers.remove(activeServer) }
            // A bridge can come back or upgrade without a Mac network path change.
            if workspace.botMessageQueue == true, gainedQueue || herdrHelperFailures[serverID, default: 0] > 0 {
                reconcileSubmissions(on: activeServer)
            }
            let rows = AIQuota.rows(
                workspace.aiQuota ?? [],
                server: activeServer,
                core: workspace.core,
                templates: workspace.templates
            )
            if herdrAIQuotas[activeServer.id] != rows { herdrAIQuotas[activeServer.id] = rows }
        }
        let group = herdrBots(on: activeServer).filter { !$0.isReadOnlyArchive }
        var results: [HerdrHelperParent: HelperPollResult] = [:]
        var targets: [(HerdrHelperParent, HerdrClient.Agent?)] = []
        var archiveTargets: [HerdrHelperParent: HerdrClient.ArchivedHelperParent] = [:]
        let archives = workspace?.archivedHelperParents ?? []
        let rootArchives = Dictionary(grouping: archives.filter { $0.delegatedBy == nil }, by: \.agent)
        let directNames = Dictionary(grouping: group.map { $0.herdrAgentName },
                                     by: HerdrClient.suffix(of:))
        let renamedArchives = Dictionary(grouping: rootArchives.keys.filter { name in
            let registered = directNames[HerdrClient.suffix(of: name)]
            return registered?.count == 1 && registered?.first != name
        }, by: HerdrClient.suffix(of:))
        var nestedArchives: [HerdrHelperSource: [HerdrClient.ArchivedHelperParent]] = [:]
        for archive in archives {
            if let owner = archive.delegatedBy {
                nestedArchives[.init(core: archive.core, session: owner), default: []].append(archive)
            }
        }
        let botIDs = Set(bots.map(\.id))
        var presence = herdrAgentPresence.filter { botIDs.contains($0.key) }
        var readiness: [UUID: HerdrAgentReadiness?] = [:]
        var groupNames: [HerdrHelperParent: String] = [:]
        var auditInputs: [(bot: Bot, direct: HerdrClient.Agent?, groupInTurn: Bool)] = []
        let usableTemplates = workspace?.templates.filter { $0.error == nil } ?? []
        for bot in group {
            if let efforts = workspace?.botReasoningEfforts {
                herdrPolling.botBox(for: bot.id).recordCodexEffort(
                    efforts[bot.id.uuidString.lowercased()], on: activeServer, readStarted: started
                )
            }
            let direct = workspace.flatMap { client?.liveAgent(named: bot.herdrAgentName, in: $0) }
            let names = groupHelperParents(of: bot)
            let groupSessions = Set(names.keys.compactMap(\.groupRuntime))
            let groupInTurn = workspace?.agents.contains(where: { $0.isLive && $0.parent == nil && $0.isInTurn && groupSessions.contains($0.name) }) == true
            if workspace != nil {
                auditInputs.append((bot: bot, direct: direct, groupInTurn: groupInTurn))
            }
            if let workspace, HerdrAgentPresence.matchesAfterAutoPopulate(previousPresence[bot.id], herdrAgentPresence[bot.id]) {
                let nextTemplate = herdrTemplate(for: bot)
                let template: HerdrClient.Template?
                if let direct {
                    template = workspace.templates.first { $0.name == direct.template }
                } else {
                    template = HerdrAgentReading.template(own: nextTemplate, shared: nil, in: usableTemplates).template
                }
                presence[bot.id] = HerdrAgentPresence(server: activeServer, agent: direct, program: template?.programName, nextTemplate: nextTemplate)
                if groupInTurn {
                    presence[bot.id]?.isInTurn = true
                }
                if workspace.currentTurnSteer == true, workspace.taskStatuses != nil, let direct, direct.isLive, direct.opencodeApi != true,
                   direct.takesMessagesMidTurn {
                    if let task = direct.activeHumanTask {
                        presence[bot.id]?.steerableSession = WorkspaceSteerTarget(session: direct.ref, task: task)
                    } else if direct.isInTurn {
                        presence[bot.id]?.steerableSession = WorkspaceSteerTarget(session: direct.ref, task: nil)
                    }
                }
                if let direct, var reading = herdrAgentReadings[bot.id], reading.session == direct.ref,
                   reading.core == workspace.core, reading.codexSessionModel != direct.codexSessionModel {
                    reading.codexSessionModel = direct.codexSessionModel
                    herdrReadingUpdated[bot.id] = .now
                    herdrAgentReadings[bot.id] = reading
                }
                readiness[bot.id] = .some(HerdrAgentReadiness(direct, in: workspace))
            }
            groupNames.merge(names) { _, new in new }
            for parent in [HerdrHelperParent(botID: bot.id)] + Array(names.keys) {
                if let name = parent.groupRuntime {
                    targets.append((parent, workspace?.agents.first { $0.isLive && $0.parent == nil && $0.name == name }))
                } else {
                    targets.append((parent, direct))
                }
                let name = parent.groupRuntime ?? bot.herdrAgentName
                let priorNames = parent.groupRuntime == nil ? renamedArchives[HerdrClient.suffix(of: name)] ?? [] : []
                for archive in ([name] + priorNames).flatMap({ rootArchives[$0] ?? [] }) {
                    let source = HerdrHelperSource(core: archive.core, session: archive.session)
                    let key = HerdrHelperParent(botID: bot.id, groupRuntime: parent.groupRuntime, archive: source)
                    archiveTargets[key] = archive
                    groupNames[key] = names[parent]
                    targets.append((key, nil))
                }
            }
        }
        if presence != herdrAgentPresence { herdrAgentPresence = presence }
        if workspace != nil { noteHerdrReadiness(readiness, watched: group, on: activeServer) }
        if let workspace {
            let auditNow = now()
            let standingSnapshots = auditInputs.map {
                botStandingSnapshot(for: $0.bot, workspace: workspace, directAgent: $0.direct, groupInTurn: $0.groupInTurn, now: auditNow)
            }
            UIClickDiagnostics.shared.auditBotStandings(standingSnapshots, now: auditNow)
            auditForegroundUnreadConsistency(now: auditNow)
        }

        if let workspace, let core = workspace.core {
            let live = workspace.agents.filter { $0.isLive && $0.parent != nil }
            let children = Dictionary(grouping: live) { $0.parent }
            let saved = Set(workspace.helperSessionParents ?? [])
            var visited = Set(targets.compactMap { $0.1.map { HerdrHelperSource(core: core, session: $0.ref) } })
            var cursor = 0
            while cursor < targets.count {
                let (root, owner) = targets[cursor]
                cursor += 1
                guard let ref = owner?.ref ?? archiveTargets[root]?.session else { continue }
                let ownerCore = archiveTargets[root]?.core ?? core
                let source = HerdrHelperSource(core: ownerCore, session: ref)
                for archive in nestedArchives[source] ?? [] {
                    let child = HerdrHelperSource(core: ownerCore, session: archive.session)
                    guard visited.insert(child).inserted else { continue }
                    let key = root.children(of: archive.session, core: ownerCore)
                    archiveTargets[key] = archive
                    groupNames[key] = groupNames[root]
                    targets.append((key, nil))
                }
                guard ownerCore == core else { continue }
                for child in children[ref] ?? [] where visited.insert(.init(core: core, session: child.ref)).inserted {
                    guard children[child.ref] != nil || saved.contains(child.ref) || nestedArchives[.init(core: core, session: child.ref)] != nil else { continue }
                    let key = root.children(of: child.ref, core: core)
                    groupNames[key] = groupNames[root]
                    targets.append((key, child))
                }
            }
        } else if workspace == nil {
            // Keep the same grace period for nested sessions during a temporary disconnect.
            let watched = Set(group.map(\.id))
            for key in previousHelpers.keys where (key.source != nil || key.archive != nil) && watched.contains(key.botID) {
                targets.append((key, nil))
            }
        }

        // A live child in the roster takes priority over parents with only saved results.
        let liveParents = Set(workspace?.agents.filter(\.isLive).compactMap(\.parent) ?? [])
        let currentTargets = targets.filter { archiveTargets[$0.0] == nil }
        func hasLiveChildren(_ agent: HerdrClient.Agent?) -> Bool {
            agent.map { liveParents.contains($0.ref) } ?? false
        }
        let ordered = currentTargets.sorted { hasLiveChildren($0.1) && !hasLiveChildren($1.1) }
        for (parent, agent) in ordered {
            guard !Task.isCancelled else { return }
            guard !streamOwnsHerdrHelpers(parent) else { continue }
            guard let client, let workspace else {
                results[parent] = .unavailable
                continue
            }
            do {
                var list: HerdrClient.Helpers?
                if let agent {
                    let readingChat = parent.groupRuntime == nil && selectedGroup == nil && selectedBot?.id == parent.botID
                    let previous = herdrHelpers[parent]
                    let sameLaunch = previous?.parent == agent.ref && previous?.core == workspace.core
                    list = try await client.helpers(of: agent, in: workspace, includeLastResult: readingChat || sameLaunch)
                    if let list, list.parent != agent.ref || (workspace.core != nil && workspace.core != list.core) {
                        results[parent] = .unavailable
                        continue
                    }
                }
                // On first discovery, show the validated list immediately. A different live
                // parent may have only saved results and take much longer to answer.
                if let list, previousHelpers[parent] == nil, herdrHelpers[parent] == nil,
                   list.helpers.contains(where: \.isLive) || list.nativeThreads.contains(where: \.isWorking),
                   !Task.isCancelled, !streamOwnsHerdrHelpers(parent), herdrHelperReads[parent] == previousReads[parent],
                   let latest = herdrServer(id: serverID), latest.matchesAfterAutoPopulate(activeServer),
                   herdrBots(on: latest).contains(where: { $0.id == parent.botID && !$0.isReadOnlyArchive }) {
                    helperListingFailures[parent] = nil
                    herdrHelpers[parent] = list
                    herdrHelperReads[parent] = .polled
                } else {
                    results[parent] = .success(list?.hasSidebarSessions == true ? list : nil)
                }
            } catch {
                results[parent] = .unavailable
            }
        }
        guard !Task.isCancelled, let latestServer = herdrServer(id: serverID), latestServer.matchesAfterAutoPopulate(activeServer) else { return }
        if latestServer != activeServer {
            for bot in herdrBots(on: latestServer) where presence[bot.id]?.server == activeServer {
                presence[bot.id]?.server = latestServer
            }
            activeServer = latestServer
        }
        if workspace == nil { herdrHelperFailures[serverID, default: 0] += 1 }
        else { herdrHelperFailures[serverID] = nil }
        let discard = client == nil || herdrHelperFailures[serverID, default: 0] >= Self.herdrHelperFailureLimit
        let current = herdrBots(on: activeServer).filter { !$0.isReadOnlyArchive }
        if discard && workspace == nil {
            for bot in current where HerdrAgentPresence.matchesAfterAutoPopulate(previousPresence[bot.id], herdrAgentPresence[bot.id]) {
                presence[bot.id] = HerdrAgentPresence(server: activeServer, agent: nil)
                readiness[bot.id] = .some(nil)
            }
            if presence != herdrAgentPresence { herdrAgentPresence = presence }
            noteHerdrReadiness(readiness, watched: current, on: activeServer)
        }
        let bound = Set(current.map(\.id))
        let remainingBots = Set(bots.filter { ($0.backend == .herdr && !$0.isReadOnlyArchive) || SampleWorkspace.isCoordinator($0) }.map(\.id))
        let expected = Set(targets.map { $0.0 })
        func keep(_ parent: HerdrHelperParent) -> Bool {
            remainingBots.contains(parent.botID) && (!bound.contains(parent.botID) || expected.contains(parent) || herdrStreamingParents.contains(parent))
        }
        archivedHelperRevisions = archivedHelperRevisions.filter { keep($0.key) }
        let found = herdrHelpers.filter { keep($0.key) }
        let reads = herdrHelperReads.filter { keep($0.key) }
        helperListingFailures = helperListingFailures.filter { keep($0.key) }
        let labels = helperGroupNames.filter { keep($0.key) && !bound.contains($0.key.botID) }.merging(groupNames) { _, new in new }
        if labels != helperGroupNames { helperGroupNames = labels }
        let roster: HerdrHelperRoster
        if let workspace {
            let known = Set(targets.compactMap { $0.1?.ref })
            let count = workspace.agents.filter { $0.isLive && $0.parent.map { !known.contains($0) } == true }.count
            roster = .available(unattributed: count, activity: ServerActivity(server: activeServer, sessions: workspace.agents))
        } else { roster = .unavailable }
        recordHerdrHelperRoster(roster, on: serverID, started: started)

        // A large workspace can have hundreds of old parents. Never hold live rows or
        // roster freshness behind those per-session requests.
        publishHelperResults(results, bound: bound, archiveTargets: archiveTargets, previousHelpers: previousHelpers,
                             previousReads: previousReads, found: found, reads: reads)
        loader?.update(on: activeServer, targets: archiveTargets, discard: discard)
        if let workspace, let client, !archiveTargets.isEmpty, loader?.task == nil {
            let server = activeServer
            let targets = archiveTargets
            let revisions = archivedHelperRevisions
            let load = { @MainActor [weak self, weak loader] (generation: UInt64?) in
                guard self != nil, !Task.isCancelled else { return }
                let saved = await Self.readArchivedHelpers(targets, previous: previousHelpers, revisions: revisions,
                                                           workspace: workspace, client: client)
                guard let self, !Task.isCancelled, loader?.generation == generation,
                      let latest = herdrServer(id: serverID), latest.matchesAfterAutoPopulate(server) else { return }
                let stillBound = Set(herdrBots(on: latest).filter { !$0.isReadOnlyArchive }.map(\.id))
                let valid = saved.filter { loader == nil || loader?.targets[$0.key] == targets[$0.key] }
                publishHelperResults(valid, bound: stillBound, archiveTargets: targets, previousHelpers: previousHelpers,
                                     previousReads: previousReads, found: herdrHelpers, reads: herdrHelperReads)
            }
            if let loader {
                loader.start(on: server) { await load($0) }
            } else {
                await load(nil)
            }
        }
        if let workspace, let client { await collectPromotedReplies(on: activeServer, workspace: workspace, client: client) }
    }

    private func publishHelperResults(_ results: [HerdrHelperParent: HelperPollResult], bound: Set<UUID>,
                                      archiveTargets: [HerdrHelperParent: HerdrClient.ArchivedHelperParent],
                                      previousHelpers: [HerdrHelperParent: HerdrClient.Helpers],
                                      previousReads: [HerdrHelperParent: HerdrHelperRead],
                                      found: [HerdrHelperParent: HerdrClient.Helpers],
                                      reads: [HerdrHelperParent: HerdrHelperRead]) {
        var found = found, reads = reads
        // A stream may take ownership while a sibling listing request is in flight.
        for (parent, result) in results where bound.contains(parent.botID) && !streamOwnsHerdrHelpers(parent)
            && found[parent] == previousHelpers[parent] && reads[parent] == previousReads[parent] {
            switch result {
            case .success(let list):
                helperListingFailures[parent] = nil
                found[parent] = list
                archivedHelperRevisions[parent] = archiveTargets[parent]?.revision
                reads[parent] = .polled
            case .unavailable:
                helperListingFailures[parent, default: 0] += 1
                if helperListingFailures[parent, default: 0] >= Self.herdrHelperFailureLimit { found[parent] = nil }
                reads[parent] = .unavailable
            }
        }
        if let selected = openHerdrHelper, selected.archive == nil, let old = previousHelpers[selected.parent] {
            func containsSelection(_ list: HerdrClient.Helpers?) -> Bool {
                guard let list, list.core == old.core, list.parent == old.parent else { return false }
                if let native = selected.native {
                    return list.core == native.core && list.parent == native.owner
                        && list.nativeThreads.contains { $0.id == selected.helperID && $0.provider == native.thread.provider }
                }
                return list.sidebarSessions.contains { $0.id == selected.helperID }
            }
            if !containsSelection(found[selected.parent]), let replacement = found.first(where: { key, list in
                key.botID == selected.botID && key.groupRuntime == selected.groupRuntime && key.archive != nil && containsSelection(list)
            }) {
                var moved = selected
                moved.archive = replacement.key.archive
                openHerdrHelper = moved
            }
        }
        if found != herdrHelpers { herdrHelpers = found }
        if reads != herdrHelperReads { herdrHelperReads = reads }
    }

    private func recordHerdrHelperRoster(_ roster: HerdrHelperRoster, on serverID: String, started: ContinuousClock.Instant) {
        guard helperRosterObserved[serverID].map({ $0 <= started }) ?? true else { return }
        helperRosterObserved[serverID] = started
        // A delayed reply cannot renew an observation from before the stall.
        let next: HerdrHelperRoster?
        if case .available = roster, ContinuousClock.now - started >= Self.helperRosterLifetime { next = nil }
        else { next = roster }
        if helperRosters[serverID] != next { helperRosters[serverID] = next }
    }

    /// Share a few concurrent reads over the existing connection when a Mac first discovers old sessions.
    private static func readArchivedHelpers(_ targets: [HerdrHelperParent: HerdrClient.ArchivedHelperParent],
                                            previous: [HerdrHelperParent: HerdrClient.Helpers],
                                            revisions: [HerdrHelperParent: Int64],
                                            workspace: HerdrClient.Workspace, client: HerdrClient) async -> [HerdrHelperParent: HelperPollResult] {
        let liveParents = Set(workspace.agents.filter(\.isLive).compactMap(\.parent))
        // Leave connection slots for the next roster and live listings on HTTP/1.1 tunnels.
        let concurrency = max(1, min(6, client.session.configuration.httpMaximumConnectionsPerHost - 2))
        return await withTaskGroup(of: (HerdrHelperParent, HelperPollResult).self) { group in
            var results: [HerdrHelperParent: HelperPollResult] = [:]
            var pending = 0
            for (parent, archive) in targets {
                if Task.isCancelled { break }
                let hasLiveChildren = archive.core == workspace.core && liveParents.contains(archive.session)
                if !hasLiveChildren, revisions[parent] == archive.revision {
                    if let cached = previous[parent] {
                        if !cached.helpers.contains(where: \.isLive) && !cached.nativeThreads.contains(where: \.isWorking) {
                            results[parent] = .success(cached)
                            continue
                        }
                    } else {
                        results[parent] = .success(nil)
                        continue
                    }
                }
                if pending == concurrency, let (key, result) = await group.next() {
                    results[key] = result
                    pending -= 1
                }
                group.addTask {
                    guard let list = try? await client.helpers(of: archive.session, core: archive.core),
                          list.parent == archive.session, list.core == archive.core else { return (parent, .unavailable) }
                    return (parent, .success(list.hasSidebarSessions ? list : nil))
                }
                pending += 1
            }
            for await (key, result) in group { results[key] = result }
            return results
        }
    }

    /// How long a turn's stream holds a bot's helper list after it last said anything about it (`herdrLive`). A
    /// stream whose end never reached the store (a hung turn, a dropped last note) would otherwise hold it for good,
    /// and the sidebar showed helpers "Working" hours after they answered.
    static let streamedHelpersLifetime: TimeInterval = 60

    private func streamOwnsHerdrHelpers(_ parent: HerdrHelperParent) -> Bool {
        guard herdrStreamingParents.contains(parent), herdrHelperReads[parent] == .streamed else { return false }
        guard let at = herdrStreamedHelpersAt[parent] else { return true }
        return now().timeIntervalSince(at) < Self.streamedHelpersLifetime
    }

    /// What a running turn on the event stream says beside its reply: whether the stream is delivering, and the
    /// agent's helpers whenever they change. Helpers the stream no longer lists leave the screen like polled ones.
    func herdrLive(_ note: HerdrClient.LiveNote, botID: UUID, groupRuntime: String? = nil, server: String? = nil) {
        let parent = HerdrHelperParent(botID: botID, groupRuntime: groupRuntime)
        switch note {
        case .following(let on):
            if on {
                herdrStreamingParents.insert(parent); herdrStreamedHelpersAt[parent] = now()
                herdrStreamServers[parent] = server
            } else {
                // A stream's end releases only the hold its own server took (a bot that moved may stream on the new one).
                if let server, let holder = herdrStreamServers[parent], holder != server { return }
                herdrStreamingParents.remove(parent); herdrStreamedHelpersAt[parent] = nil; herdrStreamServers[parent] = nil
            }
        case .helpers(let list):
            herdrStreamedHelpersAt[parent] = now()
            guard let list else {
                // No listing was available. Retain the rows and let polling retry this parent.
                if herdrHelperReads[parent] != .unavailable { herdrHelperReads[parent] = .unavailable }
                return
            }
            helperListingFailures[parent] = nil
            let shown = list.hasSidebarSessions ? list : nil
            if herdrHelpers[parent] != shown { herdrHelpers[parent] = shown }
            if herdrHelperReads[parent] != .streamed { herdrHelperReads[parent] = .streamed }
        case .plan(let plan, let over):
            // A group shows no list, as before.
            if groupRuntime == nil { showLivePlan(plan, over: over, botID: botID) }
        }
    }

    // MARK: Looking into one

    func isOpen(_ helper: HerdrClient.Helper, of bot: Bot) -> Bool {
        openHerdrHelper == HerdrHelperSelection(botID: bot.id, helperID: helper.id) && selectedBot?.id == bot.id && selectedGroup == nil
    }

    /// Shows the helper's read-only view in place of its bot's chat; opening the bot (or any chat) shows the chat again.
    func open(_ helper: HerdrClient.Helper, of bot: Bot, groupRuntime: String? = nil) {
        open(bot, helper: HerdrHelperSelection(botID: bot.id, helperID: helper.id, groupRuntime: groupRuntime))
    }

    func openHelperParent(_ selection: HerdrHelperSelection, of bot: Bot) -> Bool {
        guard selection.botID == bot.id else { return false }
        if selection.groupRuntime != nil {
            guard let group = groupOwningHelper(selection, of: bot)
            else { return false }
            openAndFocusComposer(.group(group))
        } else {
            openAndFocusComposer(.bot(bot))
        }
        return true
    }

    func stopHelper(_ helper: HerdrClient.Helper, selection: HerdrHelperSelection, of bot: Bot) async throws {
        let server = herdrServer(for: bot)
        guard selection.botID == bot.id, selection.helperID == helper.id,
              let snapshot = herdrHelpers[selection.parent] else {
            throw BackendError.unavailable("This helper is no longer available.")
        }
        let client = try herdrClient(for: server)
        let current = try await client.helpers(of: snapshot.parent)
        guard current.core == snapshot.core, current.parent == snapshot.parent,
              herdrServer(for: bot) == server,
              current.helpers.contains(where: { $0.ref == helper.ref && $0.isLive }) else {
            throw BackendError.unavailable("The helper is no longer running in this session.")
        }
        try await client.end(helper.ref)
    }

    /// The helper's own session as events (`HerdrEvents.swift`): its tasks, replies, tool calls and the reply it is writing.
    func herdrHelperEvents(_ helper: HerdrClient.AgentRef, of bot: Bot) throws -> AsyncThrowingStream<HerdrEvent, Error> {
        try herdrClient(for: herdrServer(for: bot)).events(of: helper)
    }

    /// The helper's terminal as text, which the event stream does not carry; nil when Core has none any more.
    func herdrHelperScreen(_ helper: HerdrClient.AgentRef, of bot: Bot) async -> String? {
        guard let client = try? herdrClient(for: herdrServer(for: bot)) else { return nil }
        return try? await client.screen(of: helper)
    }

    /// The helper's saved task and replies, its tool calls and its terminal, read from its bot's server.
    func herdrHelperLog(_ helper: HerdrClient.AgentRef, core: String, of bot: Bot, includeScreen: Bool = true) async throws -> HerdrClient.HelperLog {
        try await herdrClient(for: herdrServer(for: bot)).helperLog(core: core, helper: helper, includeScreen: includeScreen)
    }
}
