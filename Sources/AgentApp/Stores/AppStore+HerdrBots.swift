import CryptoKit
import Foundation

/// Bots that create bots. Each server's main bot is its first non-archived Herdr bot with `canManageBots` on
/// (`setCanManageBots` keeps it to one bot per server). On Herdr a bot
/// is only this app's record, so the main bot does nothing on the server: it asks in its reply (`HerdrBotRequest`).
/// A request it marked "decided" is created at once; any other waits above the composer for Create or Dismiss, and so
/// does every request while the main bot's "Ask me before creating bots" is on. Every other bot asks the main bot
/// (`HerdrBotRelay`): the app passes the request into the main bot's chat and its answer back.
extension AppStore {
    /// How the main bot asks, with the avatar words the app can draw; `…Asking` for a main bot whose person confirms
    /// every bot. Sent to the agent by `HerdrBackend`.
    static let herdrCreationNote = HerdrBotRequest.note(shapes: AvatarShape.grok, colours: AvatarColour.allCases.map(\.rawValue))
    static let herdrCreationNoteAsking = HerdrBotRequest.note(shapes: AvatarShape.grok, colours: AvatarColour.allCases.map(\.rawValue), asksFirst: true)
    /// `UserDefaults`: the requests already created or dismissed, as `<message id>#<name>`, newest last.
    static let herdrHandledRequestsKey = "herdrBotRequestsHandled", herdrHandledRequestsKept = 200
    /// `UserDefaults`: bots a main bot created on its own decision that the person has neither kept nor removed, as
    /// `<main bot id>#<new bot id>`, newest last.
    static let herdrUnaskedBotsKey = "herdrBotsCreatedUnasked", herdrUnaskedBotsKept = 20

    // MARK: The main bot

    /// Makes `bot` its server's main bot (and takes the role from any other bot there), or takes the role from it.
    func setCanManageBots(_ bot: Bot, _ on: Bool) {
        updateMainRole(of: bot, enabled: on)
        objectWillChange.send()
        save()
    }

    /// Change the flags together so the editor can include them in its atomic profile write.
    func updateMainRole(of bot: Bot, enabled on: Bool) {
        guard on else {
            for other in duplicateHerdrMainBots(of: bot) { other.canManageBots = false }
            bot.canManageBots = false
            return
        }
        guard bot.backend == .herdr, !bot.isReadOnlyArchive, !bot.isDemo, bots.contains(where: { $0 === bot }) else { return }
        let target = connection(of: bot)
        for other in bots where other.id != bot.id && other.canManageBots && connection(of: other) == target { other.canManageBots = false }
        bot.canManageBots = true
    }

    /// A small line in a bot's chat: app-only, never sent to the agent (`AppOnlyLine`).
    func notice(_ text: String, in bot: Bot, tone: String? = nil) {
        bot.messages.append(AppOnlyLine.line(text, tone: tone)); objectWillChange.send(); save()
    }

    /// `bot` is its server's main bot.
    func createsHerdrBots(_ bot: Bot) -> Bool {
        bot.canManageBots && herdrMainBot(on: herdrServer(for: bot)) === bot
    }

    func flaggedHerdrBots(on server: HerdrServer) -> LazyFilterSequence<[Bot]> {
        bots.lazy.filter { $0.canManageBots && $0.backend == .herdr && !$0.isReadOnlyArchive && !$0.isDemo && self.herdrServer(for: $0).id == server.id }
    }

    func herdrMainBot(on server: HerdrServer) -> Bot? { flaggedHerdrBots(on: server).first }

    /// Extra flags in older stores that would become active if this bot gave up its role.
    func duplicateHerdrMainBots(of bot: Bot) -> [Bot] {
        guard createsHerdrBots(bot) else { return [] }
        return Array(flaggedHerdrBots(on: herdrServer(for: bot)).dropFirst())
    }

    /// "Main bot of This Mac" for a server's main bot, which wears a star (`HerdrMainBotStar`); nil for every other bot.
    func herdrMainBotLabel(_ bot: Bot) -> String? {
        guard SampleWorkspace.isCoordinator(bot) || createsHerdrBots(bot) else { return nil }
        return "Main bot of \(herdrServer(for: bot).name)"
    }

    /// Stores whether this main bot needs the user's confirmation before it creates a bot.
    static func herdrAsksFirstKey(_ botID: UUID) -> String { "herdrAsksFirst.\(botID.uuidString.lowercased())" }
    func herdrAsksFirst(_ bot: Bot) -> Bool { defaults.bool(forKey: Self.herdrAsksFirstKey(bot.id)) }
    func setHerdrAsksFirst(_ on: Bool, for bot: Bot) { defaults.set(on, forKey: Self.herdrAsksFirstKey(bot.id)); objectWillChange.send() }

    // MARK: Requests waiting for the person

    /// One request waiting for the person's answer. `taken`: a Herdr bot with that name is already on the server.
    /// `askerID`: the bot whose passed-on request the main bot was answering.
    typealias PendingHerdrBot = HerdrCreationProposal

