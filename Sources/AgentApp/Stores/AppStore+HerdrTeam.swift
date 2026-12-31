import Foundation

extension AppStore {
    private func sleepKey(_ server: HerdrServer) -> String { "herdrSleepingBots.\(server.id)" }

    func supportsSleep(_ bot: Bot) -> Bool {
        bot.backend == .herdr && !bot.isDemo && !bot.isReadOnlyArchive && bot.sampleProfile == nil
            && defaults.stringArray(forKey: sleepKey(herdrServer(for: bot))) != nil
    }

    func isSleeping(_ bot: Bot) -> Bool {
        supportsSleep(bot) && (sleepChanges.contains(bot.id) ||
            defaults.stringArray(forKey: sleepKey(herdrServer(for: bot)))?.contains(bot.id.uuidString.lowercased()) == true)
    }

    /// The history feed carries the complete sleep state, including changes made on another device.
    func applySleepingBots(_ ids: [String]?, on server: HerdrServer) {
        let key = sleepKey(server)
        let previous = defaults.stringArray(forKey: key)
        guard previous != ids else { return }
        objectWillChange.send()
        defaults.set(ids, forKey: key)
        if let ids, let previous, !Set(previous).isSubset(of: ids) { sendQueuedNextMessage() }
    }

    func setSleeping(_ sleeping: Bool, for bot: Bot) {
        _ = startSleepChange(sleeping, for: bot) { error in
            self.errorMessage = "Could not change the sleep setting for \(bot.name). \(error.localizedDescription)"
        }
    }

    /// Reserve the bot synchronously so manual changes and proposal clicks share one write at a time.
    func startSleepChange(_ sleeping: Bool, for bot: Bot, onError: ((Error) -> Void)? = nil) -> Task<Void, Error>? {
        guard supportsSleep(bot), isSleeping(bot) != sleeping, sleepChanges.insert(bot.id).inserted else { return nil }
        let server = herdrServer(for: bot)
        let id = bot.id.uuidString.lowercased()
        sleepRevision[server.id, default: 0] += 1
        return Task {
            defer {
                sleepRevision[server.id, default: 0] += 1
                sleepChanges.remove(bot.id)
                sendQueuedNextMessage()
            }
            do {
                struct Answer: Decodable { let bot: HerdrClient.TeamMember }
                let answer: Answer = try await herdrClient(for: server).post("/api/bots/\(id)", ["sleeping": sleeping])
                guard answer.bot.id == id, answer.bot.sleepState == sleeping else {
                    throw BackendError.unavailable("The workspace did not confirm the sleep setting.")
                }
                var ids = Set(defaults.stringArray(forKey: sleepKey(server)) ?? [])
                if sleeping { ids.insert(id) } else { ids.remove(id) }
                applySleepingBots(ids.sorted(), on: server)
            } catch {
                onError?(error)
                throw error
            }
        }
    }

    func takesInitiative(_ bot: Bot) -> Bool {
        defaults.object(forKey: "herdrInitiative.\(bot.id)") as? Bool ?? true
    }

    func setInitiative(_ enabled: Bool, for bot: Bot) {
        defaults.set(enabled, forKey: "herdrInitiative.\(bot.id)")
        objectWillChange.send()
    }

    private func ownedTeam(_ server: HerdrServer) -> Set<String> {
        Set(defaults.stringArray(forKey: "herdrTeamMembers.\(server.id)") ?? [])
    }

    private func savePendingMembers(_ ids: Set<String>, key: String) {
        if ids.isEmpty { defaults.removeObject(forKey: key) }
        else { defaults.set(Array(ids), forKey: key) }
    }

    func teamPreviouslyRegistered(_ id: UUID, on server: HerdrServer) -> Bool {
        ownedTeam(server).contains(id.uuidString.lowercased())
    }

    func bridgeCoordinates(_ bot: Bot) -> Bool {
        teamPreviouslyRegistered(bot.id, on: herdrServer(for: bot))
    }

    func startTeamCoordination() {
        guard launchWorkEnabled, persistenceEnabled, teamPolling == nil else { return }
        teamPolling = Task { [weak self] in
            while !Task.isCancelled {
                guard let servers = self?.herdrServers else { return }
                await withTaskGroup(of: Void.self) { group in
                    for server in servers {
                        group.addTask { [weak self] in await self?.syncTeam(server) }
                    }
                }
                // Slower (15 s at most) while every window is hidden; at once when one is shown (`PollCadence`).
                try? await AppForeground.shared.pause(.seconds(5), for: .teamSync)
            }
        }
    }

    func syncTeam(_ server: HerdrServer) async {
        var ensureError: Error?
        let ready: Bool
        do {
            ready = try await ensureTeam(server)
        } catch {
            ensureError = error
            ready = true
        }
        if ensureError == nil { await deliverProposalDecisions(on: server, coordinated: ready) }
        guard ready, let client = try? herdrClient(for: server) else {
            if let ensureError {
                let reason = ensureError.localizedDescription
                if teamErrors[server.id] != reason { teamErrors[server.id] = reason }
            }
            return
        }
        var historyError: Error?
        var cursorReset = false
        do {
            cursorReset = try await importTeamHistory(client, server: server)
        } catch {
            historyError = error
        }
        if let err = ensureError ?? historyError {
            let reason = err.localizedDescription
            if teamErrors[server.id] != reason { teamErrors[server.id] = reason }
        } else if teamErrors[server.id] != nil {
            teamErrors[server.id] = nil
        }
        if historyError == nil {
            let needsInitialReconcile = !journalReconciledOnStart.contains(server.id)
            if (needsInitialReconcile || cursorReset),
               let active = selectedBot,
               active.backend == .herdr,
               herdrServer(for: active) == server,
               scheduleJournalReconcile(for: active, force: cursorReset) {
                journalReconciledOnStart.insert(server.id)
            }
        }
        await syncSidebarLayout(server)
        auditForegroundUnreadConsistency(now: now())
    }

    private func teamSyncSignature(_ local: [Bot], on server: HerdrServer) -> Int {
        var hasher = Hasher()
        hasher.combine(lookupCaches.settingsGeneration)
        hasher.combine(server)
        hasher.combine(herdrMainBot(on: server)?.id)
        hasher.combine(local.count)
        for bot in local {
            hasher.combine(bot.id)
            hasher.combine(bot.name)
            hasher.combine(bot.herdrAgentName)
            hasher.combine(bot.persona)
            hasher.combine(bot.grokSourceID)
            hasher.combine(bot.notificationsEnabled)
            hasher.combine(bot.canManageBots)
            hasher.combine(bot.documentReadOnly)
            hasher.combine(bot.reviewedRole)
        }
        return hasher.finalize()
    }

