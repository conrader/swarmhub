import Foundation

extension HerdrClient {
    private struct Acknowledgement: Decodable { let sentence: String? }

    /// One short sentence saying what the bot will do with this message, or nil (no sentence, or an older server
    /// without the route). The server waits up to 30 s (Antigravity); the app only forwards what arrives in its own
    /// short wait, a later sentence is shown and nothing more.
    func acknowledge(bot: UUID, messageID: UUID, text: String, before: [(role: String, text: String)], status: QuickAck.Status) async throws -> String? {
        let body: [String: Any] = [
            "message_id": messageID.uuidString.lowercased(), "text": text, "status": status.rawValue,
            "before": before.map { ["role": $0.role, "text": $0.text] },
        ]
        do {
            let answer: Acknowledgement = try await post("/api/bots/\(bot.uuidString.lowercased())/acknowledge", body, timeout: 33)
            return answer.sentence
        } catch let failure as Failure {
            if case .http(let code, _) = failure, code == 404 || code == 405 { return nil }
            throw failure
        }
    }
}