    /// The requests in the main bot's newest finished reply that were neither created nor dismissed. An older reply's
    /// requests are no longer offered once the bot has answered again, except those it made for another bot, which
    /// stay until the person answers. Flagged roles also stay available across turns and launches.
    func pendingHerdrBots(for bot: Bot) -> [PendingHerdrBot] {
        guard createsHerdrBots(bot) else { return [] }
        let key = pendingHerdrBotsKey(for: bot), generation = lookupCaches.settingsGeneration
        if let kept = lookupCaches.pendingBots[bot.id], kept.key == key, kept.generation == generation,
           kept.reviews == bot.pendingRoleReviews { return kept.value }
        lookupCaches.pendingBotBuilds += 1
        let value = workOutPendingHerdrBots(for: bot)
        lookupCaches.pendingBots[bot.id] = .init(key: key, generation: generation, reviews: bot.pendingRoleReviews, value: value)
        return value
    }

    /// Everything `workOutPendingHerdrBots` reads besides the settings and the roles kept for review: the chat's
    /// rows (and, for its newest 60, their state, text and metadata), the bots that could hold a requested name or the
    /// main role, whether the bot answers now and the requests being settled.
    private func pendingHerdrBotsKey(for bot: Bot) -> Int {
        var hasher = Hasher()
        hasher.combine(ObjectIdentifier(bot)); hasher.combine(bot.historyRevision); hasher.combine(isIdle(bot))
        hasher.combine(herdrSettling)
        hasher.combine(bots.count)
        for other in bots {
            hasher.combine(ObjectIdentifier(other)); hasher.combine(other.name); hasher.combine(other.backend)
            hasher.combine(other.canManageBots); hasher.combine(other.isReadOnlyArchive); hasher.combine(other.isDemo)
            hasher.combine(other.sampleRole != nil)
        }
        let tail = bot.messages.suffix(60)
        let multipartTurns = Set(tail.compactMap { row -> String? in
            guard row.role == .assistant, row.metadata[TurnKey.part] != nil, row.metadata[TurnKey.part] != "1" else { return nil }
            return TurnReplyText.turnID(of: row)
        })
        if !multipartTurns.isEmpty {
            let earlierCount = bot.messages.count - tail.count
            for row in bot.messages.prefix(earlierCount) where row.role == .assistant {
                guard let id = TurnReplyText.turnID(of: row), multipartTurns.contains(id) else { continue }
                hasher.combine(ObjectIdentifier(row)); hasher.combine(row.isStreaming); hasher.combine(row.content)
                hasher.combine(row.presentation); hasher.combine(row.metadata)
            }
        }
        for row in tail {
            hasher.combine(ObjectIdentifier(row)); hasher.combine(row.isStreaming); hasher.combine(row.content)
            hasher.combine(row.presentation); hasher.combine(row.metadata)
        }
        return hasher.finalize()
    }

    private func workOutPendingHerdrBots(for bot: Bot) -> [PendingHerdrBot] {
        guard createsHerdrBots(bot) else { return [] }
        var seenTurns: Set<String> = []
        let replies = bot.messages.suffix(60).reversed().filter { row in
            guard row.role == .assistant, row.presentation == .text else { return false }
            if let id = TurnReplyText.turnID(of: row), !seenTurns.insert(id).inserted { return false }
            return !row.isStreaming
        }.reversed()
        let names = Set(herdrBots(on: herdrServer(for: bot)).map { $0.name.lowercased() })
        let saved = bot.pendingRoleReviews.map { proposal in
            var current = proposal
            current.taken = names.contains(proposal.request.name.lowercased())
            return current
        }
        let savedIDs = Set(saved.map(\.id))
        let protectedNames = Set(saved.map { $0.request.name.lowercased() })
        let newest = replies.last
        let recent = replies.flatMap { reply -> [PendingHerdrBot] in
            let asker = herdrPassedOnRequest(answeredBy: reply, in: bot)?.metadata[HerdrBotRelay.Key.asker].flatMap(UUID.init(uuidString:))
            guard reply === newest ? isIdle(bot) || asker != nil : asker != nil else { return [] }
            return herdrRequests(in: reply, of: bot, askerID: asker).filter { proposal in
                !savedIDs.contains(proposal.id) && (proposal.request.reviewReason != nil || !protectedNames.contains(proposal.request.name.lowercased()))
            }
        }
        return (saved + recent).filter { !herdrSettling.contains($0.id) }
    }

    /// The unhandled requests of one reply.
    func herdrRequests(in reply: ChatMessage, of bot: Bot, askerID: UUID? = nil) -> [PendingHerdrBot] {
        let handled = Set(defaults.stringArray(forKey: Self.herdrHandledRequestsKey) ?? [])
        let names = Set(herdrBots(on: herdrServer(for: bot)).map { $0.name.lowercased() })
        return HerdrBotRequest.requests(in: TurnReplyText.complete(reply, in: bot)).compactMap { request in
            let id = Self.herdrRequestID(reply.id, request)
            return handled.contains(id) || reply.metadata["roleReview." + request.name.lowercased()] != nil ? nil : PendingHerdrBot(id: id, request: request, taken: names.contains(request.name.lowercased()), askerID: askerID)
        }
    }