    func ensureTeam(_ server: HerdrServer) async throws -> Bool {
        guard persistenceEnabled else { return false }
        // A poll and a first send share the writes. After waiting, check the current roster.
        // A bot may have been added or promoted while the earlier request was in flight.
        while let task = teamRegistrations[server.id] { _ = try await task.value }
        let local = herdrBots(on: server).filter { !$0.isReadOnlyArchive }
        let owned = ownedTeam(server)
        let pendingKey = "herdrTeamPendingMembers.\(server.id)"
        let partialKey = "herdrTeamPartialRegistration.\(server.id)"
        let pending = Set(defaults.stringArray(forKey: pendingKey) ?? [])
        guard !local.isEmpty || !owned.isEmpty || !pending.isEmpty else { return false }
        let sig = teamSyncSignature(local, on: server)
        let legacy = teamLegacyServers.contains(server.id)
        if let cached = teamSynced[server.id], cached.signature == sig,
           (try? herdrClient(for: server)) != nil {
            let cachedIDs = Set(cached.members.map(\.id))
            let removals = owned.union(pending).subtracting(cachedIDs).intersection(removedBots[server.id] ?? [])
            if pending.isDisjoint(with: cachedIDs), removals.isEmpty,
               legacy ? now().timeIntervalSince(cached.at) < 300 : !teamNeedsRead(server, ids: cachedIDs) {
                return cached.ok
            }
        }
        let members = try teamMembers(local, on: server, copies: TeamSync.copies(in: defaults, server: server.id))
        let ids = Set(members.map(\.id))
        let removals = owned.union(pending).subtracting(ids).intersection(removedBots[server.id] ?? [])
        // A server with revisions is written only when the person changed a bot; an older one every five minutes.
        if pending.isDisjoint(with: ids), removals.isEmpty, let cached = teamSynced[server.id], cached.members == members,
           (try? herdrClient(for: server)) != nil,
           legacy ? now().timeIntervalSince(cached.at) < 300 : !teamNeedsRead(server, ids: ids) {
            teamSynced[server.id] = (sig, cached.members, cached.at, cached.ok)
            return cached.ok
        }

        // A partial write also invalidates a previous success if the user later reverts an edit.
        teamSynced[server.id] = nil
        let task = Task {
            defer { teamRegistrations[server.id] = nil }
            let client = try herdrClient(for: server)
            var outstanding = pending
            // The bots to send: only what the person changed (nil: every bot whole, as to a server without revisions).
            var changes: [TeamSync.PartialMember]?
            // The roster this write settles: a bot added or edited while it is on its way is sent in the next round.
            var settledLocal = local
            var settledIDs = ids
            var planned = members
            var syncedSig = sig
            if !legacy, let read = await teamDirectory(server, client: client, ids: ids) {
                let absorbed = absorbTeam(read.bots, complete: read.complete, into: settledLocal, on: server)
                changes = absorbed.send
                if !absorbed.imported.isEmpty {
                    settledLocal += absorbed.imported
                    settledIDs.formUnion(absorbed.imported.map { $0.id.uuidString.lowercased() })
                }
                planned = (try? teamMembers(settledLocal, on: server, copies: TeamSync.copies(in: defaults, server: server.id))) ?? members
                syncedSig = teamSyncSignature(settledLocal, on: server)
            }
            var batches: [HerdrClient.TeamRegistrationBatch], resolved: [String: (from: String, to: String)] = [:]
            if let changes { (batches, resolved) = try await teamBatches(changes, client: client) }
            else { batches = try await teamBatches(members, client: client) }
            var answer: HerdrClient.TeamSyncAnswer?
            // Each batch answers for its own bots: a bot refused in an earlier batch is not in the last answer.
            var conflicts: [HerdrClient.TeamSyncAnswer.Conflict] = []
            @MainActor func applyWriteAnswer() -> Bool {
                guard changes != nil, answer != nil else { return false }
                // A bot removed on the server that this Mac sent stays removed there.
                let gone = conflicts.filter { $0.removed == true }
                if !gone.isEmpty {
                    var copies = TeamSync.copies(in: defaults, server: server.id)
                    for conflict in gone {
                        copies[conflict.id] = TeamSync.Copy(member: conflict.bot, removed: true)
                        if let bot = local.first(where: { $0.id.uuidString.lowercased() == conflict.id }) {
                            showTeamSyncNotice("Removed on the server: \(bot.name)", for: bot)
                        }
                    }
                    TeamSync.save(copies, in: defaults, server: server.id)
                }
                if let bots = answer?.bots, bots.allSatisfy({ $0.revision != nil }) {
                    teamFeedRevisions[server.id] = Dictionary(
                        bots.compactMap { bot in bot.revision.map { (bot.id.lowercased(), $0) } },
                        uniquingKeysWith: { _, latest in latest }
                    )
                    let after = absorbTeam(bots, complete: true, into: settledLocal, on: server, resolved: resolved)
                    if !after.imported.isEmpty {
                        settledLocal += after.imported
                        settledIDs.formUnion(after.imported.map { $0.id.uuidString.lowercased() })
                        planned = (try? teamMembers(settledLocal, on: server, copies: TeamSync.copies(in: defaults, server: server.id))) ?? planned
                        syncedSig = teamSyncSignature(settledLocal, on: server)
                    }
                    return !after.send.isEmpty
                } else {
                    // A server that answers without revisions keeps none: from now on every bot goes whole, as before.
                    teamLegacyServers.insert(server.id)
                    return false
                }
            }
            for (index, batch) in batches.enumerated() {
                // On a lost response the bridge may have committed. Remember which local IDs
                // might need explicit removal, without enabling coordinated chat for them yet.
                let added = Set(batch.ids).subtracting(owned).subtracting(outstanding)
                if !added.isEmpty {
                    outstanding.formUnion(added)
                    savePendingMembers(outstanding, key: pendingKey)
                }
                do {
                    answer = try await client.registerTeam(batch)
                    conflicts += answer?.conflicts ?? []
                }
                catch let failure as HerdrClient.Failure {
                    if case .http(404, _) = failure, index == 0, owned.isEmpty, !defaults.bool(forKey: partialKey) {
                        // A lost first response left uncertain IDs. No batch was acknowledged,
                        // and this bridge has no directory, so resume legacy coordination.
                        defaults.removeObject(forKey: pendingKey)
                        teamLegacyServers.insert(server.id)
                        teamSynced[server.id] = (sig, members, now(), false)
                        if teamErrors[server.id] != nil { teamErrors[server.id] = nil }
                        return false
                    }
                    // The router and its transactional handler make these definitive refusals.
                    switch failure {
                    case .unauthorized, .refusedHost, .http(400..<500, _):
                        outstanding.subtract(added)
                        savePendingMembers(outstanding, key: pendingKey)
                    default: break
                    }
                    _ = applyWriteAnswer()
                    throw failure
                } catch {
                    _ = applyWriteAnswer()
                    throw error
                }
                // Even on the next attempt, a 404 after an acknowledged upsert is a sync error.
                if index == 0 && owned.isEmpty { defaults.set(true, forKey: partialKey) }
            }
            // The directory after the last write is the server's copy of every bot: take in what it changed, and keep
            // what a conflict refused to send again on the new base in the next round.
            let unsent = applyWriteAnswer()
            var forgotten = Set<String>()
            for removed in removals.sorted() {
                // A restore or move can change local membership while the upserts are in flight.
                guard removedBots[server.id]?.contains(removed) == true,
                      !herdrBots(on: server).contains(where: { !$0.isReadOnlyArchive && $0.id.uuidString.lowercased() == removed }) else { continue }
                do { let _: HerdrClient.TeamOK = try await client.post("/api/bots/\(removed)/remove", [:]) }
                catch HerdrClient.Failure.http(404, _) { /* Already removed on the bridge. */ }
                forgotten.insert(removed)
            }
            defaults.set(Array(owned.union(settledIDs).subtracting(forgotten)), forKey: "herdrTeamMembers.\(server.id)")
            outstanding.subtract(settledIDs.union(forgotten))
            savePendingMembers(outstanding, key: pendingKey)
            defaults.removeObject(forKey: partialKey)
            if !unsent {
                teamSynced[server.id] = (syncedSig, planned, now(), true)
            }
            return true
        }
        teamRegistrations[server.id] = task
        return try await task.value
    }

