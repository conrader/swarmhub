import Foundation
import Testing
@testable import AgentApp

// Per-row lookups of the transcript: which bot holds a recent row and where a row sits in its chat
// (performance audit 2026-12-04, #11).

@MainActor @Suite struct RowIndexTests {
    @Test func recentRowsKnowTheirBot() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let old = ChatMessage(role: .user, content: "Old")
        let first = Bot(name: "First", messages: [ChatMessage(role: .user, content: "Hi")])
        let second = Bot(name: "Second", messages: [old] + (0..<40).map { ChatMessage(role: .user, content: "Row \($0)") })
        store.bots = [first, second]
        let recent = second.messages[20]
        #expect(store.recentBot(holding: recent) === second && store.recentBot(holding: first.messages[0]) === first)
        #expect(store.recentBot(holding: old) == nil, "only the newest 40 rows of a chat count")
        let builds = store.lookupCaches.recentRowBuilds
        for _ in 0..<5 { #expect(store.recentBot(holding: recent) === second) }
        #expect(store.lookupCaches.recentRowBuilds == builds, "unchanged chats reuse the index")

        let moved = ChatMessage(role: .user, content: "Moved")
        first.messages.append(moved)
        #expect(store.recentBot(holding: moved) === first)
        second.messages.append(moved)
        #expect(store.recentBot(holding: moved) === first, "the first bot in the list wins, as before")
        store.bots = [second, first]
        #expect(store.recentBot(holding: moved) === second)
        second.messages.removeLast()
        #expect(store.recentBot(holding: moved) === first)
    }

    @Test func rowPositionsFollowTheChat() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let rows = (0..<300).map { ChatMessage(role: .assistant, content: "Row \($0)") }
        let bot = Bot(name: "Reader", messages: rows)
        let group = GroupChat(name: "Team", memberIDs: [bot.id])
        group.messages = Array(rows.prefix(10))
        #expect(store.rowPosition(of: rows[250], in: bot) == 250 && store.rowPosition(of: rows[5], in: group) == 5)
        let builds = store.lookupCaches.rowPositionBuilds
        for index in [0, 17, 299] { #expect(store.rowPosition(of: rows[index], in: bot) == index) }
        #expect(store.lookupCaches.rowPositionBuilds == builds)
        #expect(store.rowPosition(of: rows[250], in: group) == nil)
        bot.messages.removeFirst()
        #expect(store.rowPosition(of: rows[250], in: bot) == 249 && store.rowPosition(of: rows[0], in: bot) == nil)
        bot.messages.append(rows[3])
        #expect(store.rowPosition(of: rows[3], in: bot) == bot.messages.count - 1, "the last place a row sits, as before")
    }
}