    static func herdrRequestID(_ messageID: UUID, _ request: HerdrBotRequest) -> String { "\(messageID.uuidString.lowercased())#\(request.name.lowercased())" }

    /// The request is settled (created, dismissed, or its name is taken): it is not offered again.
    func dismissHerdrBot(_ pending: PendingHerdrBot, manager: Bot) {
        manager.pendingRoleReviews.removeAll { $0.id == pending.id }
        if pending.request.reviewReason != nil,
           let reply = manager.messages.last(where: { Self.herdrRequestID($0.id, pending.request) == pending.id }) {
            reply.metadata["roleReview." + pending.request.name.lowercased()] = "resolved"
        }
        markHerdrRequestHandled(pending.id)
    }

    func markHerdrRequestHandled(_ id: String) {
        let handled = (defaults.stringArray(forKey: Self.herdrHandledRequestsKey) ?? []).filter { $0 != id } + [id]
        defaults.set(Array(handled.suffix(Self.herdrHandledRequestsKept)), forKey: Self.herdrHandledRequestsKey)
        objectWillChange.send()
    }

    /// The person pressed Dismiss. A bot that asked for this one is told.
    func refuseHerdrBot(_ pending: PendingHerdrBot, manager: Bot) {
        guard !herdrReviewCreating.contains(pending.id),
              pendingHerdrBots(for: manager).contains(where: { $0.id == pending.id }) else { return }
        dismissHerdrBot(pending, manager: manager)
        recordProposalDecision("Proposal dismissed", pending: pending, manager: manager, server: herdrServer(for: manager))
        tellHerdrAsker(of: pending, HerdrBotRelay.decision(pending.taken ? .taken(pending.request.name) : .dismissed(pending.request.name), main: manager.name))
        reportProposal(pending, manager: manager, created: nil, byPerson: true)
    }

    /// Synchronous creation cannot confirm a sensitive role with the server.
    @discardableResult func createHerdrBot(_ pending: PendingHerdrBot, manager: Bot, templates: [HerdrClient.Template] = [],
                                           offered: [HerdrClient.Template.Model] = [], byPerson: Bool = true, confirmedRoleID: UUID? = nil) -> Bot? {
        finishHerdrBot(pending, manager: manager, templates: templates, offered: offered, byPerson: byPerson,
                       confirmedRoleID: confirmedRoleID, reviewed: nil)
    }

    /// Constructed only after the server acknowledges the guard for this ID and exact template.
    private struct ConfirmedReview {
        let proposal: PendingHerdrBot
        let runtime: HerdrReviewedRuntime
        let id: UUID
        let binding: HerdrClient.BotAgentSettings.ReviewedRole
    }

    private func finishHerdrBot(_ pending: PendingHerdrBot, manager: Bot, templates: [HerdrClient.Template],
                                offered: [HerdrClient.Template.Model], byPerson: Bool, confirmedRoleID: UUID?,
                                reviewed: ConfirmedReview?) -> Bot? {
        let handled = defaults.stringArray(forKey: Self.herdrHandledRequestsKey) ?? []
        guard createsHerdrBots(manager), !handled.contains(pending.id) else { return nil }
        if hasRoleReview(for: pending, manager: manager) { return nil }
        if !byPerson, !mayCreateWithoutReview(pending, manager: manager) { return nil }
        if pending.request.reviewReason != nil {
            guard byPerson, let reviewed, reviewed.proposal == pending, reviewed.runtime.server == herdrServer(for: manager),
                  reviewed.runtime.template.supportsToolReview == true, confirmedRoleID == nil,
                  pendingHerdrBots(for: manager).contains(pending) else { return nil }
        }
        guard !pending.taken else { dismissHerdrBot(pending, manager: manager); return nil }
        let request = pending.request, server = herdrServer(for: manager)
        guard !herdrBots(on: server).contains(where: { $0.name.caseInsensitiveCompare(request.name) == .orderedSame }) else {
            dismissHerdrBot(pending, manager: manager)
            return nil
        }
        let proposed = HerdrBotRequest.template(for: request.runtime, in: templates)
        let template = reviewed?.runtime.template ?? proposed
        let inherited = HerdrAgentReading.template(own: herdrTemplate(for: manager), shared: nil, in: templates).template
        let effective = template ?? inherited
        if request.documentReadOnly == true && (effective?.supportsDocumentReview != true || confirmedRoleID == nil || reviewed != nil) { return nil }
        if let cents = request.sessionCapCents {
            guard cents > 0, confirmedRoleID != nil, effective?.supportsSessionCap == true,
                  reviewed == nil else { return nil }
        }
        if let runtime = request.runtime, HerdrRetiredProgram.named(runtime) {
            dismissHerdrBot(pending, manager: manager)
            notice(HerdrRetiredProgram.refusal, in: manager)
            return nil
        }
        if let runtime = request.runtime, template == nil {
            presentError("Couldn’t find the requested agent \(runtime) on \(server.name). Check its setup or ask for another agent.", reason: .setup, bot: manager)
            return nil
        }
        var model = HerdrModelChoice.recommended
        let requestedModel = reviewed == nil ? request.model : reviewed?.runtime.model
        if let requested = requestedModel {
            if let listed = offered.first(where: { $0.id == requested }) {
                model = listed.id
            } else if effective?.modelAgent == "OpenCode", let id = HerdrModelChoice.apiModelID(requested) {
                model = id
            } else {
                presentError("Couldn’t confirm model \(requested) on \(server.name). Choose a listed model or ask for Recommended.", reason: .setup, bot: manager)
                return nil
            }
        }
        let bot = Bot(id: reviewed?.id ?? confirmedRoleID ?? UUID(), name: request.name, title: "Created by \(manager.name)", persona: request.instructions.isEmpty ? Bot.defaultPersona : request.instructions, backend: .herdr)
        bot.documentReadOnly = request.documentReadOnly == true
        bot.sessionCapCents = request.sessionCapCents
        if let reviewed {
            bot.requiresToolReview = true
            bot.reviewedRole = reviewed.binding
        }
        // The words the request has are kept; what it leaves out is one no other bot has.
        bot.avatarMark = unusedAvatar(seed: bot.avatarSeed, shape: request.shape, colour: request.colour)
        bots.append(bot)
        setHerdrServer(server.id, for: bot)
        setHerdrTemplate(template?.name ?? herdrTemplate(for: manager) ?? "", for: bot)
        setHerdrModel(model, for: bot)
        if reviewed != nil && persistenceEnabled {
            do {
                try writeStore()
            } catch {
                bots.removeAll { $0 === bot }
                defaults.removeObject(forKey: HerdrServer.botKey(bot.id))
                defaults.removeObject(forKey: HerdrBackend.botTemplateKey(bot.id))
                defaults.removeObject(forKey: HerdrBackend.botModelKey(bot.id))
                lookupCaches.forgetServers()
                presentError("Couldn’t save this reviewed role. Try again to recover the existing registration.", reason: .setup, bot: manager)
                return nil
            }
        }
        plantMission(request.mission, for: bot, chief: byPerson ? nil : manager.id, reason: byPerson ? nil : request.missionReason)
        let staleReviews = manager.pendingRoleReviews.filter {
            $0.id != pending.id && $0.request.name.caseInsensitiveCompare(request.name) == .orderedSame
        }
        for stale in staleReviews {
            dismissHerdrBot(stale, manager: manager)
        }
        dismissHerdrBot(pending, manager: manager)
        notice(AppOnlyLine.created.render(manager.name, bot.name), in: manager)
        return bot
    }