    /// What the bot's settings say about its sync with the server, for a day or until the person dismisses it.
    func teamSyncNotice(for bot: Bot) -> String? {
        guard let notice = teamSyncNotices[bot.id], now().timeIntervalSince(notice.at) < 24 * 3600 else { return nil }
        return notice.text
    }

    func showTeamSyncNotice(_ text: String, for bot: Bot) {
        if teamSyncNotices[bot.id]?.text != text || teamSyncNotice(for: bot) == nil { teamSyncNotices[bot.id] = (text, now()) }
    }

    func dismissTeamSyncNotice(for bot: Bot) { teamSyncNotices[bot.id] = nil }

    /// The bots as the app registers them. A model the person left to the app ("recommended", or the program's
    /// default) compares as what it was resolved to when it was sent (`TeamSync.localModel`).
    private func teamMembers(_ local: [Bot], on server: HerdrServer, copies: [String: TeamSync.Copy]) throws -> [HerdrClient.TeamMember] {
        let main = herdrMainBot(on: server)?.id
        return try local.map { bot in
            let id = bot.id.uuidString.lowercased()
            var backend = try herdrBackend(for: bot)
            backend.messageNote = nil
            backend.roster = nil
            // The bot's own instructions, then a marker and this Mac's notes, so that a copy read back from the
            // server compares by the bot's own part (`TeamSync.persona(of:)`). The bridge limits decoded instructions
            // independently of its JSON body limit; it saves them trimmed.
            let own = HerdrClient.plain(backend.instructions ?? "", bytes: HerdrClient.instructionsBytes - 2)
            // "About you" goes first: a cut to the server's limit takes the end of the app's notes, not the person's text.
            let standing = HerdrClient.plain(backend.notes.map(\.note).joined(separator: "\n\n"), bytes: HerdrClient.notesBytes)
            let notes = [backend.aboutYou ?? "", standing].filter { !$0.isEmpty }.joined(separator: "\n\n")
            let instructions = HerdrClient.plain(TeamSync.instructions(persona: own, notes: notes), bytes: TeamSync.instructionsLimit)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            // A legacy Mac selection may preserve a grant the workspace already reported.
            // Adding a grant requires a project identity obtained from the catalog.
            let registered = copies[id]?.member.projects ?? []
            let projects = backend.projects.filter { $0.createdMs != nil || registered.contains($0.id) }.map(\.id)
            return HerdrClient.TeamMember(id: id, name: String(bot.name.prefix(40)).trimmingCharacters(in: .whitespacesAndNewlines),
                agentName: backend.agentName, template: backend.template ?? "",
                model: TeamSync.localModel(backend.model ?? "", copy: copies[id]), instructions: instructions,
                projects: projects, main: main == bot.id,
                takesMessages: herdrTakesMessages(bot), takesInitiative: takesInitiative(bot), notifications: bot.notificationsEnabled,
                expectedToolReview: bot.reviewedRole != nil ? true : nil)
        }
    }

    /// True when the server's revision map lists a bot this Mac does not have locally and has not removed.
    private func hasUnknownServerBots(on server: HerdrServer, revisions: [String: Int64]) -> Bool {
        let removed = removedBots[server.id] ?? []
        let localIDs = Set(bots.map { $0.id.uuidString.lowercased() })
        return revisions.keys.contains { key in
            guard let normalized = UUID(uuidString: key)?.uuidString.lowercased() else { return false }
            return !localIDs.contains(normalized) && !removed.contains(normalized)
        }
    }

    /// The server changed a bot since the app last read it, has a new bot this Mac does not have yet,
    /// has not been read yet in this app launch, or the app has never read one of its local bots.
    private func teamNeedsRead(_ server: HerdrServer, ids: Set<String>) -> Bool {
        let copies = TeamSync.copies(in: defaults, server: server.id)
        if ids.contains(where: { copies[$0] == nil }) { return true }
        guard let feed = teamFeedRevisions[server.id] else { return !ids.isEmpty }
        if hasUnknownServerBots(on: server, revisions: feed) { return true }
        return ids.contains { id in
            copies[id]?.removed != true && (feed[id].map { $0 > (copies[id]?.member.revision ?? 0) } ?? true)
        }
    }

