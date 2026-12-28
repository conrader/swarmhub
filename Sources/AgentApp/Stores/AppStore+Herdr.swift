import Foundation

struct ServerKeyDraft {
    var text = ""
    var replacement: String? {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    @MainActor mutating func apply(to server: HerdrServer, store: AppStore) {
        guard let replacement else { return }
        store.setHerdrToken(replacement, for: server)
        text = ""
    }
}

struct HerdrReadingKey: Hashable, Sendable {
    let botID: UUID
    let serverID: String
    let template: String?
    let shared: String?
    let model: String
}

/// A bot the app offers for one agent program a server can start: its name, its template and its first model.
struct HerdrStarter: Equatable, Identifiable, Sendable {
    var id: String { template }
    let template: String; let name: String; let title: String; let model: String?
}

/// The Herdr servers (`HerdrServer`), which one each bot runs on, and the template and model each bot starts its
/// agent from. Everything here lives in `UserDefaults` and the Keychain, keyed by server or bot id.
extension AppStore {
    // MARK: Servers

    /// The saved servers; with none saved, the one this install has always had (`HerdrServerList.servers`).
    var herdrServers: [HerdrServer] {
        let generation = lookupCaches.settingsGeneration
        if let kept = lookupCaches.serverList, kept.generation == generation { return kept.servers }
        lookupCaches.serverListBuilds += 1
        let json = defaults.string(forKey: HerdrServer.listKey)
        let legacy = defaults.string(forKey: HerdrServerList.legacyAddressKey)
        let servers: [HerdrServer]
        if let cachedServerList, cachedServerList.json == json, cachedServerList.legacy == legacy { servers = cachedServerList.servers }
        else {
            servers = HerdrServerList.servers(json: json, legacyAddress: legacy)
            cachedServerList = (json, legacy, servers)
        }
        lookupCaches.serverList = (generation, servers)
        return servers
    }

    func saveHerdrServers(_ servers: [HerdrServer]) {
        legacyHelperParentServers.formIntersection(servers)
        herdrPolling.serverLoads = herdrPolling.serverLoads.filter { servers.contains($0.key) }
        defaults.set(HerdrServerList.json(servers), forKey: HerdrServer.listKey)
        lookupCaches.forgetServers()
        herdrPolling.quotas.serverRevision &+= 1
        objectWillChange.send()
    }

    /// A Herdr server was set up here (`FirstRun.herdrConfigured`).
    var herdrConfigured: Bool { FirstRun.herdrConfigured(defaults: defaults, keyStore: keyStore) }

    func herdrServer(id: String?) -> HerdrServer? { herdrServers.first { $0.id == id } }

    /// The server this bot's agent runs on: its own choice while that server exists, otherwise the first.
    func herdrServer(for bot: Bot) -> HerdrServer {
        herdrServer(for: bot, in: herdrServers)
    }

    func herdrServer(for bot: Bot, in servers: [HerdrServer]) -> HerdrServer {
        if bot.isDemo, bot.backend == .mock, bot.sampleRole != nil { return SampleWorkspace.server }
        // `herdrServers` is never empty.
        return HerdrServerList.server(bound: savedHerdrServerID(of: bot), in: servers) ?? servers[0]
    }

    /// The server id saved for this bot, read from the settings once per settings generation.
    private func savedHerdrServerID(of bot: Bot) -> String? {
        let generation = lookupCaches.settingsGeneration
        if lookupCaches.botServersGeneration != generation { lookupCaches.botServers = [:]; lookupCaches.botServersGeneration = generation }
        if let kept = lookupCaches.botServers[bot.id] { return kept }
        lookupCaches.botServerReads += 1
        let id = defaults.string(forKey: HerdrServer.botKey(bot.id))
        lookupCaches.botServers[bot.id] = .some(id)
        return id
    }

    func setHerdrServer(_ id: String, for bot: Bot) {
        let previous = herdrServer(for: bot)
        let next = herdrServer(id: id) ?? herdrServers[0]
        if previous.id != next.id { setHerdrProjects([], for: bot) }
        defaults.set(next.id, forKey: HerdrServer.botKey(bot.id))
        lookupCaches.forgetServers()
        if previous.id != next.id {
            forgetHerdrAgentState(for: bot)
            herdrPolling.quotas.serverRevision &+= 1
        }
        objectWillChange.send()
    }

    func herdrBots(on server: HerdrServer) -> [Bot] { bots.filter { $0.backend == .herdr && herdrServer(for: $0).id == server.id } }

    /// The server's access token: the saved one; for the first server also the one a development launch passes in the
    /// environment (it has no Keychain of its own); for this Mac's own bridge the file its start script wrote.
    func herdrToken(for server: HerdrServer) -> String {
        let saved = keyStore.key(for: server.keyAccount)
        if !saved.isEmpty { return saved }
        if server.id == HerdrServer.defaultID, let passed = ProcessInfo.processInfo.environment[HerdrBackend.tokenEnvironment], !passed.isEmpty { return passed }
        return server.kind == .local ? HerdrServerList.localToken(homes: [NSHomeDirectory(), HerdrTunnel.realHome]) : ""
    }