    /// Re-read the offer the person saw. A changed runtime requires a fresh decision.
    @discardableResult func acceptHerdrBot(_ pending: PendingHerdrBot, manager: Bot, byPerson: Bool = true,
                                           reviewedRuntime selected: HerdrReviewedRuntime? = nil) async -> Bot? {
        let sensitive = pending.request.reviewReason != nil
        if sensitive && !herdrReviewCreating.insert(pending.id).inserted { return nil }
        defer { if sensitive { herdrReviewCreating.remove(pending.id) } }
        var templates: [HerdrClient.Template] = [], offered: [HerdrClient.Template.Model] = []
        let server = herdrServer(for: manager)
        var confirmedRoleID: UUID?
        var reviewed: ConfirmedReview?
        let readOnly = pending.request.documentReadOnly == true
        let cap = pending.request.sessionCapCents
        if sensitive {
            guard byPerson, !pending.taken, pendingHerdrBots(for: manager).contains(pending) else { return nil }
            do {
                guard let selected, selected.server == server,
                      let current = reviewedRuntime(for: pending.request, manager: manager, in: try await reviewedRuntimes(on: server)),
                      current == selected else {
                    throw BackendError.unavailable("The selected review runtime is unavailable or has changed. Check availability again.")
                }
                let client = try herdrClient(for: server)
                if let model = current.model {
                    offered = (try? await client.models(for: current.template)) ?? current.template.models ?? []
                    guard offered.contains(where: { $0.id == model }) else {
                        throw BackendError.unavailable("The workspace could not confirm the requested model on the reviewed runtime.")
                    }
                }
                guard server == herdrServer(for: manager), pendingHerdrBots(for: manager).contains(pending) else { return nil }
                // Retry a lost acknowledgement with the same bot ID.
                let digest = SHA256.hash(data: Data(("swarmhub-reviewed-bot:" + pending.id).utf8))
                let id = digest.withUnsafeBytes { UUID(uuid: $0.loadUnaligned(as: uuid_t.self)) }
                guard let binding = current.binding(for: id) else {
                    throw BackendError.unavailable("The workspace could not identify the approved template command.")
                }
                try await client.confirmToolReview(binding)
                guard server == herdrServer(for: manager), pendingHerdrBots(for: manager).contains(pending) else { return nil }
                try await client.registerReviewedBot(binding, name: pending.request.name,
                                                     agentName: HerdrBackend.agentName(botName: pending.request.name, botID: id))
                reviewed = ConfirmedReview(proposal: pending, runtime: current, id: id, binding: binding)
                templates = [current.template]
            } catch {
                presentError("Couldn’t create this sensitive role on \(server.name). \(error.localizedDescription)", reason: .setup, bot: manager)
                return nil
            }
        } else if readOnly || cap != nil || pending.request.runtime != nil || pending.request.model != nil {
            do {
                let client = try herdrClient(for: server)
                templates = try await client.workspace().templates.filter { $0.error == nil }
                let inherited = HerdrAgentReading.template(own: herdrTemplate(for: manager), shared: nil, in: templates).template
                let proposed = HerdrBotRequest.template(for: pending.request.runtime, in: templates) ?? inherited
                if readOnly || cap != nil {
                    let digest = SHA256.hash(data: Data(("swarmhub-capped-bot:" + pending.id).utf8))
                    let id = digest.withUnsafeBytes { UUID(uuid: $0.loadUnaligned(as: uuid_t.self)) }
                    if readOnly {
                        guard proposed?.supportsDocumentReview == true,
                              try await client.enableDocumentReview(for: id).documentReadOnly == true else { throw HerdrMoveError.documentReviewUnavailable }
                    }
                    if let cap {
                        guard cap > 0, proposed?.supportsSessionCap == true,
                              try await client.setSessionCap(cap, for: id).sessionCapCents == cap else { throw HerdrMoveError.sessionCapUnavailable }
                    }
                    confirmedRoleID = id
                }
                if let template = proposed, pending.request.model != nil {
                    offered = (try? await client.models(for: template)) ?? template.models ?? []
                }
            } catch {
                if readOnly {
                    presentError("Couldn’t set up the read-only role on \(server.name). \(error.localizedDescription)", reason: .setup, bot: manager)
                    return nil
                }
                if cap != nil {
                    presentError("Couldn’t set the session limit on \(server.name). \(error.localizedDescription)", reason: .setup, bot: manager)
                    return nil
                }
            }
        }
        guard server == herdrServer(for: manager) else { return nil }
        let bot = finishHerdrBot(pending, manager: manager, templates: templates, offered: offered, byPerson: byPerson,
                                 confirmedRoleID: confirmedRoleID, reviewed: reviewed)
        if byPerson, let bot {
            tellHerdrAsker(of: pending, HerdrBotRelay.decision(.created(bot.name), main: manager.name))
            recordProposalDecision("Bot created", pending: pending, manager: manager, server: server)
        }
        // A bot the main bot decided on itself is reported only for its brief; it knows the bot exists.
        if let bot, byPerson || pending.request.initialBrief != nil {
            reportProposal(pending, manager: manager, created: bot, byPerson: byPerson)
        }
        return bot
    }