    /// The server's copies to plan with: read from `GET /api/bots` when the server changed a bot or the app has
    /// never read one, otherwise (or when the read fails) the synced copies: `complete` false, a bot without one is
    /// not known to be absent and is sent whole. nil: this server keeps no revisions, so the app sends every bot
    /// whole as before.
    private func teamDirectory(_ server: HerdrServer, client: HerdrClient, ids: Set<String>) async -> (bots: [HerdrClient.TeamMember], complete: Bool)? {
        let synced = (TeamSync.copies(in: defaults, server: server.id).values.map(\.member), false)
        guard teamNeedsRead(server, ids: ids), let read: HerdrClient.TeamDirectoryRead = try? await client.get("/api/bots") else { return synced }
        cacheLatestSessions(read.latestSessions)
        guard read.bots.allSatisfy({ $0.revision != nil }) else {
            teamLegacyServers.insert(server.id)
            return nil
        }
        teamFeedRevisions[server.id] = Dictionary(
            read.bots.compactMap { bot in bot.revision.map { (bot.id.lowercased(), $0) } },
            uniquingKeysWith: { _, latest in latest }
        )
        return (read.bots, true)
    }

    func cacheLatestSessions(_ sessions: [String: HerdrClient.BotJournalSession]) {
        for (idString, session) in sessions {
            if let uuid = UUID(uuidString: idString) {
                botLatestSessions[uuid] = session
            }
        }
    }

