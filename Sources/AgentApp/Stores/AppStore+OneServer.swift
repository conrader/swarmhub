import Foundation

/// Servers that one server (0.8.154) took out of use: their records and which server each bot was bound to before.
/// Kept for two versions (until 0.8.156) so nothing is lost; their access tokens stay in the Keychain under their
/// own accounts (`HerdrServer.keyAccount`). Nothing reads them to reach a server.
struct HerdrRetiredServers: Codable, Equatable, Sendable {
    var servers: [HerdrServer] = []
    /// Bot id (lowercased) to the server id it was bound to when its server was retired.
    var bindings: [String: String] = [:]
    /// Retired server id, then bot id (lowercased), to the projects the bot was granted there; a new machine has
    /// projects of its own.
    var projects: [String: [String: [HerdrBotProject]]] = [:]
    /// Bot ids (lowercased) whose main-bot role was taken so that one main bot remains.
    var revokedMainBots: [String] = []
    var retiredIn = HerdrOneServer.version

    init() {}
    private enum CodingKeys: String, CodingKey { case servers, bindings, projects, revokedMainBots, retiredIn }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        servers = try c.decodeIfPresent([HerdrServer].self, forKey: .servers) ?? []
        bindings = try c.decodeIfPresent([String: String].self, forKey: .bindings) ?? [:]
        projects = try c.decodeIfPresent([String: [String: [HerdrBotProject]]].self, forKey: .projects) ?? [:]
        revokedMainBots = try c.decodeIfPresent([String].self, forKey: .revokedMainBots) ?? []
        retiredIn = try c.decodeIfPresent(String.self, forKey: .retiredIn) ?? HerdrOneServer.version
    }
}

/// Bots live on one machine, THE server (`AppStore.theHerdrServer`); from there they reach other machines over ssh
/// (project servers). The app keeps one server: a saved install that had several keeps the one holding the bots.
enum HerdrOneServer {
    static let version = "0.8.154"
    static let migratedKey = "herdrOneServer.migrated"
    static let retiredKey = "herdrRetiredServers"
    static let noticeShownKey = "herdrOneServer.localNoticeShown"
    /// `setUpThisMac` refuses: This Mac's own server is not THE server.
    static let notTheServerKind = "not_the_server"

    /// THE server of a saved list: the one remote server (`.ssh` or `.address`); of several, the one holding the most
    /// bots, a tie going to the one with the main bot and then to the earlier one; with no remote server, the same
    /// rule over This Mac's own, so a Mac-only install keeps working.
    static func pick(_ servers: [HerdrServer], bots: (HerdrServer) -> Int, hasMain: (HerdrServer) -> Bool) -> HerdrServer? {
        let remote = servers.filter { $0.kind != .local }
        let candidates = remote.isEmpty ? servers : remote
        guard candidates.count > 1 else { return candidates.first }
        var best = candidates[0], bestScore = (bots(best), hasMain(best))
        for server in candidates.dropFirst() {
            let score = (bots(server), hasMain(server))
            if score.0 > bestScore.0 || (score.0 == bestScore.0 && score.1 && !bestScore.1) { best = server; bestScore = score }
        }
        return best
    }

    static func noticeTitle(_ server: String) -> String {
        "\(AppConstants.name) now uses one server: \(server). This Mac's own \(AppConstants.name) server isn't used any more."
    }
    static let noticeRemove = "Remove it from this Mac", noticeLater = "Not now"
    static let noticeDetail = "Your bots and conversations stay. Removing it stops the service on this Mac and removes what setting it up installed."
}

extension AppStore {
    /// THE server: where every bot runs. `herdrServers` holds only it once the one-server migration ran; while a list
    /// of several remains (the migration has not run or could not finish yet) it is the one the migration will keep.
    var theHerdrServer: HerdrServer {
        let servers = herdrServers
        guard servers.count > 1 else { return servers[0] }
        return HerdrOneServer.pick(servers, bots: { self.liveHerdrBotCount(on: $0, in: servers) },
                                   hasMain: { server in self.bots.contains { $0.canManageBots && $0.backend == .herdr && !$0.isReadOnlyArchive && !$0.isDemo && self.herdrServer(for: $0, in: servers).id == server.id } }) ?? servers[0]
    }

    private func liveHerdrBotCount(on server: HerdrServer, in servers: [HerdrServer]) -> Int {
        bots.filter { $0.backend == .herdr && !$0.isDemo && !$0.isReadOnlyArchive && herdrServer(for: $0, in: servers).id == server.id }.count
    }

