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

private func savedReplyPlaceholder(personQueued: Bool) -> ChatMessage {
    let turn = HerdrClient.Turn(core: "core", address: "t1", createdMs: 1, after: 0, launched: false,
                                personQueued: personQueued, taskID: 1)
    let reply = ChatMessage(role: .assistant, content: " \n", turnState: .incomplete)
    reply.deliveryReceipt = HerdrDeliveryReceipt(server: "server", turn: turn, text: "Follow-up")
    return reply
}

@MainActor @Test func pendingWorkspaceQueueHidesTheAssistantRowUntilItsStateChanges() {
    let user = ChatMessage(role: .user, content: "Follow-up", metadata: [HerdrMessageDelivery.key: "queued"])
    let reply = savedReplyPlaceholder(personQueued: true)
    let cache = ChatTranscriptCache()
    func projection() -> ChatQueuePresentation { cache.projection([user, reply], revision: 1) }

    #expect(projection().order == [user.id, reply.id])
    reply.checkingSavedReply = true
    let waiting = projection()
    #expect(waiting.order == [user.id])
    #expect(waiting.byID[reply.id] === reply)
    #expect(TurnStateFooter.text(for: reply) == nil)
    #expect(!reply.needsTurnAttention)

    reply.content = "Answer"
    #expect(projection().order == [user.id, reply.id])
    reply.content = ""
    #expect(projection().order == [user.id])
    reply.turnState = .finished
    #expect(projection().order == [user.id, reply.id])

    reply.turnState = .incomplete
    reply.metadata[HerdrMessageDelivery.runtimeWarningKey] = "Provider disconnected"
    #expect(projection().order == [user.id, reply.id])
    #expect(TurnStateFooter.text(for: reply) == "Provider disconnected")
    reply.metadata[HerdrMessageDelivery.runtimeWarningKey] = nil
    reply.metadata[HerdrMessageDelivery.workspaceWarningKey] = "1"
    #expect(projection().order == [user.id, reply.id])
    #expect(TurnStateFooter.text(for: reply)?.contains("Workspace connection was interrupted") == true)
    reply.metadata[HerdrMessageDelivery.workspaceWarningKey] = nil
    #expect(projection().order == [user.id])

    reply.metadata[TurnKey.why] = "error"
    #expect(projection().order == [user.id, reply.id])
    reply.turnState = .notSent
    #expect(projection().order == [user.id, reply.id])
    #expect(reply.needsTurnAttention)
    #expect(TurnStateFooter.retryTitle(for: reply) == "Retry")

    reply.metadata[TurnKey.why] = TurnKey.stopUnconfirmed
    reply.turnState = .stopped
    #expect(projection().order == [user.id, reply.id])
    #expect(reply.needsTurnAttention)
    #expect(TurnStateFooter.text(for: reply)?.contains("Stop unconfirmed") == true)

    reply.metadata[TurnKey.why] = nil
    reply.turnState = .incomplete
    #expect(projection().order == [user.id])
    reply.checkingSavedReply = false
    #expect(projection().order == [user.id, reply.id])
    #expect(reply.needsTurnAttention)
    #expect(TurnStateFooter.text(for: reply) == "No reply received")
}

@MainActor @Test func addingAnAttachmentRestoresAPendingWorkspaceQueuedReply() {
    let user = ChatMessage(role: .user, content: "Follow-up")
    let reply = savedReplyPlaceholder(personQueued: true)
    reply.checkingSavedReply = true
    let cache = ChatTranscriptCache()
    func projection() -> ChatQueuePresentation { cache.projection([user, reply], revision: 1) }

    #expect(projection().order == [user.id])
    reply.attachments.append(ChatAttachment(id: UUID(), kind: .text, name: "answer.txt",
                                            mimeType: "text/plain", byteCount: 6, text: "Answer"))
    #expect(projection().order == [user.id, reply.id])
    reply.attachments.removeAll()
    #expect(projection().order == [user.id])
}

@MainActor @Test func workspaceQueueAndDisconnectedReplyHaveDifferentActivityAndTranscriptStatus() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Echo", backend: .mock)
    store.bots = [bot]
    let user = ChatMessage(role: .user, content: "Follow-up", metadata: [HerdrMessageDelivery.key: "queued"])
    let queued = savedReplyPlaceholder(personQueued: true)
    queued.checkingSavedReply = true
    bot.messages = [user, queued]
    #expect(store.workspaceActivity().first?.detail == "Queued on the workspace")
    #expect(store.workspaceActivity(attentionOnly: true).isEmpty)
    #expect(!store.canRetry(queued))

    queued.turnState = .notSent
    user.metadata[HerdrMessageDelivery.key] = "failed"
    #expect(store.canRetry(queued))
    #expect(store.workspaceActivity(attentionOnly: true).first?.detail == TurnKey.notSentLabel)

    let recovering = savedReplyPlaceholder(personQueued: false)
    recovering.checkingSavedReply = true
    bot.messages = [user, recovering]
    #expect(ChatQueuePresentation(bot.messages).order == [user.id, recovering.id])
    #expect(TurnStateFooter.text(for: recovering) == "Checking the workspace for your reply…")
    #expect(store.workspaceActivity().first?.detail == "Checking for a saved reply")
}

@MainActor @Test func workspaceQueueCaptionClearsWhenDeliveryStarts() {
    let user = ChatMessage(role: .user, content: "Follow-up")
    user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.queued.rawValue
    #expect(HerdrMessageDelivery(user)?.queuedTranscriptLine == "Queued behind the current turn")
    user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.sent.rawValue
    #expect(HerdrMessageDelivery(user)?.queuedTranscriptLine == nil)
    #expect(HerdrMessageDelivery(user)?.line == "Sent to the agent")
}


@MainActor @Test func recoveredWorkspaceBurstShowsOneAnswerLinkedToBothMessages() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Echo", backend: .mock)
    let first = ChatMessage(role: .user, content: "First", metadata: [AppStore.herdrTaskIDKey: "server:1"])
    let second = ChatMessage(role: .user, content: "Second", metadata: [AppStore.herdrTaskIDKey: "server:2"])
    let firstPlaceholder = savedReplyPlaceholder(personQueued: true)
    let secondPlaceholder = savedReplyPlaceholder(personQueued: true)
    bot.messages = [first, firstPlaceholder, second, secondPlaceholder]
    let reply = HerdrClient.Item(id: 3, kind: "reply", text: "Shared answer", state: "received",
                                 replyToId: 1, replyToIds: [1, 2])

    store.restoreSavedAnswer(reply, results: [], for: firstPlaceholder, in: bot, group: nil, serverID: "server")
    store.restoreSavedAnswer(reply, results: [], for: secondPlaceholder, in: bot, group: nil, serverID: "server")

    let projection = ChatQueuePresentation(bot.messages)
    #expect(bot.messages.filter { $0.role == .assistant }.map(\.content) == ["Shared answer"])
    #expect(projection.answerByQuestionID[first.id] === firstPlaceholder)
    #expect(projection.answerByQuestionID[second.id] === firstPlaceholder)
}