    private func recordProposalDecision(_ outcome: String, pending: PendingHerdrBot, manager: Bot, server: HerdrServer) {
        if let source = manager.messages.first(where: { $0.id == pending.messageID }) {
            source.metadata[HerdrCreationProposal.decisionKey + pending.request.name] = outcome
        }
        recordInboxDecision(for: manager, server: server, subject: pending.request.name, outcome: outcome)
    }

    // MARK: Bots the main bot created on its own decision

    /// The bots `manager` created unasked that the person has neither kept nor removed, newest last.
    func herdrUnaskedBots(of manager: Bot) -> [Bot] {
        let lead = manager.id.uuidString.lowercased() + "#"
        return (defaults.stringArray(forKey: Self.herdrUnaskedBotsKey) ?? []).compactMap { entry in
            guard entry.hasPrefix(lead) else { return nil }
            return bots.first { $0.id.uuidString.lowercased() == entry.dropFirst(lead.count) }
        }
    }

    /// Notes that `manager` created `bot` unasked, or (nil) that the person has settled it.
    func setHerdrUnasked(_ bot: Bot, by manager: Bot?) {
        let tail = "#" + bot.id.uuidString.lowercased()
        var entries = (defaults.stringArray(forKey: Self.herdrUnaskedBotsKey) ?? []).filter { !$0.hasSuffix(tail) }
        if let manager { entries.append(manager.id.uuidString.lowercased() + tail) }
        defaults.set(Array(entries.suffix(Self.herdrUnaskedBotsKept)), forKey: Self.herdrUnaskedBotsKey)
        objectWillChange.send()
    }

    /// The person is fine with the bot: it is no longer offered for removal.
    func keepHerdrBot(_ bot: Bot) { setHerdrUnasked(bot, by: nil) }

    /// The person does not want the bot the main bot created: it is deleted like any bot.
    func removeHerdrBot(_ bot: Bot, createdBy manager: Bot) {
        setHerdrUnasked(bot, by: nil)
        let name = bot.name
        delete(bot)
        notice(AppOnlyLine.botRemoved.render(name, manager.name), in: manager)
    }

    // MARK: When a reply ends

    /// A local reply keeps its original trigger even when later receipts or queued relays precede its continuation.
    func herdrTriggers(of reply: ChatMessage, in bot: Bot) -> [ChatMessage] {
        if let trigger = reply.metadata[TurnKey.forUser] {
            return bot.messages.first { $0.role == .user && $0.id.uuidString == trigger }.map { [$0] } ?? []
        }
        guard reply.metadata["herdrTeamEntry"] == nil else { return [] }
        // Older local turns have no explicit trigger.
        guard let index = bot.messages.firstIndex(where: { $0.id == reply.id }) else { return [] }
        let before = bot.messages[..<index]
        let start = before.lastIndex { $0.role == .assistant && $0.presentation == .text }.map { $0 + 1 } ?? before.startIndex
        return before[start...].filter { $0.role == .user }
    }

