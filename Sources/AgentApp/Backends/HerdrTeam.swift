import Foundation

extension HerdrClient {
    struct TeamMember: Codable, Equatable, Sendable {
        let id: String
        var name, agentName, template, model, instructions: String
        var projects: [Int]
        var main, takesMessages, takesInitiative, notifications: Bool
        // Ordinary registration omits this field, preserving the workspace's state on every device.
        var expectedToolReview: Bool? = nil
        var documentReadOnly: Bool? = nil
        private(set) var sleepState: Bool? = nil
        var sleeping: Bool { sleepState ?? false }
        /// The bot's revision as the server last answered it (`TeamSync`); nil on the app's own copy and from a server
        /// that has none. Never sent: a member the app registers whole is built without one.
        var revision: Int64? = nil

        enum CodingKeys: String, CodingKey {
            case id, name, agentName, template, model, instructions, projects, main, takesMessages, takesInitiative, notifications
            case sleepState = "sleeping"
            case revision, expectedToolReview, documentReadOnly
        }
    }

    struct TeamPage: Decodable {
        typealias Party = BotExchangeParty
        typealias Exchange = BotExchange
        struct Publication: Decodable, Sendable, Equatable {
            let id: Int
            let kind: String
            let title: String
            var pageId: Int? = nil
            var revision: Int? = nil
        }
        struct Entry: Decodable {
            let id: Int
            let bot, kind, text: String
            let atMs: Int64
            let unread, notify: Bool
            var code: String? = nil
            var page: RoutinePage? = nil
            var publications: [Publication]? = nil
            let journal: Int?
            let message: Exchange?
            var replyToId: Int? = nil
            var replyToExcerpt: String? = nil
            var clientMessageId: String? = nil
            var files: [String]? = nil
        }
        let items: [Entry]
        let more: Bool
        var maxId: Int? = nil
        var sleepingBots: [String]? = nil
        /// Every bot's newest goal, from a workspace that keeps goals itself. An older workspace sends none.
        var goals: [ServerGoal]? = nil
        /// Every bot's newest mission, from a workspace that keeps missions. An older workspace sends none.
        var missions: [ServerMission]? = nil
        /// Every bot's quota fallback setting and the fallback it is on, from a workspace that has one.
        var quotaFallbacks: [HerdrQuotaFallbackEntry]? = nil
        /// The bots whose own session stands at a window, from a workspace that lists them.
        var blockedWindows: [HerdrBlockedWindow]? = nil
        /// Every bot's revision, from a workspace that keeps them: the app reads the directory again only when one
        /// is newer than its synced copy (`TeamSync`).
        var botRevisions: [String: Int64]? = nil
        /// Every open card and the recently asked ones, with why each closed, from a workspace that decides
        /// (`card_life`). An older workspace sends none: the app reads the same rules from the chat.
        var cards: [HerdrServerCard]? = nil
        /// The main bot decides some cards before the person sees them (`card_fallback`). An alert for a new card then
        /// waits for its state. An older workspace sends none.
        var cardJarvisFirst: Bool? = nil
    }

    struct ServerSubtask: Decodable, Sendable, Equatable, Identifiable {
        let id: Int
        let goalId: Int
        let assigneeName: String
        let assigneeProvider: String
        let objective: String
        let verificationMode: String
        let mutating: Bool
        var reviewerName: String? = nil
        var reviewProvider: String = ""
        let state: String
        var reportSummary: String = ""
        var reviewVerdict: String? = nil
        var reviewNotes: String = ""
    }

    /// A goal the workspace steps by itself (`bots/goals.rs`), also while no app is open.
    struct ServerGoal: Decodable, Sendable, Equatable {
        let id: Int
        let bot: String
        let objective: String
        /// `queued`, `running`, `waiting`, `completed` or `stopped`: the raw values of `ChatGoal.State`.
        let state: String
        var pause: String? = nil
        let iteration: Int
        let stepLimit: Int
        let detail: String
        var waitingSinceMs: Int64? = nil
        var updatedMs: Int64? = nil
        var budgetUsd: Double? = nil
        var perGoalBudget: Bool? = nil
        var spentUsd: Double? = nil
        var planApproval: String? = nil
        var subtasks: [ServerSubtask]? = nil
    }

    private struct GoalAnswer: Decodable { let goal: ServerGoal? }

    func startGoal(
        _ objective: String,
        stepLimit: Int?,
        budgetUSD: Double? = nil,
        perGoalBudget: Bool = false,
        attachments: [String] = [],
        for bot: UUID
    ) async throws -> ServerGoal? {
        var body: [String: Any] = ["objective": objective]
        if let stepLimit { body["step_limit"] = stepLimit }
        if let budgetUSD {
            body["budget_usd"] = budgetUSD
            body["per_goal_budget"] = perGoalBudget
        }
        if !attachments.isEmpty { body["attachments"] = attachments }
        let answer: GoalAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/goal", body)
        return answer.goal
    }

