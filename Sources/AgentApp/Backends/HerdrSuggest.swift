import Foundation

extension HerdrClient {
    private struct Suggestion: Decodable { let suggestion: String? }

    /// One line the person might send next, or nil (none, or an older server without the route).
    /// `lastID` is the newest message the server is shown; `before` ends with that message.
    func suggest(bot: UUID, lastID: UUID, mission: String?, before: [(role: String, text: String)], choice: [String]?) async throws -> String? {
        var body: [String: Any] = [
            "last_id": lastID.uuidString.lowercased(),
            "before": before.map { ["role": $0.role, "text": $0.text] },
        ]
        if let mission { body["mission"] = mission }
        if let choice, !choice.isEmpty { body["choice"] = choice }
        do {
            let answer: Suggestion = try await post("/api/bots/\(bot.uuidString.lowercased())/suggest", body, timeout: 20)
            return answer.suggestion
        } catch let failure as Failure {
            if case .http(let code, _) = failure, code == 404 || code == 405 { return nil }
            throw failure
        }
    }
}
