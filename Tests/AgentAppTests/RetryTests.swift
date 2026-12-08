import AppKit
import SwiftUI
import Testing
@testable import AgentApp

// Retry sends a reply that was not sent once more, into the same row. Scripted backends; no network.

/// A bot chat holding one unsent turn: a user row and its empty `notSent` reply row.
@MainActor private func unsentChat(_ backend: ScriptedTurnBackend, text: String = "please answer", ambiguous: Bool = false) -> (AppStore, Bot, ChatMessage) {
    let (store, bot) = steerStore(backend)
    var metadata = ["why": "offline"]
    if ambiguous { metadata[TurnKey.ambiguous] = "1" }
    let row = ChatMessage(role: .assistant, content: "", metadata: metadata, turnState: .notSent)
    bot.messages = [ChatMessage(role: .user, content: text), row]
    return (store, bot, row)
}

@MainActor @Test func retrySendsTheMessageAgainIntoTheSameRow() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot, row) = unsentChat(backend)
    #expect(store.canRetry(row))
    store.retry(row)
    #expect(store.anyTurnRunning, "the chat's slot is claimed at once")
    try await backend.calls.wait { $0.contains("send:please answer") }
    await backend.emit(.token("Here it is."), .completed); await backend.end()
    try await waitUntil { !store.anyTurnRunning }
    #expect(bot.messages.count == 2, "no new row: the reply went into the row that was not sent")
    #expect(row.content == "Here it is." && row.turnState == .finished && row.metadata[TurnKey.why] == nil)
    #expect(!store.canRetry(row), "a finished reply offers no Retry")
    #expect(await backend.calls.all.filter { $0.hasPrefix("send:") }.count == 1, "sent once")
}

@MainActor @Test func aReplyTheAgentMayAlreadyHaveNeedsASecondTap() async throws {
    let backend = ScriptedTurnBackend()
    let (store, _, row) = unsentChat(backend, ambiguous: true)
    let later = row.createdAt.addingTimeInterval(3_600)
    store.now = { later }
    store.retry(row)
    #expect(row.metadata[TurnKey.retry] == "confirm" && !store.anyTurnRunning, "the first tap only asks")
    #expect(await backend.calls.all.isEmpty)
    store.retry(row)
    try await backend.calls.wait { $0.contains("send:please answer") }
    await backend.emit(.token("ok"), .completed); await backend.end()
    try await waitUntil { !store.anyTurnRunning }
    #expect(row.turnState == .finished && row.metadata[TurnKey.retry] == nil && row.metadata[TurnKey.ambiguous] == nil)
}

@MainActor @Test func retryIsOfferedOnNotSentAndSettledIncompleteRows() {
    let backend = ScriptedTurnBackend()
    let (store, bot, row) = unsentChat(backend)
    let finished = ChatMessage(role: .assistant, content: "done", turnState: .finished)
    let stopped = ChatMessage(role: .assistant, content: "", turnState: .stopped)
    let incomplete = ChatMessage(role: .assistant, content: "half", turnState: .incomplete)
    let streaming = ChatMessage(role: .assistant, content: "", isStreaming: true, turnState: .incomplete)
    let checking = ChatMessage(role: .assistant, content: "", turnState: .incomplete)
    checking.checkingSavedReply = true
    bot.messages += [finished, stopped, incomplete, streaming, checking]
    #expect(store.canRetry(row))
    #expect(store.canRetry(incomplete))
    #expect(!store.canRetry(finished) && !store.canRetry(stopped))
    #expect(!store.canRetry(streaming) && !store.canRetry(checking))
    #expect(!store.canRetry(bot.messages[0]))

    // Not offered when the bot is a read-only archive, busy, or lacks a preceding user prompt.
    bot.archivedMembers = []
    #expect(!store.canRetry(incomplete))
    bot.archivedMembers = nil

    let turn = store.beginTurn(in: bot, bot: bot, assistant: nil)
    #expect(!store.canRetry(incomplete))
    store.endTurn(turn.token)
    #expect(store.canRetry(incomplete))

    let orphan = Bot(name: "Orphan", backend: .mock)
    let orphanReply = ChatMessage(role: .assistant, content: "", turnState: .incomplete)
    orphan.messages = [orphanReply]
    store.bots.append(orphan)
    #expect(!store.canRetry(orphanReply))

    // Not offered for an incomplete draft-send row to avoid duplicate-sending an already-dispatched draft.
    let card = ChatMessage(role: .assistant, content: "```draft\nTo: Maya\n\nHi\n```", metadata: ["draftSent.0": "1"])
    let draftSend = ChatMessage(role: .user, content: "Send it", metadata: [ChoiceReply.cardKey: "draftSent.0"], replyToID: card.id)
    let draftReply = ChatMessage(role: .assistant, content: "", turnState: .incomplete)
    bot.messages += [card, draftSend, draftReply]
    #expect(!store.canRetry(draftReply))
}