    func setHerdrToken(_ token: String, for server: HerdrServer) {
        let trimmed = token.trimmingCharacters(in: .whitespacesAndNewlines)
        let previous = keyStore.key(for: server.keyAccount)
        keyStore.setKey(trimmed, for: server.keyAccount)
        teamSynced[server.id] = nil
        herdrWorkspaceCaches[server.id] = nil
        if previous != trimmed {
            herdrTransportRouter.reset(server.id)
        }
    }

    func herdrWorkspaceCache(for server: HerdrServer, token: String) -> HerdrWorkspaceCache {
        let key = "\(server.kind.rawValue)|\(server.address)|\(server.sshHost)|\(server.sshUser)|\(server.port)|\(server.directAddress ?? "")|\(server.transportMode.rawValue)|\(token)"
        if let existing = herdrWorkspaceCaches[server.id], existing.key == key {
            return existing.cache
        }
        let created = HerdrWorkspaceCache()
        herdrWorkspaceCaches[server.id] = (key, created)
        return created
    }

    /// True while a server has an active SSH forward or direct HTTPS transport.
    func isHerdrServerConnected(_ serverID: String) -> Bool {
        herdrTunnels.isOpen(serverID) || herdrTransportRouter.isDirectHTTPS(serverID)
    }

    /// Auto-populates `directAddress` on an `.ssh` server when `/api/workspace` succeeds and no explicit
    /// direct HTTPS address is saved yet (`https://<remoteHosts[0]>` or `https://<sshHost>:8444` for `.ts.net`).
    /// Migrates in-memory presence/rosters cleanly without resetting the router or closing active tunnels.
    func autoPopulateDirectAddress(for serverID: String, remoteHosts: [String]?) {
        var servers = herdrServers
        guard let index = servers.firstIndex(where: { $0.id == serverID }),
              servers[index].kind == .ssh else { return }
        let old = servers[index]
        let existing = old.directAddress?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard existing.isEmpty,
              let derived = HerdrServer.derivedDirectHTTPSURL(remoteHosts: remoteHosts, sshHost: old.sshHost)?.absoluteString else { return }
        var updated = old
        updated.directAddress = derived
        servers[index] = updated
        migrateServerSnapshot(from: old, to: updated)
        saveHerdrServers(servers)
    }

    /// Re-keys in-memory snapshots that embed a `HerdrServer` value after a non-disruptive metadata update
    /// (such as auto-populating `directAddress` or renaming a server), preventing stale `==` mismatches.
    func migrateServerSnapshot(from old: HerdrServer, to updated: HerdrServer) {
        guard old != updated else { return }
        if let load = herdrPolling.serverLoads.removeValue(forKey: old) { herdrPolling.serverLoads[updated] = load }
        if legacyHelperParentServers.remove(old) != nil { legacyHelperParentServers.insert(updated) }
        if let queueCore = botQueueCores.removeValue(forKey: old) { botQueueCores[updated] = queueCore }
        if botChoiceReplyServers.remove(old) != nil { botChoiceReplyServers.insert(updated) }
        if steerQueueServers.remove(old) != nil { steerQueueServers.insert(updated) }
        if let receipt = autonomyReceipts.removeValue(forKey: old) { autonomyReceipts[updated] = receipt }
        if changingAutonomy.remove(old) != nil { changingAutonomy.insert(updated) }
        if integrationStatusServer == old { integrationStatusServer = updated }
        var presence = herdrAgentPresence
        var presenceChanged = false
        for (botID, var entry) in presence where entry.server == old {
            entry.server = updated
            presence[botID] = entry
            presenceChanged = true
        }
        if presenceChanged { herdrAgentPresence = presence }
        var rosters = helperRosters
        var rostersChanged = false
        for (id, roster) in rosters {
            if case .available(let unattributed, var activity) = roster, activity?.server == old {
                activity?.server = updated
                rosters[id] = .available(unattributed: unattributed, activity: activity)
                rostersChanged = true
            }
        }
        if rostersChanged { helperRosters = rosters }
        var readings = herdrAgentReadings
        var readingsChanged = false
        for (botID, var reading) in readings where reading.catalogServer == old {
            reading.catalogServer = updated
            readings[botID] = reading
            readingsChanged = true
        }
        if readingsChanged { herdrAgentReadings = readings }
        if var open = openHerdrHelper, open.native?.server == old {
            open.native?.server = updated
            openHerdrHelper = open
        }
    }