    /// Whether `server` was found to reach the machine `current` is (`confirmSameMachine`). Reads only what was
    /// found: saving never waits for ssh.
    func reachesSameMachine(_ server: HerdrServer, as current: HerdrServer) -> Bool {
        if server.kind == current.kind, server.address == current.address, server.sshHost == current.sshHost, server.sshUser == current.sshUser { return true }
        return herdrSameMachine[Self.placeKey(server)] == current.id
    }

    /// Finds out, off the main thread and within `herdrMachineTimeout`, whether `server` reaches the machine `current`
    /// is, however it was typed (`HerdrMachineIdentity`), and remembers it for saving. A check that fails or takes too
    /// long counts as a different machine.
    @discardableResult func confirmSameMachine(_ server: HerdrServer, as current: HerdrServer) async -> Bool {
        if reachesSameMachine(server, as: current) { return true }
        let resolve: @Sendable (HerdrServer) -> HerdrMachineIdentity? = herdrMachineIdentity ?? { HerdrMachineIdentity.resolve($0) }
        guard let found = await HerdrMachineIdentity.resolve([server, current], with: resolve, timeout: herdrMachineTimeout),
              let one = found[0], let other = found[1], one == other else { return false }
        herdrSameMachine[Self.placeKey(server)] = current.id
        return true
    }

    static func placeKey(_ server: HerdrServer) -> String { [server.kind.rawValue, server.address, server.sshHost, server.sshUser].joined(separator: "|") }

    var retiredHerdrServers: HerdrRetiredServers {
        let generation = lookupCaches.settingsGeneration
        if let cached = lookupCaches.retiredServersCache, cached.generation == generation {
            return cached.value
        }
        let value = defaults.data(forKey: HerdrOneServer.retiredKey).flatMap { try? JSONDecoder().decode(HerdrRetiredServers.self, from: $0) } ?? HerdrRetiredServers()
        lookupCaches.retiredServersCache = (generation, value)
        lookupCaches.retiredServersBuilds += 1
        return value
    }

    /// Adds servers to the retired record (and the bindings their bots had), closes what the app had open to them,
    /// and deletes nothing: the records and their Keychain tokens stay.
    func retireHerdrServers(_ servers: [HerdrServer], bindings: [String: String], projects: [String: [String: [HerdrBotProject]]] = [:], revoked: [Bot] = []) {
        guard !servers.isEmpty else { return }
        var retired = retiredHerdrServers
        for (server, granted) in projects { retired.projects[server, default: [:]].merge(granted) { _, new in new } }
        for bot in revoked where !retired.revokedMainBots.contains(bot.id.uuidString.lowercased()) { retired.revokedMainBots.append(bot.id.uuidString.lowercased()) }
        for server in servers {
            retired.servers.removeAll { $0.id == server.id }
            retired.servers.append(server)
            sshLoginRequests[server.id] = nil
            herdrTunnels.release(server.id)
        }
        retired.bindings.merge(bindings) { _, new in new }
        retired.retiredIn = HerdrOneServer.version
        let encoder = JSONEncoder(); encoder.outputFormatting = [.sortedKeys]
        defaults.set(try? encoder.encode(retired), forKey: HerdrOneServer.retiredKey)
    }

    /// The bindings of the bots whose server is one of `servers`, as `HerdrRetiredServers.bindings` keeps them.
    private func savedBindings(of bots: [Bot]) -> [String: String] {
        var bindings: [String: String] = [:]
        for bot in bots { if let id = defaults.string(forKey: HerdrServer.botKey(bot.id)) { bindings[bot.id.uuidString.lowercased()] = id } }
        return bindings
    }

    /// The projects each of `bots` has, by the server it had them on, as `HerdrRetiredServers.projects` keeps them.
    private func savedProjects(of bots: [Bot], in servers: [HerdrServer]) -> [String: [String: [HerdrBotProject]]] {
        var projects: [String: [String: [HerdrBotProject]]] = [:]
        for bot in bots {
            let granted = herdrProjects(for: bot)
            if !granted.isEmpty { projects[herdrServer(for: bot, in: servers).id, default: [:]][bot.id.uuidString.lowercased()] = granted }
        }
        return projects
    }