    /// The passed-on request this reply of the main bot answers, if it answers one.
    func herdrPassedOnRequest(answeredBy reply: ChatMessage, in bot: Bot) -> ChatMessage? {
        herdrTriggers(of: reply, in: bot).first { $0.metadata[HerdrBotRelay.Key.kind] == HerdrBotRelay.request }
    }

    /// Called when a Herdr bot's turn in its own chat ends. The main bot's reply is settled (bots it decided are
    /// created, and a bot that asked is told the outcome); another bot's requests are passed on to the main bot,
    /// unless the reply answers a message the app itself passed on.
    func herdrReplyEnded(_ reply: ChatMessage, from bot: Bot, finished: Bool) {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return }
        // An agent that answered is running; one whose turn failed is read again before the header says anything.
        herdrReadiness[bot.id] = finished ? .ready : nil
        let triggers = herdrTriggers(of: reply, in: bot)
        // What it wrote to other bots is delivered, and its answer to another bot's message goes back (`AppStore+HerdrMessages.swift`).
        let text = TurnReplyText.complete(reply, in: bot)
        let managed = bridgeCoordinates(bot)
        if !managed || triggers.contains(where: { $0.metadata[Self.groupHandoffSourceKey] != nil || $0.metadata[Self.groupHandoffReturnKey] != nil }) {
            herdrMessagesEnded(text, from: bot, triggers: triggers, finished: finished, passOutgoing: !managed, summary: reply.runSummary)
        }
        guard !bot.documentReadOnly else { return }
        if createsHerdrBots(bot) {
            let request = triggers.first { $0.metadata[HerdrBotRelay.Key.kind] == HerdrBotRelay.request }
            guard finished else {
                // The asking bot is not sent a message for this: its person reads the line and may ask again.
                if let asker = herdrAsker(of: request) { notice(AppOnlyLine.botAskUnanswered.render(bot.name, asker.name, asker.name), in: asker) }
                return
            }
            // A change of the bots' models it asks for is applied or left for the person (`AppStore+HerdrModels.swift`).
            let models = herdrModelRequests(in: reply, of: bot)
            if !models.isEmpty {
                herdrSettling.formUnion(models.map(\.id))
                Task { await settleHerdrModels(models, main: bot, triggers: triggers) }
            }
            let waiting = herdrRequests(in: reply, of: bot, askerID: herdrAsker(of: request)?.id)
            let existing = Set(bot.pendingRoleReviews.map(\.id))
            let reviews = waiting.filter { ($0.request.reviewReason != nil || $0.request.sessionCapCents != nil || $0.request.documentReadOnly == true) && !existing.contains($0.id) }
            if !reviews.isEmpty { bot.pendingRoleReviews += reviews; save() }
            herdrSettling.formUnion(waiting.map(\.id))
            Task { await settleHerdrReply(text, main: bot, waiting: waiting, request: request) }
        } else if !managed, finished, triggers.allSatisfy({ HerdrBotRelay.mayAsk(replyingTo: $0.metadata) }) {
            passOnHerdrAsks(HerdrBotAsk.asks(in: text), from: bot)
        }
    }

    private func herdrAsker(of request: ChatMessage?) -> Bot? {
        request?.metadata[HerdrBotRelay.Key.asker].flatMap(UUID.init(uuidString:)).flatMap { id in bots.first { $0.id == id && $0.backend == .herdr } }
    }

    /// True when `pending` is a `"decision":"decided"` bot creation without `review_reason` emitted in direct
    /// response to a person's own message (not a bot relay, goal/intro prompt, or unprompted follow-up reply).
    private func isDirectPersonDecidedCreation(_ pending: PendingHerdrBot, manager: Bot) -> Bool {
        guard pending.askerID == nil, pending.request.decided, pending.request.reviewReason == nil else { return false }
        guard !manager.pendingRoleReviews.contains(where: {
            $0.request.name.caseInsensitiveCompare(pending.request.name) == .orderedSame
        }) else {
            return false
        }
        guard let messageID = pending.messageID,
              let source = manager.messages.last(where: { $0.id == messageID }) else { return false }
        if herdrRequests(in: source, of: manager).contains(where: { $0.id == pending.id && $0.request.reviewReason != nil }) {
            return false
        }
        if herdrTriggers(of: source, in: manager).contains(where: { !isAppWritten($0) }) { return true }
        if let replyToID = source.replyToID,
           let user = manager.messages.last(where: { $0.id == replyToID && $0.role == .user }),
           !isAppWritten(user) {
            return true
        }
        return false
    }

    private func hasRoleReview(for pending: PendingHerdrBot, manager: Bot) -> Bool {
        // A replayed card can precede persistence of its review. Its source reply is authoritative.
        if pending.request.reviewReason == nil, let source = manager.messages.last(where: { $0.id == pending.messageID }),
           herdrRequests(in: source, of: manager).contains(where: { $0.id == pending.id && $0.request.reviewReason != nil }) {
            return true
        }
        if isDirectPersonDecidedCreation(pending, manager: manager) {
            return false
        }
        return manager.pendingRoleReviews.contains { saved in
            guard saved.request.name.caseInsensitiveCompare(pending.request.name) == .orderedSame else { return false }
            if saved.request.reviewReason != nil && pending.request.reviewReason == nil { return true }
            if saved.request.documentReadOnly == true && pending.request.documentReadOnly != true { return true }
            guard let cap = saved.request.sessionCapCents else { return false }
            return pending.request.sessionCapCents.map { $0 > cap } ?? true
        }
    }

    private func mayCreateWithoutReview(_ pending: PendingHerdrBot, manager: Bot) -> Bool {
        pending.request.decided && pending.request.reviewReason == nil && pending.request.sessionCapCents != 0 && !herdrAsksFirst(manager) &&
            !hasRoleReview(for: pending, manager: manager) &&
            herdrAllowed(Self.herdrCreateTimesKey(manager.id), limit: HerdrBotRelay.createLimit)
    }

    /// The main bot's finished reply: each bot it decided is created now (unless its person confirms every bot, or it
    /// has created `HerdrBotRelay.createLimit` already within the window); the rest wait for the person. When the
    /// reply answers another bot's request, that bot is told what came of it.
    func settleHerdrReply(_ text: String, main: Bot, waiting: [PendingHerdrBot], request: ChatMessage?) async {
        defer { herdrSettling.subtract(waiting.map(\.id)); objectWillChange.send() }
        var outcomes: [HerdrBotRelay.Outcome] = []
        for pending in waiting {
            if pending.taken { dismissHerdrBot(pending, manager: main); outcomes.append(.taken(pending.request.name)); continue }
            guard mayCreateWithoutReview(pending, manager: main) else {
                outcomes.append(.waiting(pending.request.name)); continue
            }
            if let bot = await acceptHerdrBot(pending, manager: main, byPerson: false) {
                herdrCount(Self.herdrCreateTimesKey(main.id)); setHerdrUnasked(bot, by: main); outcomes.append(.created(bot.name))
            } else { outcomes.append(.waiting(pending.request.name)) }
        }
        guard let request, let asker = herdrAsker(of: request) else { save(); return }
        let asked = request.metadata[HerdrBotRelay.Key.name]
        let verdict = HerdrBotRelay.verdicts(in: text, visible: SwarmhubBlock.visibleText(text))
        outcomes += verdict.declines.map { .declined($0.name ?? asked, reason: $0.reason) }
        if outcomes.isEmpty, let words = verdict.words { outcomes.append(.answered(words.isEmpty ? "(nothing)" : words)) }
        herdrPassOn(HerdrBotRelay.answer(from: main.name, outcomes), to: asker, kind: HerdrBotRelay.outcome, asker: asker, name: asked)
        save()
    }

    /// Passes a bot's requests for new bots on to its server's main bot and says so in the asking bot's chat. With no
    /// main bot the asking bot is told, and the person reads what to do about it.
    func passOnHerdrAsks(_ asks: [HerdrBotAsk], from asker: Bot) {
        guard !asks.isEmpty else { return }
        let server = herdrServer(for: asker), times = Self.herdrAskTimesKey(asker.id)
        guard let main = herdrMainBot(on: server), main.id != asker.id else {
            notice(AppOnlyLine.botAskNoMain.render(asker.name, server.name), in: asker)
            if herdrAllowed(times, limit: HerdrBotRelay.askLimit) {
                herdrCount(times)
                herdrPassOn(HerdrBotRelay.noMain(asks[0]), to: asker, kind: HerdrBotRelay.outcome, asker: asker, name: asks[0].name)
            }
            return
        }
        for ask in asks {
            guard herdrAllowed(times, limit: HerdrBotRelay.askLimit) else {
                notice(AppOnlyLine.botAskTooMany.render(asker.name, ask.name, "\(HerdrBotRelay.askLimit)", "\(Int(HerdrBotRelay.window / 60))"), in: asker)
                continue
            }
            herdrCount(times)
            if herdrPassOn(HerdrBotRelay.request(from: asker.name, ask), to: main, kind: HerdrBotRelay.request, asker: asker, name: ask.name) {
                notice(AppOnlyLine.botAskPassedOn.render(asker.name, ask.name, main.name), in: asker)
            } else {
                notice(AppOnlyLine.botAskNotPassedOn.render(asker.name, ask.name, main.name), in: asker)
            }
        }
    }

    /// Tells the bot that asked for `pending` what the person decided.
    private func tellHerdrAsker(of pending: PendingHerdrBot, _ text: String) {
        guard let asker = pending.askerID.flatMap({ id in bots.first { $0.id == id && $0.backend == .herdr } }) else { return }
        herdrPassOn(text, to: asker, kind: HerdrBotRelay.outcome, asker: asker, name: pending.request.name)
    }

    /// Puts a message the person did not write into `bot`'s chat, marked as passed on, and has its agent answer it: at
    /// once when the bot is idle, otherwise as its next message when the running answer ends.
    /// `extra`: what else the message carries (an exchange between bots: `HerdrBotRelay.ExchangeKey`).
    @discardableResult func herdrPassOn(_ text: String, to bot: Bot, kind: String, asker: Bot, name: String?, extra: [String: String] = [:], attachments: [ChatAttachment] = []) -> Bool {
        guard !isSleeping(bot) else { return false }
        var metadata = extra.merging([HerdrBotRelay.Key.kind: kind, HerdrBotRelay.Key.asker: asker.id.uuidString.lowercased()]) { _, own in own }
        metadata[HerdrBotRelay.Key.name] = name
        if isIdle(bot) { return send(text: text, attachments: attachments, bot: bot, conversation: bot, replyToID: nil, waitWhenFull: true, metadata: metadata) }
        let message = ChatMessage(role: .user, content: text, metadata: metadata, attachments: attachments)
        bot.messages.append(message)
        return waitForTurn(message, in: bot, reason: TurnWaitCopy.afterAnswer)
    }

    /// The caption over a message the app passed on, so it does not read as the person's own.
    func herdrRelayCaption(_ message: ChatMessage) -> String? {
        guard message.role == .user, let kind = message.metadata[HerdrBotRelay.Key.kind] else { return nil }
        if let exchange = herdrExchangeCaption(message) { return exchange }
        // The outcome is written to the asking bot ("the bot you asked for now exists"), so the caption says who was told.
        guard kind == HerdrBotRelay.request else {
            let told = bots.first { bot in bot.messages.contains { $0 === message } }?.name
            return told.map { "\(AppConstants.name) told \($0)" } ?? "About the bot it asked for"
        }
        let asker = message.metadata[HerdrBotRelay.Key.asker].flatMap(UUID.init(uuidString:)).flatMap { id in bots.first { $0.id == id }?.name }
        return "\(asker ?? "Another bot") asks for a new bot"
    }

    /// A message the app put into a chat for the agent, as the chat shows it: who it is from, in a few words, and
    /// only the part that is someone's words (`HerdrPassedOn`). nil for what the person wrote. `id` is the message's,
    /// which is what the chat remembers an unfolded card by.
    struct PassedOnRow { let id: UUID; let title: String; let sender: Bot?; let shown: HerdrPassedOn }
    func herdrPassedOnRow(_ message: ChatMessage) -> PassedOnRow? {
        if let sent = herdrSentRow(message) { return sent }
        guard let title = herdrRelayCaption(message), let kind = message.metadata[HerdrBotRelay.Key.kind] else { return nil }
        // The bot whose words these are: the one that asked or wrote, or the one whose answer came back.
        let key = kind == HerdrBotRelay.answer ? HerdrBotRelay.ExchangeKey.from : HerdrBotRelay.Key.asker
        let sender = kind == HerdrBotRelay.request || kind == HerdrBotRelay.message || kind == HerdrBotRelay.answer
            ? message.metadata[key].flatMap { id in bots.first { $0.id.uuidString.lowercased() == id.lowercased() } } : nil
        return PassedOnRow(id: message.id, title: title, sender: sender, shown: HerdrPassedOn(message.content))
    }

    /// The other side of a message between bots, in the chat of the bot that wrote it: the app's line "Infra wrote
    /// to Jarvis: “…”" as the same kind of card, in the writer's own colour. The line is read as it was stored, so
    /// lines written by an older version fold too.
    func herdrSentRow(_ message: ChatMessage) -> PassedOnRow? {
        guard message.role == .system, message.metadata[AppOnlyLine.key] != nil,
              let parts = HerdrMessageLine.sent.values(in: message.content), parts.count == 3 else { return nil }
        return PassedOnRow(id: message.id, title: HerdrMessageLine.sentTitle(to: parts[1]), sender: bots.first { $0.name == parts[0] }, shown: HerdrPassedOn(words: parts[2]))
    }

    /// The person did not write this row: the app did, for the agent (a passed-on message, or the note that starts
    /// the main bot's introduction).
    func isAppWritten(_ message: ChatMessage) -> Bool {
        message.role == .user && (message.metadata[GoalKey.attempt] != nil || message.metadata[HerdrBotRelay.Key.kind] != nil || message.metadata[HerdrIntro.Key.kind] != nil)
    }

    // MARK: How often

    static func herdrAskTimesKey(_ botID: UUID) -> String { "herdrBotAsks.\(botID.uuidString.lowercased())" }
    static func herdrCreateTimesKey(_ botID: UUID) -> String { "herdrBotCreations.\(botID.uuidString.lowercased())" }

    private func herdrTimes(_ key: String) -> [Double] { (defaults.array(forKey: key) as? [Double]) ?? [] }
    func herdrAllowed(_ key: String, limit: Int) -> Bool { HerdrBotRelay.allowed(herdrTimes(key), limit: limit, now: now().timeIntervalSinceReferenceDate) }
    func herdrCount(_ key: String) {
        let moment = now().timeIntervalSinceReferenceDate
        defaults.set(HerdrBotRelay.recent(herdrTimes(key), now: moment) + [moment], forKey: key)
    }
}