@MainActor @Test func aRetryThatFailsAgainLeavesTheRowNotSentWithItsWarning() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot, row) = unsentChat(backend)
    store.retry(row)
    try await backend.calls.wait { $0.contains("send:please answer") }
    await backend.fail(BackendError.http(401, "refused"))
    try await waitUntil { !store.anyTurnRunning }
    #expect(row.turnState == .notSent && row.metadata[TurnKey.why] == "refused" && store.canRetry(row))
    #expect(bot.messages.contains { $0.role == .system && $0.metadata[TurnKey.tone] == "warning" }, "the failure is a line in the chat")
}

@MainActor @Test func accessibleRetryConfirmsBeforeOneSend() async throws {
    let backend = ScriptedTurnBackend()
    let (store, _, reply) = unsentChat(backend, ambiguous: true)
    let fixture = ServerFixture { _ in (503, [:]) }
    let app = NSApplication.shared
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let original = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(original ?? false, forAttribute: enhanced) }

    func button(_ title: String, in element: AnyObject) -> AnyObject? {
        if element.accessibilityRole?() == .button, element.accessibilityLabel?() == title { return element }
        for child in element.accessibilityChildren?() ?? [] {
            if let found = button(title, in: child as AnyObject) { return found }
        }
        return nil
    }
    try await withMountedBlock(TurnStateFooter(message: reply).environmentObject(store), fixture: fixture) { host in
        let first = try await mountedText(host)
        #expect(first.contains("Retry"))
        let retry = try #require(button("Retry", in: host))
        #expect(retry.accessibilityPerformPress?() == true)
        let title = "Send again (it may arrive twice)"
        let second = try await mountedText(host)
        #expect(second.contains(title))
        #expect(backend.calls.all.isEmpty)
        let confirmed = try #require(button(title, in: host))
        #expect(confirmed.accessibilityPerformPress?() == true)
        try await backend.calls.wait { $0.contains("send:please answer") }
        await backend.emit(.completed)
        await backend.end()
        try await waitUntil { !store.anyTurnRunning }
        #expect(backend.calls.all.filter { $0.hasPrefix("send:") }.count == 1)
    }
}

@MainActor @Test func incompleteEmptyRowShowsSendAgainAndRetriesCleanly() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    let targetMessage = ChatMessage(role: .assistant, content: "Earlier")
    let user = ChatMessage(role: .user, content: "Follow up on this", replyToID: targetMessage.id)
    let incomplete = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.why: "error", TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
    bot.messages = [targetMessage, user, incomplete]

    #expect(TurnStateFooter.isShown(for: incomplete))
    #expect(TurnStateFooter.text(for: incomplete) == "No reply received (error)")
    #expect(TurnStateFooter.retryTitle(for: incomplete) == "Send again")
    #expect(store.canRetry(incomplete))

    let fixture = ServerFixture { _ in (503, [:]) }
    let app = NSApplication.shared
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let original = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(original ?? false, forAttribute: enhanced) }

    func button(_ title: String, in element: AnyObject) -> AnyObject? {
        if element.accessibilityRole?() == .button, element.accessibilityLabel?() == title { return element }
        for child in element.accessibilityChildren?() ?? [] {
            if let found = button(title, in: child as AnyObject) { return found }
        }
        return nil
    }

    try await withMountedBlock(TurnStateFooter(message: incomplete).environmentObject(store), fixture: fixture) { host in
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(80))
        let sendAgain = try #require(button("Send again", in: host))
        #expect(sendAgain.accessibilityPerformPress?() == true)
        try await backend.calls.wait { $0.contains("send:Follow up on this") }
        await backend.emit(.token("Clean reply"), .completed)
        await backend.end()
        try await waitUntil { !store.anyTurnRunning }
        #expect(bot.messages.count == 3, "reuses the incomplete row without leaving duplicates")
        #expect(incomplete.turnState == .finished)
        #expect(incomplete.content == "Clean reply")
        #expect(incomplete.metadata[TurnKey.why] == nil)
        #expect(user.replyToID == targetMessage.id)
        #expect(!store.canRetry(incomplete))
    }
}

@MainActor @Test func retryOnPartialIncompleteRowClearsStaleContentAndReusesRow() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    let user = ChatMessage(role: .user, content: "Explain again")
    let incomplete = ChatMessage(role: .assistant, content: "Stale partial", metadata: [TurnKey.why: "offline", TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
    bot.messages = [user, incomplete]

    #expect(TurnStateFooter.isShown(for: incomplete))
    #expect(TurnStateFooter.text(for: incomplete) == "Incomplete")
    #expect(TurnStateFooter.retryTitle(for: incomplete) == "Send again")
    #expect(store.canRetry(incomplete))

    store.retry(incomplete)
    try await backend.calls.wait { $0.contains("send:Explain again") }
    await backend.emit(.token("Fresh complete answer"), .completed)
    await backend.end()
    try await waitUntil { !store.anyTurnRunning }

    #expect(bot.messages.count == 2)
    #expect(incomplete.turnState == .finished)
    #expect(incomplete.content == "Fresh complete answer")
    #expect(incomplete.metadata[TurnKey.why] == nil)
    #expect(!store.canRetry(incomplete))
}
