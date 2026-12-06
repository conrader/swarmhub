import AppKit
import Foundation
import Testing
@testable import AgentApp

// P16 views: the footers and the warning line render; the sidebar badge (P20 item waiting on P16).

@MainActor @Test func theSidebarBadgeMarksAFailedOrIncompleteLastTurn() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Echo", backend: .herdr); store.bots = [bot]
    bot.messages = [ChatMessage(role: .user, content: "q"), ChatMessage(role: .assistant, content: "a", turnState: .finished)]
    #expect(!store.needsAttention(bot))
    bot.messages[1].turnState = .notSent
    #expect(store.needsAttention(bot))
    bot.messages[1].turnState = .incomplete
    #expect(store.needsAttention(bot))
    bot.messages[1].checkingSavedReply = true
    #expect(!store.needsAttention(bot))
    bot.messages[1].checkingSavedReply = false
    bot.messages[1].isStreaming = true
    #expect(!store.needsAttention(bot), "a reply still streaming is working, not failed")
    bot.messages[1].isStreaming = false; bot.messages[1].turnState = nil
    #expect(!store.needsAttention(bot), "rows written before P16 carry no badge")
}

@MainActor @Test func confirmedFailureBadgeSurvivesRefreshAndClearsWithItsOwnAttentionMark() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Echo", backend: .mock)
    let other = Bot(name: "Other", backend: .mock)
    let failed = ChatMessage(role: .assistant, content: "", turnState: .notSent)
    let uncertain = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.ambiguous: "1"], turnState: .notSent)
    bot.messages = [ChatMessage(role: .user, content: "q"), failed]
    other.messages = [uncertain]
    store.bots = [bot, other]
    _ = store.attentionCache.snapshot([:])
    #expect(store.hasConfirmedSendFailure(bot) && !store.hasConfirmedSendFailure(other))
    #expect(store.needsAttention(other))
    #expect(TurnStateFooter.text(for: failed) == "Message wasn’t sent")
    #expect(TurnStateFooter.text(for: uncertain)?.contains("the bot may have it") == true)

    bot.messages.append(ChatMessage(role: .assistant, content: "An unrelated reply", turnState: .finished))
    store.markRead(.bot(bot))
    let mark = try #require(store.clearableMarks(in: .bot(bot), inboxes: [:]).first)
    #expect(mark == .turn(failed, in: .bot(bot)) && store.hasConfirmedSendFailure(bot))
    store.dismiss(mark)
    #expect(!store.hasConfirmedSendFailure(bot) && TurnStateFooter.isShown(for: failed))
    store.showAgain(mark)
    #expect(store.hasConfirmedSendFailure(bot))
    failed.turnState = .finished
    #expect(!store.hasConfirmedSendFailure(bot) && store.clearableMarks(in: .bot(bot), inboxes: [:]).isEmpty)

    #expect(SidebarBotBadge.accessibilityValue(sleeping: false, unread: true, attention: true, failed: true)
            == "Unread, Needs attention, Message wasn’t sent")
    #expect(SidebarBotBadge.accessibilityValue(sleeping: false, unread: false, attention: true, failed: false) == "Needs attention")
}

@MainActor @Test func groupFailureMarksOnlyItsRecipient() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let first = Bot(name: "First", backend: .mock), second = Bot(name: "Second", backend: .mock)
    let group = GroupChat(name: "Group", memberIDs: [first.id, second.id])
    let failure = ChatMessage(role: .assistant, content: "", authorID: second.id, turnState: .notSent)
    group.messages = [failure, ChatMessage(role: .assistant, content: "A later answer", authorID: first.id, turnState: .finished)]
    store.bots = [first, second]
    store.groups = [group]
    #expect(!store.hasConfirmedSendFailure(first) && store.hasConfirmedSendFailure(second))
    let mark = try #require(store.clearableMarks(in: .group(group), inboxes: [:]).first)
    store.dismiss(mark)
    #expect(!store.hasConfirmedSendFailure(second))
}

@MainActor @Test func aFailedLocalHistorySaveLeavesARetryWithoutStartingTheSend() async throws {
    let url = temporaryStore()
    let backend = ScriptedTurnBackend()
    let store = AppStore(storeURL: url, autoStart: false, backendFactory: { _ in backend },
                         keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Echo", backend: .mock)
    store.bots = [bot]
    store.selectedBot = bot
    #expect(store.saveNow() == nil)
    try Data("Another writer".utf8).write(to: url, options: .atomic)

    #expect(store.send(text: "Keep this message"))
    let failure = try #require(bot.messages.first { $0.role == .assistant })
    #expect(store.isIdle(bot))
    #expect(await backend.calls.all.isEmpty)
    #expect(store.canRetry(failure) && store.hasConfirmedSendFailure(bot))
    #expect(store.trigger(of: failure, in: bot)?.content == "Keep this message")
    #expect(bot.messages.contains { $0.role == .system && $0.content.contains(StoreWriter.conflict) })
}
