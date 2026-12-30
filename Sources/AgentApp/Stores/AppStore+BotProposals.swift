import Foundation

/// What the person decided about a bot the main bot proposed, on its way to the server
/// (`POST /api/bots/{id}/proposals/decision`). The server hands the new bot its first brief and wakes the main bot;
/// without that nobody tells the new bot what to do.
struct PendingProposalDecision: Codable, Equatable {
    /// The proposal's id: the server acts once for each.
    let id: String
    let manager: UUID
    let name: String
    /// nil when the person dismissed the proposal.
    var bot: UUID?
    var brief: String?
    var byPerson = true

    var body: [String: Any] {
        var body: [String: Any] = ["proposal": id, "name": name, "outcome": bot == nil ? "declined" : "created", "by_person": byPerson]
        if let bot {
            body["bot"] = bot.uuidString.lowercased()
            if let brief { body["initial_brief"] = brief }
        }
        return body
    }
}

extension AppStore {
    static let pendingProposalDecisionsKey = "herdrPendingProposalDecisions"

    /// Kept until the server has them, so that quitting right after Create loses nothing.
    var pendingProposalDecisions: [PendingProposalDecision] {
        get {
            defaults.data(forKey: Self.pendingProposalDecisionsKey)
                .flatMap { try? JSONDecoder().decode([PendingProposalDecision].self, from: $0) } ?? []
        }
        set {
            if newValue.isEmpty { defaults.removeObject(forKey: Self.pendingProposalDecisionsKey) }
            else if let data = try? JSONEncoder().encode(newValue) { defaults.set(data, forKey: Self.pendingProposalDecisionsKey) }
        }
    }

    /// Sent at once; what does not get through stays for the next team sync.
    func reportProposal(_ pending: PendingHerdrBot, manager: Bot, created bot: Bot?, byPerson: Bool) {
        guard !pendingProposalDecisions.contains(where: { $0.id == pending.id }) else { return }
        pendingProposalDecisions.append(PendingProposalDecision(
            id: pending.id, manager: manager.id, name: pending.request.name, bot: bot?.id,
            brief: bot == nil ? nil : pending.request.initialBrief, byPerson: byPerson
        ))
        guard launchWorkEnabled, persistenceEnabled else { return }
        let server = herdrServer(for: manager)
        Task { [weak self] in await self?.sendProposalDecisions(to: server) }
    }

    /// Registers the new bot first: the server refuses a decision about a bot it does not know.
    private func sendProposalDecisions(to server: HerdrServer) async {
        guard let coordinated = try? await ensureTeam(server) else { return }
        await deliverProposalDecisions(on: server, coordinated: coordinated)
    }

    private func dropProposalDecision(_ id: String) { pendingProposalDecisions.removeAll { $0.id == id } }

    /// `coordinated`: the server keeps the bots and passes on their messages. Otherwise the app does, as before.
    func deliverProposalDecisions(on server: HerdrServer, coordinated: Bool) async {
        for decision in pendingProposalDecisions where !proposalDeliveries.contains(decision.id) {
            // Another delivery may have settled this one while an earlier one was on its way.
            guard pendingProposalDecisions.contains(where: { $0.id == decision.id }) else { continue }
            guard let manager = bots.first(where: { $0.id == decision.manager }),
                  decision.bot == nil || bots.contains(where: { $0.id == decision.bot }) else {
                // The main bot or the new bot was deleted meanwhile.
                dropProposalDecision(decision.id)
                continue
            }
            guard herdrServer(for: manager) == server else { continue }
            proposalDeliveries.insert(decision.id)
            defer { proposalDeliveries.remove(decision.id) }
            guard coordinated else {
                tellProposalLocally(decision, manager: manager, passBrief: true)
                continue
            }
            struct Answer: Decodable {}
            do {
                let _: Answer = try await herdrClient(for: server)
                    .post("/api/bots/\(manager.id.uuidString.lowercased())/proposals/decision", decision.body)
                dropProposalDecision(decision.id)
            } catch HerdrClient.Failure.http(404, "The Herdr workspace answered HTTP 404."), HerdrClient.Failure.http(405, _) {
                // A workspace from before this route: its 404 has no words of its own. One that has them means that
                // the main bot is not registered yet, which the next sync mends.
                tellProposalLocally(decision, manager: manager, passBrief: false)
            } catch HerdrClient.Failure.http(422, _) {
                // The server will never take this one.
                dropProposalDecision(decision.id)
            } catch {
                // Not registered yet, or no connection: the next sync sends it again.
            }
        }
    }

    /// The app tells the main bot itself. `passBrief`: it passes on messages between bots too; where the server does
    /// that, the main bot is told that its brief is still to be sent.
    private func tellProposalLocally(_ decision: PendingProposalDecision, manager: Bot, passBrief: Bool) {
        dropProposalDecision(decision.id)
        let created = decision.bot.flatMap { id in bots.first { $0.id == id } }
        // Deleted while the server was asked: that is no dismissal.
        if decision.bot != nil, created == nil { return }
        var briefed = false
        if passBrief, let created, let brief = decision.brief {
            briefed = herdrPassOn(HerdrBotRelay.message(from: manager.name, brief), to: created, kind: HerdrBotRelay.message, asker: manager, name: manager.name,
                                  extra: [HerdrBotRelay.ExchangeKey.chain: HerdrBotRelay.joined([manager.id.uuidString, created.id.uuidString])])
        }
        herdrPassOn(HerdrBotRelay.proposal(decision.name, created: created?.id.uuidString.lowercased(), briefed: briefed, byPerson: decision.byPerson),
                    to: manager, kind: HerdrBotRelay.outcome, asker: manager, name: decision.name)
    }
}