    /// Forces an on-demand SSH loopback tunnel client for flows that require a `127.0.0.1:<port>` callback
    /// (such as Google OAuth for Gmail, Drive, and Calendar).
    func herdrSSHTunnelClient(for server: HerdrServer, token typed: String? = nil) throws -> HerdrClient {
        guard server.kind == .ssh else { return try herdrClient(for: server, token: typed) }
        guard HerdrClient.validatedBaseURL(server.address) != nil else { throw HerdrClient.Failure.invalidURL }
        let token = typed.flatMap { $0.isEmpty ? nil : $0 } ?? herdrToken(for: server)
        if token.isEmpty { throw BackendError.unavailable(HerdrBackend.missingToken) }
        let tunnels = herdrTunnels
        let router = herdrTransportRouter
        let reserved = herdrReservedPorts
        router.holdSSHTunnel(for: server.id)
        let port = try tunnels.forwardPort(for: server, avoiding: reserved)
        guard let forwardedURL = URL(string: HerdrServer.loopback(port: port)) else { throw HerdrClient.Failure.invalidURL }
        var client = HerdrClient(baseURL: forwardedURL, token: token)
        client.forwardedHost = "127.0.0.1:\(server.port)"
        client.prepare = { try await tunnels.ensure(server, avoiding: reserved) }
        client.recoverTunnel = { try await tunnels.recover(server, avoiding: reserved, failedPort: $0) }
        client.tunnelAnswered = { tunnels.answered(server, on: $0) }
        client.isTransportConnected = { tunnels.isConnected(server.id) }
        if typed == nil {
            client.readCache = herdrWorkspaceCache(for: server, token: token)
        }
        herdrClientSetup?(&client)
        return client
    }

    /// A client for one server. `token` is one typed but not saved yet (the setup window's Test). An `.ssh` server
    /// routes through `HerdrTransportRouter` (direct HTTPS when reachable, with automatic SSH tunnel fallback).
    func herdrClient(for server: HerdrServer, token typed: String? = nil) throws -> HerdrClient {
        guard let baseURL = HerdrClient.validatedBaseURL(server.address) else { throw HerdrClient.Failure.invalidURL }
        let token = typed.flatMap { $0.isEmpty ? nil : $0 } ?? herdrToken(for: server)
        if token.isEmpty { throw BackendError.unavailable(HerdrBackend.missingToken) }
        var client: HerdrClient
        if server.kind == .ssh {
            let tunnels = herdrTunnels
            let router = herdrTransportRouter
            let reserved = herdrReservedPorts
            if server.transportMode == .directHTTPS {
                guard let directURL = server.effectiveDirectURL else { throw HerdrClient.Failure.invalidURL }
                client = HerdrClient(baseURL: directURL, token: token)
            } else {
                let port = try tunnels.forwardPort(for: server, avoiding: reserved)
                guard let forwardedURL = URL(string: HerdrServer.loopback(port: port)) else { throw HerdrClient.Failure.invalidURL }
                if case .directHTTPS(let activeURL) = router.activeTransport(for: server.id) {
                    client = HerdrClient(baseURL: activeURL, token: token)
                } else {
                    client = HerdrClient(baseURL: forwardedURL, token: token)
                    client.forwardedHost = "127.0.0.1:\(server.port)"
                }
                client.prepare = { try await tunnels.ensure(server, avoiding: reserved) }
                client.recoverTunnel = { try await tunnels.recover(server, avoiding: reserved, failedPort: $0) }
                client.tunnelAnswered = { tunnels.answered(server, on: $0) }
            }
            client.prepareTransport = { try await router.resolve(for: server, token: token, avoiding: reserved) }
            client.transportFailed = { route, error in
                try await router.handleFailure(for: server, token: token, avoiding: reserved, failedRoute: route, error: error)
            }
            client.transportAnswered = { router.answered(for: server, route: $0) }
            client.isTransportConnected = { router.isConnected(server) { tunnels.isConnected(server.id) } }
            client.sshTunnelClient = { session in
                router.holdSSHTunnel(for: server.id)
                let port = try tunnels.forwardPort(for: server, avoiding: reserved)
                guard let forwardedURL = URL(string: HerdrServer.loopback(port: port)) else { throw HerdrClient.Failure.invalidURL }
                var tunnel = HerdrClient(baseURL: forwardedURL, token: token, session: session)
                tunnel.forwardedHost = "127.0.0.1:\(server.port)"
                tunnel.prepare = { try await tunnels.ensure(server, avoiding: reserved) }
                tunnel.recoverTunnel = { try await tunnels.recover(server, avoiding: reserved, failedPort: $0) }
                tunnel.tunnelAnswered = { tunnels.answered(server, on: $0) }
                tunnel.isTransportConnected = { tunnels.isConnected(server.id) }
                return tunnel
            }
        } else {
            client = HerdrClient(baseURL: baseURL, token: token)
        }
        let serverID = server.id
        let isSSH = server.kind == .ssh
        client.onWorkspaceLoaded = { [weak self] workspace in
            let remoteHosts = workspace.remoteHosts
            let workspaceRoot = workspace.workspaceRoot
            Task { @MainActor [weak self] in
                guard let self else { return }
                if let workspaceRoot, workspaceRoot.hasPrefix("/") {
                    self.herdrWorkspaceRoots[serverID] = workspaceRoot
                }
                if isSSH {
                    self.autoPopulateDirectAddress(for: serverID, remoteHosts: remoteHosts)
                }
            }
        }
        if typed == nil {
            client.readCache = herdrWorkspaceCache(for: server, token: token)
        }
        herdrClientSetup?(&client)
        return client
    }

