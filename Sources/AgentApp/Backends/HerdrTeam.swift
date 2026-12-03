import Foundation

extension HerdrClient {
    struct TeamMember: Codable, Equatable {
        let id, name, agentName, template: String
        var model: String
        let instructions: String
        let projects: [Int]
        let main, takesMessages, takesInitiative, notifications: Bool
        // Ordinary registration omits this field, preserving the workspace's state on every device.
        private(set) var sleepState: Bool? = nil
        var sleeping: Bool { sleepState ?? false }

        enum CodingKeys: String, CodingKey {
            case id, name, agentName, template, model, instructions, projects, main, takesMessages, takesInitiative, notifications
            case sleepState = "sleeping"
        }
    }

    struct TeamPage: Decodable {
        struct Party: Decodable { let name: String }
        struct Exchange: Decodable, Identifiable {
            let id: Int
            let from, to: Party
            let kind, state, text: String
            var title: String { "\(from.name) → \(to.name) · \(kind.capitalized)" }
        }
        struct Entry: Decodable {
            let id: Int
            let bot, kind, text: String
            let atMs: Int64
            let unread, notify: Bool
            var code: String? = nil
            var page: RoutinePage? = nil
            let journal: Int?
            let message: Exchange?
        }
        let items: [Entry]
        let more: Bool
        var sleepingBots: [String]? = nil
        /// Every bot's newest goal, from a workspace that keeps goals itself. An older workspace sends none.
        var goals: [ServerGoal]? = nil
        /// Every bot's newest mission, from a workspace that keeps missions. An older workspace sends none.
        var missions: [ServerMission]? = nil
        /// Every bot's quota fallback setting and the fallback it is on, from a workspace that has one.
        var quotaFallbacks: [HerdrQuotaFallbackEntry]? = nil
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

    struct TeamRegistrationBatch {
        let body: Data
        let ids: [String]
    }

    /// Measure and send the same bytes, including JSON escapes, delimiters and the outer object.
    static func teamRegistrationBatches(_ members: [TeamMember]) throws -> [TeamRegistrationBatch] {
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
                throw BackendError.unavailable("Team registration for \(member.name) exceeds the 128 KiB limit for POST /api/bots.")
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

    func registerTeam(_ batch: TeamRegistrationBatch) async throws {
        do {
            let _: TeamOK = try await send(request("/api/bots", method: "POST", body: batch.body))
        } catch Failure.http(let status, let reason) {
            throw Failure.http(status, "Team registration (POST /api/bots, \(batch.body.count) bytes) failed. \(reason)")
        }
    }
}
