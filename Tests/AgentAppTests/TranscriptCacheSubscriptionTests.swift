import Foundation
import Testing
@testable import AgentApp

// The transcript projection watches each row once: an appended row adds one watch instead of renewing all of them
// (performance audit 2026-12-04, #9).

@MainActor @Suite struct TranscriptCacheSubscriptionTests {
    @Test func appendingARowWatchesOnlyThatRow() {
        let rows = (0..<500).map { ChatMessage(role: .user, content: "Row \($0)") }
        let bot = Bot(name: "Reader", messages: rows)
        let cache = bot.transcriptCache
        #expect(cache.projection(bot.messages, revision: bot.historyRevision).order.count == 500)
        #expect(cache.watchesMade == 500 && cache.watching == 500)
        for index in 0..<10 {
            bot.messages.append(ChatMessage(role: .assistant, content: "Reply \(index)"))
            #expect(cache.projection(bot.messages, revision: bot.historyRevision).order.count == 501 + index)
        }
        #expect(cache.watchesMade == 510 && cache.watching == 510)

        // The oldest row still counts: it becomes a queued message.
        rows[0].metadata[TurnWaitCopy.key] = "waiting"
        #expect(cache.projection(bot.messages, revision: bot.historyRevision).waiting.map(\.id) == [rows[0].id])

        // A removed row is no longer watched, and its changes no longer rebuild.
        bot.messages.removeFirst()
        let builds = cache.builds
        #expect(cache.projection(bot.messages, revision: bot.historyRevision).waiting.isEmpty)
        #expect(cache.watching == 509 && cache.builds == builds + 1)
        rows[0].metadata[TurnWaitCopy.key] = nil
        _ = cache.projection(bot.messages, revision: bot.historyRevision)
        #expect(cache.builds == builds + 1)
    }
}