    /// Ports an SSH forward must not take: the other servers' own, and This Mac's retired server's while its service
    /// is still installed (it keeps answering there until it is removed).
    var herdrReservedPorts: Set<Int> { herdrReservedPorts(localServicePlaced: localService.isPlaced) }

    func herdrReservedPorts(localServicePlaced: Bool) -> Set<Int> {
        var ports = Set(herdrServers.filter { $0.kind != .ssh }.map(\.port))
        let retiredLocal = retiredHerdrServers.servers.filter { $0.kind == .local }
        if !retiredLocal.isEmpty, localServicePlaced { ports.formUnion(retiredLocal.map(\.port)) }
        return ports
    }

    /// An idle bot on another server must never interrupt the current conversation to request a password.
    var chatSSHLoginRequests: [HerdrServer] {
        guard !sshLoginRequests.isEmpty else { return [] }
        let participants = selectedGroup.map { members(of: $0) } ?? [selectedBot].compactMap { $0 }
        let servers = herdrServers
        let visible = Set(participants.filter { $0.backend == .herdr && !$0.isReadOnlyArchive && !$0.isDemo }
            .map { herdrServer(for: $0, in: servers).id })
        return servers.filter { visible.contains($0.id) && sshLoginRequests[$0.id] == $0 }
    }

    /// The first server's client, for callers that have no bot at hand.
    func herdrClient() throws -> HerdrClient { try herdrClient(for: theHerdrServer) }

    /// Saves THE server, or a change to it, and its token when one was typed. A server with another id takes THE
    /// server's place (`replaceTheHerdrServer`): the app keeps one server. The first server an install sets up has
    /// the id `default` (`newHerdrServerID`), so it takes the place of the stand-in.
    func saveHerdrServer(_ server: HerdrServer, token: String?) {
        var servers = herdrServers
        var server = server, sameMachine = false
        // A check is for one save: an edit afterwards must not reuse an old "same machine" answer.
        defer { herdrSameMachine = [:] }
        if !servers.contains(where: { $0.id == server.id }), herdrConfigured, reachesSameMachine(server, as: theHerdrServer) {
            // The same machine typed another way (an ssh alias, user@address): it stays THE server, with its id,
            // projects, team and everything else kept under that id.
            server.id = theHerdrServer.id; sameMachine = true
        }
        guard servers.contains(where: { $0.id == server.id }) else {
            if let token, !token.isEmpty { setHerdrToken(token, for: server) }
            replaceTheHerdrServer(with: server)
            if launchWorkEnabled { personSettings(for: server).refresh() }
            return
        }
        if let index = servers.firstIndex(where: { $0.id == server.id }) {
            let old = servers[index]
            let moved = old.kind != server.kind || old.address != server.address || old.sshHost != server.sshHost || old.sshUser != server.sshUser
            if moved, !sameMachine, !reachesSameMachine(server, as: old) {
                for bot in herdrBots(on: old) {
                    setHerdrProjects([], for: bot)
                    forgetHerdrAgentState(for: bot)
                }
            }
            let connectionChanged = old.kind != server.kind || old.address != server.address
                || old.sshHost != server.sshHost || old.sshUser != server.sshUser
                || old.sshKeyPath != server.sshKeyPath
                || old.directAddress != server.directAddress
                || old.transportMode != server.transportMode
            if connectionChanged {
                sshLoginRequests[server.id] = nil
                herdrWorkspaceCaches[server.id] = nil
                herdrWorkspaceRoots[server.id] = nil
                herdrTransportRouter.reset(server.id)
                herdrTunnels.close(server.id)
            } else if old != server {
                migrateServerSnapshot(from: old, to: server)
            }
            if old.sshHost != server.sshHost || old.sshUser != server.sshUser { herdrTunnels.forgetPassword(for: old) }
            servers[index] = server
        }
        if let token, !token.isEmpty { setHerdrToken(token, for: server) }
        saveHerdrServers(servers)
        if launchWorkEnabled {
            personSettings(for: server).refresh()
            reconcileHerdrHelpers()
        }
    }

