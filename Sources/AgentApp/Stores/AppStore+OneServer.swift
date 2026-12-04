import Foundation

/// Servers that one server (0.8.154) took out of use: their records and which server each bot was bound to before.
/// Kept for two versions (until 0.8.156) so nothing is lost; their access tokens stay in the Keychain under their
/// own accounts (`HerdrServer.keyAccount`). Nothing reads them to reach a server.
struct HerdrRetiredServers: Codable, Equatable, Sendable {
    var servers: [HerdrServer] = []
    /// Bot id (lowercased) to the server id it was bound to when its server was retired.
    var bindings: [String: String] = [:]
    var retiredIn = HerdrOneServer.version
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
    /// THE server: where every bot runs. `herdrServers` holds only it once the one-server migration ran.
    var theHerdrServer: HerdrServer { herdrServers[0] }

    var retiredHerdrServers: HerdrRetiredServers {
        defaults.data(forKey: HerdrOneServer.retiredKey).flatMap { try? JSONDecoder().decode(HerdrRetiredServers.self, from: $0) } ?? HerdrRetiredServers()
    }

    /// Adds servers to the retired record (and the bindings their bots had), closes what the app had open to them,
    /// and deletes nothing: the records and their Keychain tokens stay.
    func retireHerdrServers(_ servers: [HerdrServer], bindings: [String: String]) {
        guard !servers.isEmpty else { return }
        var retired = retiredHerdrServers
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

    /// Moves every Herdr bot that is not on `server` to it: like removing a server, its projects (chosen on the other
    /// server) and what the app knew of its agent there go.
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

    /// Only the first of `flags` keeps its main-bot role (`removeHerdrServer`'s rule). False when saving failed and
    /// nothing changed.
    private func keepOneMainBot(_ flags: [Bot]) -> Bool {
        let revoked = flags.dropFirst()
        guard !revoked.isEmpty else { return true }
        for bot in revoked { bot.canManageBots = false }
        save()
        if persistenceEnabled && turns.saveFailing {
            for bot in revoked { bot.canManageBots = true }
            return false
        }
        return true
    }

    /// Once, at launch: a saved list of several servers becomes THE server alone (`HerdrOneServer.pick`). Every bot
    /// bound elsewhere is re-bound to it, one main bot remains, and the others are retired, not deleted.
    func migrateToOneServer() {
        guard !defaults.bool(forKey: HerdrOneServer.migratedKey) else { return }
        let servers = herdrServers
        let counted = { (server: HerdrServer) in self.herdrBots(on: server).filter { !$0.isDemo && !$0.isReadOnlyArchive }.count }
        guard let the = HerdrOneServer.pick(servers, bots: counted, hasMain: { self.herdrMainBot(on: $0) != nil }) else { return }
        let retired = servers.filter { $0.id != the.id }
        if !retired.isEmpty {
            // THE server's main bot has first claim, then the others in list order.
            let flags = Array(flaggedHerdrBots(on: the)) + retired.flatMap { Array(flaggedHerdrBots(on: $0)) }
            guard keepOneMainBot(flags) else { return }
            let bindings = savedBindings(of: bots.filter { herdrServer(for: $0, in: servers).id != the.id })
            _ = rebindHerdrBots(to: the, from: servers)
            retireHerdrServers(retired, bindings: bindings)
            saveHerdrServers([the])
        } else {
            _ = rebindHerdrBots(to: the, from: servers)
        }
        defaults.set(true, forKey: HerdrOneServer.migratedKey)
    }

    /// `saveHerdrServer` for a server that is not THE server: it takes THE server's place (Settings' Change server, the
    /// setup window, the Grok import), so there is never a second one. The bots go with it; the old one is retired.
    func replaceTheHerdrServer(with server: HerdrServer) {
        let servers = herdrServers
        if herdrConfigured {
            // A list an older build left with several servers: their bots meet on one, with one main bot.
            if servers.count > 1, !keepOneMainBot(servers.flatMap { Array(flaggedHerdrBots(on: $0)) }) { return }
            let bindings = savedBindings(of: bots.filter { $0.backend == .herdr })
            retireHerdrServers(servers, bindings: bindings)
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