    /// Moves every Herdr bot that is not on `server` to it: like removing a server, its projects (chosen on the other
    /// server, and kept in the retired record) and what the app knew of its agent there go.
    private func rebindHerdrBots(to server: HerdrServer, from servers: [HerdrServer]) -> [Bot] {
        let moving = bots.filter { $0.backend == .herdr && !($0.isDemo && $0.sampleRole != nil) && herdrServer(for: $0, in: servers).id != server.id }
        for bot in moving {
            setHerdrProjects([], for: bot)
            forgetHerdrAgentState(for: bot)
        }
        for bot in bots where bot.backend == .herdr && defaults.string(forKey: HerdrServer.botKey(bot.id)).map({ $0 != server.id }) == true {
            defaults.set(server.id, forKey: HerdrServer.botKey(bot.id))
        }
        return moving
    }

    /// Only the first of `flags` keeps its main-bot role (`removeHerdrServer`'s rule). Returns the bots whose role was
    /// taken, or nil when saving failed and nothing changed.
    private func keepOneMainBot(_ flags: [Bot]) -> [Bot]? {
        let revoked = Array(flags.dropFirst())
        guard !revoked.isEmpty else { return [] }
        for bot in revoked { bot.canManageBots = false }
        saveNow()
        if persistenceEnabled && turns.saveFailing {
            for bot in revoked { bot.canManageBots = true }
            return nil
        }
        return revoked
    }

    /// Once, at launch: a saved list of several servers becomes THE server alone (`HerdrOneServer.pick`). Every bot
    /// bound elsewhere is re-bound to it, one main bot remains, and the others are retired, not deleted. When saving
    /// the main-bot change fails nothing changes and the next launch tries again; `theHerdrServer` is already right.
    func migrateToOneServer() {
        guard !defaults.bool(forKey: HerdrOneServer.migratedKey) else { return }
        let servers = herdrServers
        let the = theHerdrServer
        let retired = servers.filter { $0.id != the.id }
        if !retired.isEmpty {
            // THE server's main bot has first claim, then the others in list order.
            let flags = Array(flaggedHerdrBots(on: the)) + retired.flatMap { Array(flaggedHerdrBots(on: $0)) }
            guard let revoked = keepOneMainBot(flags) else { return }
            let moving = bots.filter { herdrServer(for: $0, in: servers).id != the.id }
            let bindings = savedBindings(of: moving), projects = savedProjects(of: moving, in: servers)
            _ = rebindHerdrBots(to: the, from: servers)
            retireHerdrServers(retired, bindings: bindings, projects: projects, revoked: revoked)
            saveHerdrServers([the])
        } else {
            _ = rebindHerdrBots(to: the, from: servers)
        }
        defaults.set(true, forKey: HerdrOneServer.migratedKey)
    }

    /// `saveHerdrServer` for a server that is not THE server: it takes THE server's place (Settings' Change server, the
    /// setup window, the Grok import), so there is never a second one. The bots go with it; the old one is retired.
    /// A different machine only: the same machine typed another way keeps THE server's id (`saveHerdrServer`).
    /// Each bot's projects and the bindings are kept in the retired record; the old server's other values stay
    /// under its id, untouched.
    func replaceTheHerdrServer(with server: HerdrServer) {
        let servers = herdrServers
        if herdrConfigured {
            // A list an older build left with several servers: their bots meet on one, with one main bot.
            var revoked: [Bot] = []
            if servers.count > 1 {
                guard let taken = keepOneMainBot(servers.flatMap { Array(flaggedHerdrBots(on: $0)) }) else { return }
                revoked = taken
            }
            let moving = bots.filter { $0.backend == .herdr }
            retireHerdrServers(servers, bindings: savedBindings(of: moving), projects: savedProjects(of: moving, in: servers), revoked: revoked)
        }
        for bot in bots where bot.backend == .herdr && !(bot.isDemo && bot.sampleRole != nil) {
            setHerdrProjects([], for: bot)
            forgetHerdrAgentState(for: bot)
            defaults.set(server.id, forKey: HerdrServer.botKey(bot.id))
        }
        for old in servers { herdrProjectModels[old.id] = nil }
        saveHerdrServers([server])
    }

    // MARK: This Mac's own server

    /// The one-time notice's server name: This Mac's own server was retired and THE server is elsewhere. nil once it
    /// was answered, and never for an install whose server is This Mac.
    var oneServerLocalNotice: String? {
        guard !defaults.bool(forKey: HerdrOneServer.noticeShownKey), theHerdrServer.kind != .local,
              retiredHerdrServers.servers.contains(where: { $0.kind == .local }) else { return nil }
        return theHerdrServer.name
    }

    func dismissOneServerLocalNotice() { defaults.set(true, forKey: HerdrOneServer.noticeShownKey); objectWillChange.send() }

    /// This Mac's own server is set up, repaired or updated only while it is THE server.
    var thisMacIsTheServer: Bool { theHerdrServer.kind == .local }
}