    // phase 2: remove — one server: Settings no longer removes a server (its rule for main bots is reused by the migration).
    /// Forgets a server, its token and its forward. Its bots stay and move to the first server left. The last server
    /// cannot be removed.
    func removeHerdrServer(_ server: HerdrServer) {
        let servers = herdrServers
        let remaining = servers.filter { $0.id != server.id }
        guard remaining.count < servers.count, let fallback = remaining.first else { return }
        let moving = herdrBots(on: server)
        // Resolve both roles before changing any bindings. The surviving server has first claim.
        let flags = Array(flaggedHerdrBots(on: fallback)) + Array(flaggedHerdrBots(on: server))
        let revoked = flags.dropFirst()
        if !revoked.isEmpty {
            for bot in revoked { bot.canManageBots = false }
            saveNow()
            if persistenceEnabled && turns.saveFailing {
                for bot in revoked { bot.canManageBots = true }
                return
            }
        }
        for bot in moving {
            setHerdrProjects([], for: bot)
            defaults.removeObject(forKey: HerdrServer.botKey(bot.id))
            forgetHerdrAgentState(for: bot)
        }
        herdrTunnels.forgetPassword(for: server)
        sshLoginRequests[server.id] = nil
        herdrWorkspaceCaches[server.id] = nil
        herdrTransportRouter.reset(server.id)
        herdrTunnels.release(server.id)
        keyStore.setKey("", for: server.keyAccount)
        // Its bots move to another server, which has its own projects: the ones chosen on this server do not go with them.
        herdrProjectModels[server.id] = nil
        saveHerdrServers(remaining)
    }

    /// The id a new server from the setup window or Settings is saved under: `default` while this install has none of
    /// its own yet (so the first server keeps the one Keychain account older builds used), otherwise a new one.
    func newHerdrServerID() -> String { herdrConfigured ? HerdrServerList.newID() : HerdrServer.defaultID }

    /// Test for one server: the forward opens (SSH), the bridge answers, Core is up, and what it can start.
    /// A server over SSH with no token yet reads it from the server's own file first; `found` returns it for saving.
    func testHerdrServer(_ server: HerdrServer, token typed: String? = nil) async throws -> (line: String, token: String?) {
        var found: String?
        if server.kind == .ssh, (typed ?? "").isEmpty, herdrToken(for: server).isEmpty {
            found = try await herdrTunnels.readToken(on: server)
        }
        let client = try herdrClient(for: server, token: found ?? typed)
        let line = try await HerdrBackend(client: client, botName: "", botID: UUID(), template: nil).testConnection()
        return (line, found)
    }

    // MARK: A bot's agent