    /// Takes the server's copies in: imports server-created bots not yet on this Mac (unless locally removed),
    /// adopts what the server changed and the person did not, updates each synced copy, and keeps the person's edit
    /// with a notice when both changed a field. Answers what the person changed to send, plus any newly imported bots.
    /// `local`: the bots of this round (one added since waits for the next);
    /// `resolved`: models just sent for a choice the app resolved, by bot.
    @discardableResult
    private func absorbTeam(_ read: [HerdrClient.TeamMember], complete: Bool, into local: [Bot], on server: HerdrServer,
                            resolved: [String: (from: String, to: String)] = [:]) -> (send: [TeamSync.PartialMember], imported: [Bot]) {
        var copies = TeamSync.copies(in: defaults, server: server.id)
        let theirs = Dictionary(read.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let current = Set(herdrBots(on: server).filter { !$0.isReadOnlyArchive }.map(\.id))
        var sends: [TeamSync.PartialMember] = [], imported: [Bot] = [], changed = false
        for bot in local where current.contains(bot.id) {
            let id = bot.id.uuidString.lowercased()
            guard var mine = try? teamMembers([bot], on: server, copies: copies).first else { continue }
            let copy = copies[id], their = theirs[id] ?? (complete ? nil : copy?.member)
            // Removed on the server since the app read it: not registered again, and the bot's settings say so.
            if let copy, their == nil || copy.removed == true && theirs[id] == nil {
                if copy.removed != true {
                    copies[id]?.removed = true
                    showTeamSyncNotice("Removed on the server: \(bot.name)", for: bot)
                }
                continue
            }
            let chosen = herdrModel(for: bot), leftToApp = chosen == HerdrModelChoice.recommended || chosen.isEmpty
            if let sent = resolved[id], sent.from == chosen { mine.model = sent.to }
            // Never read before: the model the server runs is what the person's choice was resolved to.
            else if copy == nil, leftToApp, let their { mine.model = their.model }
            let plan = TeamSync.plan(local: mine, synced: copy?.member, server: their, notesSent: copy?.notesSent)
            let clashes = TeamSync.conflicts(local: mine, synced: copy?.member, server: their)
            if !clashes.isEmpty { showTeamSyncNotice(TeamSync.keptNotice(clashes), for: bot) }
            if let adopt = plan.adopt { adoptTeamMember(adopt, over: mine, into: bot); changed = true }
            if let their {
                let serverRO = their.documentReadOnly == true
                if serverRO != bot.documentReadOnly,
                   (copy == nil && serverRO) || (copy != nil && (copy?.member.documentReadOnly == true) == bot.documentReadOnly) {
                    bot.documentReadOnly = serverRO
                    changed = true
                }
                // The person's choice stays theirs while the server runs the model it was resolved to.
                let resolution = leftToApp && mine.model != chosen && mine.model == their.model
                    && (plan.adopt.map { $0.model == mine.model } ?? true)
                copies[id] = TeamSync.Copy(member: their, modelFrom: resolution ? chosen : nil, notesSent: plan.notesSent)
            }
            if var send = plan.send {
                // Never read from the server (it could not be read): revision 0 is older than every bot it has, so
                // an existing bot refuses whatever differs and keeps its own values; a new bot is created.
                if copy == nil { send.baseRevision = send.baseRevision ?? 0 }
                sends.append(send)
            }
        }
        if complete {
            let removed = removedBots[server.id] ?? []
            var existingIDs = Set(bots.map { $0.id.uuidString.lowercased() })
            for their in read {
                guard let uuid = UUID(uuidString: their.id) else { continue }
                let id = uuid.uuidString.lowercased()
                guard !existingIDs.contains(id), !removed.contains(id), copies[id]?.removed != true else { continue }
                let bot = importServerBot(their, uuid: uuid, on: server)
                existingIDs.insert(id)
                copies[id] = TeamSync.Copy(member: their, notesSent: nil)
                if let mine = try? teamMembers([bot], on: server, copies: copies).first {
                    copies[id]?.notesSent = TeamSync.notes(of: mine.instructions)
                }
                imported.append(bot)
                changed = true
            }
        }
        let kept = Set(herdrBots(on: server).map { $0.id.uuidString.lowercased() })
        TeamSync.save(copies.filter { kept.contains($0.key) }, in: defaults, server: server.id)
        if changed { objectWillChange.send(); save() }
        return (sends, imported)
    }

    /// Creates a local `Bot` record for a bot that already exists on `server` (e.g. created by the main bot via
    /// server-side `bot_create` or from mobile) without overwriting its server settings.
    private func importServerBot(_ member: HerdrClient.TeamMember, uuid: UUID, on server: HerdrServer) -> Bot {
        let persona = TeamSync.persona(of: member.instructions)
        let name = member.name.trimmingCharacters(in: .whitespacesAndNewlines)
        let bot = Bot(
            id: uuid,
            name: name.isEmpty ? "Bot" : name,
            persona: persona.isEmpty ? Bot.defaultPersona : persona,
            backend: .herdr,
            notificationsEnabled: member.notifications,
            herdrAgentName: member.agentName
        )
        bot.documentReadOnly = member.documentReadOnly == true
        // The phone already shows the mark derived from the id, so it stays unless another bot has it. A look the
        // server's layout has for this bot comes first, at the next layout sync.
        bot.avatarMark = unusedAvatar(seed: bot.avatarSeed, preferred: GrokDefaultLook.mark(for: bot.avatarSeed))
        unsettledAvatars.insert(uuid)
        bots.append(bot)
        setHerdrServer(server.id, for: bot)
        setHerdrTemplate(member.template, for: bot)
        setHerdrModel(member.model, for: bot)
        if !member.projects.isEmpty {
            setHerdrProjects(member.projects.map { HerdrBotProject(id: $0, name: "Project \($0)", machine: "") }, for: bot)
        }
        if member.main { updateMainRole(of: bot, enabled: true) }
        setHerdrTakesMessages(member.takesMessages, for: bot)
        setInitiative(member.takesInitiative, for: bot)
        return bot
    }

    /// Makes a bot's settings what the server changed them to: only the fields that differ from `current`.
    private func adoptTeamMember(_ member: HerdrClient.TeamMember, over current: HerdrClient.TeamMember, into bot: Bot) {
        if member.name != current.name { bot.name = member.name }
        if member.template != current.template { setHerdrTemplate(member.template, for: bot) }
        if member.model != current.model { setHerdrModel(member.model, for: bot) }
        let persona = TeamSync.persona(of: member.instructions)
        if persona != TeamSync.persona(of: current.instructions) { bot.persona = persona.isEmpty ? Bot.defaultPersona : persona }
        if member.projects != current.projects {
            let chosen = herdrProjects(for: bot)
            // A project this Mac has not listed yet takes its name when the server's list is read next.
            setHerdrProjects(member.projects.map { id in chosen.first { $0.id == id } ?? HerdrBotProject(id: id, name: "Project \(id)", machine: "") }, for: bot)
        }
        if member.main != current.main { updateMainRole(of: bot, enabled: member.main) }
        if member.takesMessages != current.takesMessages { setHerdrTakesMessages(member.takesMessages, for: bot) }
        if member.takesInitiative != current.takesInitiative { setInitiative(member.takesInitiative, for: bot) }
        if member.notifications != current.notifications { bot.notificationsEnabled = member.notifications }
    }

    private func teamBatches(_ desired: [HerdrClient.TeamMember], client: HerdrClient) async throws -> [HerdrClient.TeamRegistrationBatch] {
        guard !desired.isEmpty else { return [] }
        var members = desired
        let catalogue = try await TeamCatalogue(client: client)
        for index in members.indices {
            if let model = try await catalogue.resolve(members[index].model, template: members[index].template) { members[index].model = model }
        }
        return try HerdrClient.teamRegistrationBatches(members)
    }

    /// The changes in batches, and each model the app resolved for a choice it left to the catalogue, by bot.
    private func teamBatches(_ desired: [TeamSync.PartialMember], client: HerdrClient) async throws
        -> (batches: [HerdrClient.TeamRegistrationBatch], resolved: [String: (from: String, to: String)]) {
        guard !desired.isEmpty else { return ([], [:]) }
        var changes = desired, resolved: [String: (from: String, to: String)] = [:]
        var catalogue: TeamCatalogue?
        for index in changes.indices {
            guard let chosen = changes[index].fields.model, chosen == HerdrModelChoice.recommended || chosen.isEmpty,
                  let bot = bots.first(where: { $0.id.uuidString.lowercased() == changes[index].id }) else { continue }
            if catalogue == nil { catalogue = try await TeamCatalogue(client: client) }
            let template = changes[index].fields.template ?? herdrTemplate(for: bot) ?? ""
            if let model = try await catalogue?.resolve(chosen, template: template) {
                changes[index].fields.model = model
                resolved[changes[index].id] = (chosen, model)
            }
        }
        return (try HerdrClient.teamChangeBatches(changes), resolved)
    }

    @discardableResult
    private func importTeamHistory(_ client: HerdrClient, server: HerdrServer) async throws -> Bool {
        let key = "herdrTeamCursor.\(server.id)"
        var cursor = defaults.integer(forKey: key)
        var selectedRead = cursor
        var attemptedServerBotImport = false
        var serverBotImportSucceeded = false
        var attemptedCursorReset = false
        repeat {
            let revision = sleepRevision[server.id, default: 0]
            let page: HerdrClient.TeamPage = try await client.teamHistory(after: Int64(cursor), limit: 200, includePerson: true)
            if !attemptedCursorReset, let serverMaxId = page.maxId, serverMaxId < cursor {
                attemptedCursorReset = true
                cursor = 0
                selectedRead = 0
                defaults.set(0, forKey: key)
                continue
            }
            if let revisions = page.botRevisions {
                teamFeedRevisions[server.id] = revisions
                teamLegacyServers.remove(server.id)
                if !attemptedServerBotImport, hasUnknownServerBots(on: server, revisions: revisions) {
                    attemptedServerBotImport = true
                    do {
                        _ = try await ensureTeam(server)
                        serverBotImportSucceeded = true
                    } catch {
                        serverBotImportSucceeded = false
                    }
                }
            }
            if revision == sleepRevision[server.id, default: 0] { applySleepingBots(page.sleepingBots, on: server) }
            if let goals = page.goals { applyServerGoals(goals, server: server) }
            if let missions = page.missions { applyServerMissions(missions, server: server) }
            if let fallbacks = page.quotaFallbacks { await applyQuotaFallbacks(fallbacks, on: server, client: client) }
            applyBlockedWindows(page.blockedWindows, on: server)
            if page.cardJarvisFirst == true {
                notificationBook.serversDecidingFirst.insert(server.id)
            } else {
                notificationBook.serversDecidingFirst.remove(server.id)
            }
            var changed = false, held = false, goalCheck = false
            let before = cursor
            // Lines the server no longer writes and the chats no longer show: cached ones go once per server.
            let purgeKey = "herdrHiddenHistoryPurgedVersion.\(server.id)"
            if defaults.integer(forKey: purgeKey) < Self.herdrHiddenHistoryVersion {
                for bot in bots where bot.backend == .herdr && herdrServer(for: bot) == server { if Self.purgeHiddenHistory(from: bot) { changed = true } }
                defaults.set(Self.herdrHiddenHistoryVersion, forKey: purgeKey)
            }
            // One lookup per page: the server's bots by id, and each chat's rows by entry and journal id.
            var rowIndex = TeamHistoryRows()
            var serverBots: [String: Bot] = [:], indexedBots = -1
            func rebuildServerBots() {
                serverBots = [:]
                for bot in bots where bot.backend == .herdr && herdrServer(for: bot) == server {
                    let id = bot.id.uuidString.lowercased()
                    if serverBots[id] == nil { serverBots[id] = bot }
                }
                indexedBots = bots.count
            }
            for item in page.items {
                if indexedBots != bots.count { rebuildServerBots() }
                if Self.isHiddenTeamHistory(kind: item.kind, code: item.code, text: item.text) {
                    if !held { cursor = item.id }
                    continue
                }
                let botKey = item.bot.lowercased()
                var resolvedBot = serverBots[botKey]
                if resolvedBot == nil {
                    let removedLocally = removedBots[server.id]?.contains(botKey) == true
                        || TeamSync.copies(in: defaults, server: server.id)[botKey]?.removed == true
                    let knownActive = teamFeedRevisions[server.id] ?? page.botRevisions
                    let knownAbsentFromServer = knownActive != nil && knownActive?[botKey] == nil
                    if !removedLocally && !knownAbsentFromServer {
                        if !attemptedServerBotImport {
                            attemptedServerBotImport = true
                            do {
                                _ = try await ensureTeam(server)
                                serverBotImportSucceeded = true
                            } catch {
                                serverBotImportSucceeded = false
                            }
                            rebuildServerBots()
                            resolvedBot = serverBots[botKey]
                        }
                        if resolvedBot == nil {
                            let refreshedActive = teamFeedRevisions[server.id] ?? page.botRevisions
                            if let refreshedActive {
                                // Modern server with revisions: only hold if the refreshed revision map
                                // still reports this bot as active on the server.
                                if refreshedActive[botKey] != nil {
                                    held = true
                                    continue
                                }
                            } else if !serverBotImportSucceeded {
                                // Legacy server without bot_revisions: hold if ensureTeam failed so we
                                // retry later, but treat as absent once ensureTeam succeeded cleanly.
                                held = true
                                continue
                            }
                        }
                    }
                }
                if let bot = resolvedBot {
                    if item.kind == "said", !isIdle(bot) { held = true; continue }
                    let entry = "\(server.id):\(item.id)"
                    // The server sent a card's default for the person: shown as their answer to that card.
                    if item.code == ChoiceReply.serverDefaultCode {
                        if applyServerChoiceDefault(item, entry: entry, to: bot, server: server, waiting: held) { changed = true }
                        if !held { cursor = item.id }
                        continue
                    }
                    let journal = item.journal.map { "\(server.id):\($0)" }
                    if item.kind == "person" {
                        if applyServerPersonMessage(item, entry: entry, journal: journal, to: bot, server: server, rowIndex: &rowIndex) {
                            changed = true
                        }
                        if showsDirectChat(bot) { selectedRead = max(selectedRead, item.id) }
                        if !held { cursor = item.id }
                        continue
                    }
                    let existing = rowIndex.existing(in: bot, entry: entry, journal: journal)
                    var itemPublications: [HerdrPublishedResult] = []
                    if let id = item.journal, let pageResult = item.page {
                        let time = item.code == "routine_result" ? Date(timeIntervalSince1970: Double(item.atMs) / 1000) : nil
                        itemPublications.append(HerdrPublishedResult(page: pageResult, journalID: id, routineAt: time))
                    }
                    if let pubs = item.publications {
                        for pub in pubs {
                            if let converted = HerdrPublishedResult(publication: pub) {
                                itemPublications.append(converted)
                            }
                        }
                    }
                    let followup = item.code == "direct_followup" || item.code == "routine_result" || item.code == "person_reply"
                    if let row = existing {
                        if !itemPublications.isEmpty, Self.mergePublishedResults(itemPublications, serverID: server.id, onto: row) {
                            changed = true
                        }
                        if item.kind == "said",
                           Self.applyHerdrReplyCorrelation(to: row, replyToId: item.replyToId, replyToExcerpt: item.replyToExcerpt, serverID: server.id, in: bot.messages) {
                            changed = true
                        }
                        if item.kind == "said" {
                            let replyDate = Date(timeIntervalSince1970: Double(item.atMs) / 1000)
                            Self.recordHerdrReplyTimestamp(replyDate,
                                                           on: row, replyToId: item.replyToId, serverID: server.id, in: bot.messages)
                            if let journalID = item.journal,
                               Self.repositionReplyAfterCoveredSteers(
                                   row,
                                   replyID: journalID,
                                   serverID: server.id,
                                   replyToTaskIDs: item.replyToId.map { [$0] } ?? [],
                                   replyDate: replyDate,
                                   replyAtMs: item.atMs,
                                   in: &bot.messages
                               ) {
                                rowIndex.updated(row, in: bot)
                                changed = true
                            }
                            if reconcileUncertainSteers(in: bot) { changed = true }
                        }
                    } else if item.kind == "said",
                              let replyToId = item.replyToId,
                              let placeholder = Self.matchingEmptyReceiptPlaceholder(forTaskID: replyToId, serverID: server.id, in: bot.messages) {
                        placeholder.content = item.text
                        placeholder.isStreaming = false
                        placeholder.turnState = .finished
                        placeholder.deliveryReceipt = nil
                        placeholder.metadata["herdrTeamEntry"] = entry
                        if let journal { placeholder.metadata["herdrJournal"] = journal }
                        for key in [TurnKey.why, TurnKey.agent, TurnKey.ambiguous, TurnKey.reconnecting, "status", HerdrMessageDelivery.runtimeWarningKey] {
                            placeholder.metadata[key] = nil
                        }
                        if !itemPublications.isEmpty {
                            _ = Self.mergePublishedResults(itemPublications, serverID: server.id, onto: placeholder)
                        }
                        Self.applyHerdrReplyCorrelation(to: placeholder, replyToId: replyToId, replyToExcerpt: item.replyToExcerpt, serverID: server.id, in: bot.messages)
                        let replyDate = Date(timeIntervalSince1970: Double(item.atMs) / 1000)
                        Self.recordHerdrReplyTimestamp(replyDate,
                                                       on: placeholder, replyToId: replyToId, serverID: server.id, in: bot.messages)
                        if let journalID = item.journal {
                            Self.repositionReplyAfterCoveredSteers(
                                placeholder,
                                replyID: journalID,
                                serverID: server.id,
                                replyToTaskIDs: [replyToId],
                                replyDate: replyDate,
                                replyAtMs: item.atMs,
                                in: &bot.messages
                            )
                        }
                        rowIndex.updated(placeholder, in: bot)
                        bot.recoverGoalResult(in: placeholder)
                        _ = reconcileUncertainSteers(in: bot)
                        changed = true
                    } else {
                        var metadata = ["herdrTeamEntry": entry]
                        if let journal { metadata["herdrJournal"] = journal }
                        if item.kind == "message", let exchange = item.message {
                            metadata["herdrExchangeTitle"] = exchange.title
                            metadata["herdrExchangeFrom"] = exchange.from.name
                            metadata["herdrExchangeTo"] = exchange.to.name
                            metadata["herdrExchangeKind"] = exchange.kind
                            metadata["herdrExchangeState"] = exchange.state
                            metadata["herdrExchangeWakes"] = exchange.resolvedWakes(notify: item.notify) ? "true" : "false"
                            metadata["herdrExchangeID"] = String(exchange.id)
                        }
                        if let tone = Self.herdrTeamHistoryTone(kind: item.kind, code: item.code, text: item.text) { metadata[TurnKey.tone] = tone }
                        let row = ChatMessage(role: item.kind == "said" ? .assistant : .system, content: item.text,
                            createdAt: Date(timeIntervalSince1970: Double(item.atMs) / 1000), metadata: metadata)
                        if item.kind == "said" {
                            Self.applyHerdrReplyCorrelation(to: row, replyToId: item.replyToId, replyToExcerpt: item.replyToExcerpt, serverID: server.id, in: bot.messages)
                        }
                        if !itemPublications.isEmpty {
                            _ = Self.mergePublishedResults(itemPublications, serverID: server.id, onto: row)
                        }
                        let revisionBefore = bot.historyRevision
                        TranscriptHistory.insert(row, into: &bot.messages, server: server.id, entry: item.id,
                            followup: followup, journal: item.journal, receivedAt: now())
                        if item.kind == "said", let journalID = item.journal {
                            Self.retireCoveredSteersPreceding(
                                row,
                                replyID: journalID,
                                serverID: server.id,
                                replyToTaskIDs: item.replyToId.map { [$0] } ?? [],
                                replyAtMs: item.atMs,
                                in: bot.messages
                            )
                        }
                        rowIndex.inserted(row, in: bot, revisionBefore: revisionBefore)
                        bot.recoverGoalResult(in: row)
                        if let goal = bot.goal, goal.serverGoal == nil, goal.state == .queued, unconfirmedReply(in: bot) == nil,
                           turns.scheduledGoals.insert(goal.id).inserted { goalCheck = true }
                        if checkReportedCompletion(in: bot, reply: row) { goalCheck = true }
                        if item.unread, !row.isSilent, !showsDirectChat(bot) { bot.unreadCount += 1 }
                        let warningTone = metadata[TurnKey.tone] == "warning"
                        if item.kind == "said", ChoiceLifecycle.nothingToDecide(page.cards, bot: botKey, journal: item.journal) {
                            // The main bot has its cards first, or they closed already (it may answer within seconds).
                            // The server tells the person when one becomes theirs.
                        } else if item.kind == "said", item.unread || item.notify, ChoiceFallback.blocksWork(row.content) {
                            notifyBlockingCard(bot: bot, reply: row)
                        } else if let kind = NotificationClassifier.classifyTeamHistoryItem(
                            kind: item.kind,
                            code: item.code,
                            text: item.text,
                            notify: item.notify,
                            isWarningTone: warningTone,
                            isHelper: bot.promotedHelper != nil
                        ) {
                            let body = kind == .decision ? NotificationClassifier.decisionBody(from: row.content) : row.content
                            notify(bot: bot, kind: kind, body: body)
                        }
                        if item.kind == "said", !followup, createsHerdrBots(bot) { herdrReplyEnded(row, from: bot, finished: true) }
                        if item.kind == "said" { _ = reconcileUncertainSteers(in: bot) }
                        changed = true
                    }
                    if showsDirectChat(bot) { selectedRead = max(selectedRead, item.id) }
                }
                if !held { cursor = item.id }
            }
            // After the page's replies are in: each card's state goes on its reply row.
            if applyServerCards(page.cards, on: server) { changed = true }
            if changed || turns.saveFailing { await saveNowAsync() }
            guard !turns.saveFailing else { return attemptedCursorReset }
            if cursor != before { defaults.set(cursor, forKey: key) }
            if goalCheck { sendQueuedNextMessage() }
            if held || !page.more || cursor != page.items.last?.id { break }
        } while !Task.isCancelled
        let readThrough = max(cursor, selectedRead)
        if let bot = selectedBot, showsDirectChat(bot), bot.backend == .herdr, herdrServer(for: bot) == server, isIdle(bot), readThrough > 0 {
            let readKey = "herdrTeamRead.\(server.id).\(bot.id)"
            if readThrough > defaults.integer(forKey: readKey) {
                try await client.markBotRead(bot.id, through: readThrough)
                defaults.set(readThrough, forKey: readKey)
            }
        }
        return attemptedCursorReset
    }

    /// History lines that are never shown: routine remediation and session rotation successes are not chat messages.
    static let herdrHiddenHistoryCodes: Set<String> = ["trigger_remediated", "context_rotation"]
    private static let herdrHiddenHistoryVersion = 2
    private static let herdrHiddenNoticeLeads = [
        "Autonomous remediation succeeded for trigger",
        "Prepared a session handoff at ",
        "Prepared an idle session handoff at "
    ]
    private static let herdrHiddenNoticeTexts: Set<String> = [
        "Session rotated. Its next launch will receive the conversation handoff.",
        "Idle session rotated. Its next launch will receive the conversation handoff."
    ]

    static func isHiddenTeamHistoryText(_ text: String) -> Bool {
        herdrHiddenNoticeTexts.contains(text) || herdrHiddenNoticeLeads.contains { text.hasPrefix($0) }
    }

    private func isInFlightLocalUser(_ row: ChatMessage, in bot: Bot) -> Bool {
        if turns.inFlightSteers.contains(row.id) || turns.submittingDirectFollowUps.contains(row.id) { return true }
        if turns.nextMessages.contains(where: { $0.bubble === row }) { return true }
        if turns.steers.values.contains(where: { $0.bubbles.contains { $0 === row } }) { return true }
        if turn(in: bot)?.assistant?.metadata[TurnKey.forUser] == row.id.uuidString { return true }
        return false
    }

    private func matchesPersonText(_ row: ChatMessage, item: HerdrClient.TeamPage.Entry) -> Bool {
        let itemText = item.text.trimmingCharacters(in: .whitespacesAndNewlines)
        if !itemText.isEmpty {
            return row.content.trimmingCharacters(in: .whitespacesAndNewlines) == itemText
                || row.modelText.trimmingCharacters(in: .whitespacesAndNewlines) == itemText
        }
        return !row.attachments.isEmpty && !(item.files ?? []).isEmpty
    }

    /// Fallback for desktop-sent `.user` messages that do not yet carry a `herdrTaskID` or `client_message_id`
    /// (for example cold-launch sends still awaiting response or legacy steers). Never runs when the server
    /// reports a non-empty `clientMessageId`, because another device's UUID must never match a local bubble.
    private func matchingInFlightLocalUser(for item: HerdrClient.TeamPage.Entry, in bot: Bot) -> ChatMessage? {
        guard item.clientMessageId?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true else { return nil }
        let itemDate = item.atMs > 0 ? Date(timeIntervalSince1970: Double(item.atMs) / 1000.0) : now()
        let window: TimeInterval = 300
        let candidates = bot.messages.filter { row in
            row.role == .user
                && row.metadata["herdrTeamEntry"] == nil
                && row.metadata[Self.herdrTaskIDKey] == nil
                && row.metadata["herdrJournal"] == nil
                && abs(itemDate.timeIntervalSince(row.createdAt)) < window
                && matchesPersonText(row, item: item)
        }
        let closest: ([ChatMessage]) -> ChatMessage? = { rows in
            rows.min { abs(itemDate.timeIntervalSince($0.createdAt)) < abs(itemDate.timeIntervalSince($1.createdAt)) }
        }
        if let active = closest(candidates.filter { isInFlightLocalUser($0, in: bot) }) {
            return active
        }
        return closest(candidates)
    }

    /// Imports a cross-device person-authored message (`kind == "person"`) as a `.user` row, or stamps
    /// `herdrTeamEntry`/`herdrTaskID` onto an existing locally-authored `.user` bubble without duplicating it.
    private func applyServerPersonMessage(
        _ item: HerdrClient.TeamPage.Entry,
        entry: String,
        journal: String?,
        to bot: Bot,
        server: HerdrServer,
        rowIndex: inout TeamHistoryRows
    ) -> Bool {
        if let existing = rowIndex.existingPerson(in: bot, entry: entry, journal: journal, clientMessageId: item.clientMessageId)
            ?? matchingInFlightLocalUser(for: item, in: bot) {
            var updated = false
            if existing.metadata["herdrTeamEntry"] == nil {
                existing.metadata["herdrTeamEntry"] = entry
                updated = true
            }
            if let journal, existing.role == .user, existing.metadata[Self.herdrTaskIDKey] == nil {
                existing.metadata[Self.herdrTaskIDKey] = journal
                updated = true
            }
            if updated { rowIndex.updated(existing, in: bot) }
            return updated
        }
        let trimmed = item.text.trimmingCharacters(in: .whitespacesAndNewlines)
        let content: String
        if !trimmed.isEmpty {
            content = item.text
        } else if let files = item.files, !files.isEmpty {
            content = files.count == 1 ? "Attached file: \(files[0])" : "Attached files: \(files.joined(separator: ", "))"
        } else {
            return false
        }
        var metadata = ["herdrTeamEntry": entry]
        if let journal {
            metadata[Self.herdrTaskIDKey] = journal
        }
        if let files = item.files, !files.isEmpty {
            metadata["herdrFiles"] = files.joined(separator: "\n")
        }
        let row = ChatMessage(
            role: .user,
            content: content,
            createdAt: Date(timeIntervalSince1970: Double(item.atMs) / 1000),
            metadata: metadata
        )
        let revisionBefore = bot.historyRevision
        TranscriptHistory.insert(
            row,
            into: &bot.messages,
            server: server.id,
            entry: item.id,
            followup: false,
            journal: item.journal,
            receivedAt: now()
        )
        rowIndex.inserted(row, in: bot, revisionBefore: revisionBefore)
        return true
    }

    static func isHiddenTeamHistory(kind: String, code: String?, text: String) -> Bool {
        if kind == "person" { return false }
        if let code, herdrHiddenHistoryCodes.contains(code) { return true }
        return kind != "said" && isHiddenTeamHistoryText(text)
    }

    /// Drops the cached team-history rows of hidden notices (the cache keeps the text, not the code). True when any went.
    @discardableResult
    static func purgeHiddenHistory(from bot: Bot) -> Bool {
        let hidden = bot.messages.filter { $0.role == .system && $0.metadata["herdrTeamEntry"] != nil && isHiddenTeamHistoryText($0.content) }
        guard !hidden.isEmpty else { return false }
        bot.messages.removeAll { row in hidden.contains { $0 === row } }
        return true
    }

    private static let herdrWarningHistoryCodes: Set<String> = [
        "limit_rate", "limit_pair", "not_sent", "undelivered", "expired", "stopped",
        "job_completion_blocked", "checkin_unanswered", "promise_overdue", "context_rotation_result"
    ]

    /// Warning tone for server-emitted team history notices that report a refusal, limit, timeout, or failure
    /// so `MessageView` renders a warning icon instead of a checkmark.
    static func herdrTeamHistoryTone(kind: String, code: String?, text: String) -> String? {
        guard kind != "said", kind != "person" else { return nil }
        if let code, herdrWarningHistoryCodes.contains(code) { return "warning" }
        if text.contains("was not sent:") || text.contains("was not sent.") || text.contains("could not be delivered") || text.contains("was not sent either") {
            return "warning"
        }
        return nil
    }
}

/// The server's templates and their models, read once for all the bots of one write.
private final class TeamCatalogue {
    let client: HerdrClient
    let workspace: HerdrClient.Workspace
    var offered: [String: [HerdrClient.Template.Model]] = [:]

    init(client: HerdrClient) async throws {
        self.client = client
        workspace = try await client.workspace()
    }

    /// The model a choice left to the app starts on, from the same catalogue as an ordinary chat launch; nil for a
    /// model the person named, or a template that takes none.
    func resolve(_ model: String, template name: String) async throws -> String? {
        guard model == HerdrModelChoice.recommended || model.isEmpty,
              let template = workspace.templates.first(where: { $0.error == nil && (name.isEmpty || $0.name == name) }), template.takesModel else { return nil }
        if offered[template.name] == nil { offered[template.name] = try await client.models(for: template) }
        let choices = offered[template.name] ?? []
        return model == HerdrModelChoice.recommended
            ? HerdrModelChoice.suggested(program: template.modelAgent ?? template.programName, offered: choices)?.id ?? "@provider-default"
            : HerdrClient.defaultModel(offered: choices) ?? "@provider-default"
    }
}