    func stopGoal(for bot: UUID) async throws -> ServerGoal? {
        let answer: GoalAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/goal/stop", [:])
        return answer.goal
    }

    func resumeGoal(for bot: UUID) async throws -> ServerGoal? {
        let answer: GoalAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/goal/resume", [:])
        return answer.goal
    }

    func approveGoal(for bot: UUID) async throws -> ServerGoal? {
        let answer: GoalAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/goal/approve", [:])
        return answer.goal
    }

    struct TeamOK: Decodable {}

    /// The bots as `GET /api/bots` lists them, plus each bot's optional `latest_session` metadata
    /// decoded separately so `TeamMember`'s `Equatable` / `POST /api/bots` wire shape stays unchanged.
    struct TeamDirectoryRead: Decodable {
        let bots: [TeamMember]
        let latestSessions: [String: BotJournalSession]

        private struct BotSessionRow: Decodable {
            let id: String
            let latestSession: BotJournalSession?
        }

        private enum CodingKeys: String, CodingKey { case bots }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            bots = try c.decode([TeamMember].self, forKey: .bots)
            let rows = (try? c.decode([BotSessionRow].self, forKey: .bots)) ?? []
            var sessions: [String: BotJournalSession] = [:]
            for row in rows {
                if let session = row.latestSession {
                    sessions[row.id.lowercased()] = session
                }
            }
            latestSessions = sessions
        }
    }

    /// What `POST /api/bots` answers: the directory after the write, and each bot refused because a field it
    /// changes was changed on the server too, with the server's copy. An older server answers neither.
    struct TeamSyncAnswer: Decodable {
        /// `removed`: a bot removed on the server, sent by a client that never read it; it stays removed.
        struct Conflict: Decodable { let id: String; let bot: TeamMember; var removed: Bool? = nil }
        var bots: [TeamMember]? = nil
        var conflicts: [Conflict]? = nil
    }

    struct TeamRegistrationBatch {
        let body: Data
        let ids: [String]
    }

    static func teamRegistrationBatches(_ members: [TeamMember]) throws -> [TeamRegistrationBatch] {
        try teamRegistrationBatches(items: members)
    }

    /// Only the changes of each bot (`TeamSync`), in the same batches.
    static func teamChangeBatches(_ changes: [TeamSync.PartialMember]) throws -> [TeamRegistrationBatch] {
        try teamRegistrationBatches(items: changes)
    }

    /// Measure and send the same bytes, including JSON escapes, delimiters and the outer object.
    private static func teamRegistrationBatches<Item: TeamRegistrationItem>(items members: [Item]) throws -> [TeamRegistrationBatch] {
        let limit = 128 * 1024
        let prefix = Data(#"{"bots":["#.utf8)
        let suffix = Data("]}".utf8)
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var batches: [TeamRegistrationBatch] = []
        var body = prefix
        var ids: [String] = []
        // Promotion clears the old main in the same bridge transaction. A later failed
        // batch must never leave the server with an interim, main-less directory.
        for member in members.filter(\.main) + members.filter({ !$0.main }) {
            let encoded = try encoder.encode(member)
            guard prefix.count + encoded.count + suffix.count <= limit else {
                throw BackendError.unavailable("Team registration for \(member.label) exceeds the 128 KiB limit for POST /api/bots.")
            }
            if ids.count == 200 || body.count + (ids.isEmpty ? 0 : 1) + encoded.count + suffix.count > limit {
                body.append(suffix)
                batches.append(.init(body: body, ids: ids))
                body = prefix
                ids = []
            }
            if !ids.isEmpty { body.append(0x2C) } // comma
            body.append(encoded)
            ids.append(member.id)
        }
        if !ids.isEmpty {
            body.append(suffix)
            batches.append(.init(body: body, ids: ids))
        }
        return batches
    }

    @discardableResult
    func registerTeam(_ batch: TeamRegistrationBatch) async throws -> TeamSyncAnswer {
        do {
            return try await send(request("/api/bots", method: "POST", body: batch.body))
        } catch Failure.http(let status, let reason) {
            throw Failure.http(status, "Team registration (POST /api/bots, \(batch.body.count) bytes) failed. \(reason)")
        }
    }
}

/// One bot in a registration batch: a whole member, or the fields the person changed (`TeamSync.PartialMember`).
protocol TeamRegistrationItem: Encodable {
    var id: String { get }
    var main: Bool { get }
    /// How a refusal names it.
    var label: String { get }
}

extension HerdrClient.TeamMember: TeamRegistrationItem { var label: String { name } }

extension TeamSync.PartialMember: TeamRegistrationItem { var label: String { fields.name ?? id } }