    /// The bot's own template, else the one chosen for new bots; nil lets the bridge's first usable template run.
    func herdrTemplate(for bot: Bot) -> String? {
        let own = defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id)) ?? ""
        let shared = defaults.string(forKey: HerdrBackend.templateKey) ?? ""
        return own.isEmpty ? (shared.isEmpty ? nil : shared) : own
    }

    func setHerdrTemplate(_ template: String, for bot: Bot) {
        if (defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id)) ?? "") != template { markModelSwitch(bot) }
        if template.isEmpty { defaults.removeObject(forKey: HerdrBackend.botTemplateKey(bot.id)) } else { defaults.set(template, forKey: HerdrBackend.botTemplateKey(bot.id)) }
    }

    /// The model this bot's next agent starts on; empty for the agent program's own default.
    func herdrModel(for bot: Bot) -> String { defaults.string(forKey: HerdrBackend.botModelKey(bot.id)) ?? "" }

    func setHerdrModel(_ model: String, for bot: Bot) {
        if herdrModel(for: bot) != model { markModelSwitch(bot) }
        if model.isEmpty { defaults.removeObject(forKey: HerdrBackend.botModelKey(bot.id)) } else { defaults.set(model, forKey: HerdrBackend.botModelKey(bot.id)) }
    }

    /// The bot's instructions go out as `outboundPersona` (a bot imported from Grok has its secrets blanked).
    func herdrBackend(for bot: Bot) throws -> HerdrBackend {
        let liveServer = herdrServer(for: bot)
        var client = try herdrClient(for: liveServer)
        client.expectsToolReview = bot.requiresToolReview == true
        client.expectedReviewedRole = bot.reviewedRole
        client.expectsDocumentReview = bot.documentReadOnly
        client.expectedSessionCapCents = bot.sessionCapCents
        var backend = HerdrBackend(client: client, botName: bot.name, botID: bot.id, agentName: bot.herdrAgentName, template: herdrTemplate(for: bot), model: herdrModel(for: bot), instructions: bot.outboundPersona)
        if launchWorkEnabled {
            let server = herdrServer(for: bot), id = bot.id
            backend.coordinate = { [weak self] in
                do { return try await self?.ensureTeam(server) ?? false }
                catch let failure as HerdrClient.Failure where failure == .unauthorized || failure == .refusedHost {
                    throw failure
                }
                catch {
                    if await self?.teamPreviouslyRegistered(id, on: server) == true { return true }
                    throw error
                }
            }
        }
        backend.confirmation = modelConfirmation(bot)
        backend.serverID = herdrServer(for: bot).id
        // A bot imported from Grok Bot: its agent reads the imported conversation before a message, once per agent session.
        // And a bot whose program or model was changed: its fresh agent reads the bot's chat so far (`AppStore+HerdrCarryOver.swift`).
        backend.handoff = grokHandoffSource(for: bot) ?? herdrCarrySource(for: bot)
        if launchWorkEnabled && !bot.isDemo && !bot.isReadOnlyArchive {
            let server = herdrServer(for: bot), template = herdrTemplate(for: bot), model = herdrModel(for: bot)
            let botID = bot.id
            backend.onDirectDelivery = { [weak self] turn in
                Task { @MainActor in
                    guard let self, let bot = self.bots.first(where: { $0.id == botID }), self.herdrServer(for: bot).matchesAfterAutoPopulate(server) else { return }
                    let session = HerdrClient.AgentRef(address: turn.address, createdMs: turn.createdMs)
                    let last = self.herdrAgentReadings[bot.id]
                    guard last?.core != turn.core || last?.session != session else { return }
                    self.herdrReadingUpdated[bot.id] = .now
                    self.herdrAgentReadings[bot.id] = nil
                    await self.refreshHerdrAgentReading(for: bot)
                }
            }
            backend.onDirectModel = { [weak self] turn, modelID in
                Task { @MainActor in
                    guard let self, let bot = self.bots.first(where: { $0.id == botID }),
                          self.herdrServer(for: bot).matchesAfterAutoPopulate(server) else { return }
                    let reading = self.herdrAgentReadings[botID]
                    let session = HerdrClient.AgentRef(address: turn.address, createdMs: turn.createdMs)
                    if reading?.core == turn.core, reading?.session == session,
                       reading?.confirmed == true, case .model(let id, _) = reading?.running, id == modelID { return }
                    let observed = HerdrModelConfirmation(server: server.id, core: turn.core, address: turn.address,
                                                          created: turn.createdMs, id: modelID, label: modelID)
                    await self.refreshHerdrAgentReading(for: bot, observation: observed)
                }
            }
            backend.prepareDirect = { [weak self, weak bot] workspace, status in
                guard let self, let bot else { throw CancellationError() }
                return try await self.prepareDirectModel(bot: bot, server: server, template: template, model: model, in: workspace, status: status)
            }
        }
        backend.steers = herdrSteers(bot)
        if bot.documentReadOnly {
            backend.messageNote = HerdrBackend.documentReviewNote
        } else {
            if createsHerdrBots(bot) { backend.creationNote = herdrAsksFirst(bot) ? Self.herdrCreationNoteAsking : Self.herdrCreationNote }
            else if bot.backend == .herdr, !bot.isReadOnlyArchive { backend.askNote = HerdrBotAsk.note(main: herdrMainBot(on: herdrServer(for: bot))?.name) }
            if startsHerdrHelpers(bot) { backend.helperNote = HerdrHelperNote.text }
            if bot.backend == .herdr, !bot.isReadOnlyArchive { backend.messageNote = HerdrBotMessage.note; backend.roster = herdrRoster(for: bot) }
        }
        // Every bot reads "About you"; the main bot is also told how to propose an addition to it.
        if bot.backend == .herdr, !bot.isReadOnlyArchive { backend.aboutYou = HerdrAboutYou.note(aboutYou) }
        backend.serverSendsChoiceDefaults = serverAnswersChoiceDefaults(.bot(botID: bot.id))
        if createsHerdrBots(bot) { backend.aboutHow = HerdrAboutYou.how }
        // The main bot is told how to have the app change the bots' models; every other bot, who can.
        if createsHerdrBots(bot) {
            backend.modelBrief = HerdrModelRequest.brief
            backend.modelHow = HerdrModelRequest.how
            if supportsSleep(bot) { backend.sleepBrief = HerdrSleepRequest.brief }
        }
        else if bot.backend == .herdr, !bot.isReadOnlyArchive { backend.modelHow = HerdrModelRequest.elsewhere(main: herdrMainBot(on: herdrServer(for: bot))?.name) }
        // A turn on the event stream brings the agent's helpers with it (`herdrLive`).
        let botID = bot.id
        // A start ahead of time that is on its way: the message waits for it and then finds that agent.
        if let warming = herdrWarming[botID] { backend.starting = .init(program: herdrProgramName(for: bot), settled: { await warming.value }) }
        backend.onLive = { [weak self] note, groupRuntime in
            Task { @MainActor in
                guard let self else { return }
                // The end of a stream releases the hold its own server took, even after the bot moved server.
                if note == .following(false) { self.herdrLive(note, botID: botID, groupRuntime: groupRuntime, server: liveServer.id); return }
                guard let current = self.bots.first(where: { $0.id == botID }), self.herdrServer(for: current).matchesAfterAutoPopulate(liveServer) else { return }
                self.herdrLive(note, botID: botID, groupRuntime: groupRuntime, server: liveServer.id)
            }
        }
        // The projects on other servers it may use; a running agent that has an older list gets this one with the next message.
        let projects = herdrProjects(for: bot)
        backend.projects = projects; backend.projectsChanged = herdrProjectsChanged(bot)
        backend.onProjectsSynced = { [weak self] in
            Task { @MainActor in
                guard let self, let bot = self.bots.first(where: { $0.id == botID }), self.herdrProjects(for: bot) == projects else { return }
                self.defaults.removeObject(forKey: Self.herdrProjectsChangedKey(botID))
            }
        }
        return backend
    }

    /// Reads what the bot's agent runs on (agent program, model, and what the running agent was started on) and keeps
    /// it for the Details panel and the chat header. A server that cannot be read leaves the last reading in place.
    /// Coalesces concurrent in-flight requests per bot and reuses fresh snapshots (<3s) when `requireFresh` is false.
    @discardableResult func refreshHerdrAgentReading(for bot: Bot, requireFresh: Bool = false, observation: HerdrModelConfirmation? = nil) async -> HerdrAgentReading? {
        let server = herdrServer(for: bot)
        guard bot.backend == .herdr, !bot.isReadOnlyArchive, let client = try? herdrClient(for: server) else { return requireFresh ? nil : herdrAgentReadings[bot.id] }
        let template = defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id))
        let shared = defaults.string(forKey: HerdrBackend.templateKey)
        let model = herdrModel(for: bot)
        let presence = herdrAgentPresence[bot.id]
        let key = HerdrReadingKey(botID: bot.id, serverID: server.id, template: template, shared: shared, model: model)
        if !requireFresh && observation == nil {
            if let cached = herdrAgentReadings[bot.id],
               cached.catalogServer == server,
               herdrReadingConfigKeys[bot.id] == key,
               let updated = herdrReadingUpdated[bot.id],
               ContinuousClock.now - updated < herdrReadingCacheTTL,
               (presence == nil || presence?.server != server || presence?.session == cached.session) {
                return cached
            }
            if let inFlight = herdrReadingInFlight[key] {
                return await inFlight.value
            }
        }
        let botID = bot.id
        let agentName = bot.herdrAgentName
        let started = ContinuousClock.now
        let runTask = Task<HerdrAgentReading?, Never> { @MainActor [weak self] in
            var reading = try? await client.agentReading(agentName: agentName, ownTemplate: template,
                                                         sharedTemplate: shared, ownModel: model, requireFresh: requireFresh)
            guard let self,
                  let currentBot = self.bots.first(where: { $0.id == botID }) ?? (bot.id == botID ? bot : nil),
                  let currentServer = Optional(self.herdrServer(for: currentBot)),
                  currentServer.matchesAfterAutoPopulate(server), model == self.herdrModel(for: currentBot),
                  template == self.defaults.string(forKey: HerdrBackend.botTemplateKey(botID)),
                  shared == self.defaults.string(forKey: HerdrBackend.templateKey) else { return nil }
            if reading?.confirmed == false, let record = [observation, self.modelConfirmation(currentBot)].compactMap({ $0 }).first(where: {
                $0.matches(server: currentServer.id, core: reading?.core, agent: reading?.session)
            }) {
                reading?.running = .model(id: record.id, label: record.label)
                reading?.confirmed = true
            }
            reading?.catalogServer = currentServer
            if let reading {
                // A refresh that started later and finished first keeps its reading on screen. This one is still fresh
                // for a caller that asked for one: dropping it failed the message being sent.
                if let newer = self.herdrReadingUpdated[botID], newer > started {
                    return requireFresh ? reading : self.herdrAgentReadings[botID]
                }
                self.herdrReadingUpdated[botID] = started
                self.herdrReadingConfigKeys[botID] = key
                if self.herdrAgentReadings[botID] != reading { self.herdrAgentReadings[botID] = reading }
                if let presence, presence.session != reading.session, self.herdrAgentPresence[botID] == presence {
                    self.herdrAgentPresence[botID] = nil
                }
            }
            return requireFresh ? reading : self.herdrAgentReadings[botID]
        }
        if !requireFresh && observation == nil {
            herdrReadingInFlight[key] = runTask
        }
        let result = await runTask.value
        if !requireFresh && observation == nil, herdrReadingInFlight[key] == runTask {
            herdrReadingInFlight[key] = nil
        }
        return result
    }

    func modelConfirmation(_ bot: Bot) -> HerdrModelConfirmation? {
        defaults.data(forKey: "herdr.confirmed.\(bot.id)").flatMap { try? JSONDecoder().decode(HerdrModelConfirmation.self, from: $0) }
    }

    func rememberModel(_ record: HerdrModelConfirmation, for bot: Bot) {
        defaults.set(try? JSONEncoder().encode(record), forKey: "herdr.confirmed.\(bot.id)")
    }

    /// The retired preference is ignored. Each accepted turn advertises its own steering capability.
    func herdrSteers(_ bot: Bot) -> Bool { true }

    /// Ends the bot's running agent, so its next message starts a fresh one on the chosen runtime and model.
    /// Returns whether an agent was running. The chat stays; the agent's own memory of it does not.
    func restartHerdrAgent(for bot: Bot) async throws -> Bool {
        // A start ahead of time that is on its way is let through first, so the agent it starts is the one ended.
        await herdrWarming[bot.id]?.value
        let backend = try herdrBackend(for: bot)
        let workspace = try await backend.client.workspace(useCache: false)
        let agent = backend.client.liveAgent(named: backend.agentName, in: workspace)
        guard let agent else { return false }
        guard workspace.supportsRelaunchPreservingHandoffs else {
            throw BackendError.unavailable("Update the workspace server before restarting this agent so open hand-offs are preserved.")
        }
        // A restart, not a stop: the bot's open hand-offs stay open and go to its next session.
        try await backend.client.end(agent.ref, relaunch: true)
        herdrReadiness[bot.id] = nil
        return true
    }

    /// The templates a server's Core can start right now, for the pickers.
    func herdrTemplates(on server: HerdrServer) async throws -> [HerdrClient.Template] {
        try await herdrClient(for: server).workspace().templates.filter { $0.error == nil }
    }

    // MARK: Starter bots

    /// The model a starter bot begins on: the first one the server offers for that agent program. The server's catalog
    /// decides which that is, because the app itself names no model; nil leaves the agent program's own default.
    static func starterModel(offered: [HerdrClient.Template.Model]) -> String? { HerdrClient.defaultModel(offered: offered) }

    /// One starter per agent program the server can start, named as the server names the program, each on its
    /// starter model. Reads the server; adds nothing.
    func herdrStarters(client: HerdrClient) async throws -> [HerdrStarter] {
        let usable = try await client.workspace().templates.filter { $0.error == nil }
        var starters: [HerdrStarter] = []
        for template in usable {
            // Two templates of one program make one starter, the first.
            // A bot is named after its program without the server's "(beta)".
            guard let name = template.programName.map(HerdrProgramName.botName), !starters.contains(where: { $0.name == name }) else { continue }
            let offered = (try? await client.models(for: template)) ?? template.models ?? []
            starters.append(HerdrStarter(template: template.name, name: name, title: "", model: Self.starterModel(offered: offered)))
        }
        return starters
    }

    /// The starters this server's bots do not cover yet: neither their template nor their name is taken there.
    func missingHerdrStarters(_ starters: [HerdrStarter], on server: HerdrServer) -> [HerdrStarter] {
        let present = herdrBots(on: server), taken = Set(present.compactMap { herdrTemplate(for: $0) })
        return starters.filter { starter in !taken.contains(starter.template) && !present.contains { $0.name == starter.name } }
    }

    /// Adds the starters as bots on `server`, without a network call.
    @discardableResult func addHerdrStarters(_ starters: [HerdrStarter], on server: HerdrServer) -> [Bot] {
        var added: [Bot] = []
        for starter in missingHerdrStarters(starters, on: server) {
            let bot = Bot(name: starter.name, title: starter.title, persona: Bot.defaultPersona, backend: .herdr)
            bot.avatarMark = unusedAvatar(seed: bot.avatarSeed)
            bots.append(bot); added.append(bot)
            setHerdrServer(server.id, for: bot); setHerdrTemplate(starter.template, for: bot); setHerdrModel(starter.model ?? "", for: bot)
        }
        return added
    }

    /// "On Box" for a bot on a server that is not the first; a title of its own comes before it.
    // phase 2: remove (one server: no bot is on a server other than the first).
    static func starterTitle(_ title: String, on server: HerdrServer) -> String { title.isEmpty ? "On \(server.name)" : "\(title) · \(server.name)" }

    /// One ready-to-use bot per agent program the server can start, each on its starter model. A program that
    /// already has a Herdr bot on that server is skipped. Returns the names it added.
    func addHerdrStarterBots(on server: HerdrServer? = nil) async throws -> [String] {
        let server = server ?? theHerdrServer
        let added = addHerdrStarters(try await herdrStarters(client: try herdrClient(for: server)), on: server)
        if !added.isEmpty { removeSampleBots(); objectWillChange.send(); save() }
        return added.map(\.name)
    }

}
