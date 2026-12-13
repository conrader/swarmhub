import Foundation
import Testing
@testable import AgentApp

// P28: steer that actually lands. uxfix1: a message typed during a turn never stops it: it steers the turn, or waits and
// goes when the turn ends (no steer on the runtime, attachments). Bubble copy, D5 order on screen (store, reload, history,
// sidebar) and the box handing a steer back. Synthetic backends only.

@Test func bubbleCopyPerPath() {
    func caption(_ metadata: [String: String]) -> String? { SteerCopy.caption(ChatMessage(role: .user, content: "x", metadata: metadata)) }
    #expect(caption([:]) == nil)
    #expect(caption(["steer": "sent"]) == "Sending to the current answer…")
    #expect(caption(["steer": "queued"]) == "Accepted · delivery unconfirmed")
    #expect(caption(["steer": "delivered"]) == "Delivered")
    #expect(caption(["steer": "failed"]) == "Not delivered")
    #expect(SteerCopy.endedFirst == "The answer ended first.", "the line under a failed steer gives only the reason")
    // Rows saved before uxfix1 still read as they did.
    #expect(caption(["correction": "stopping"]) == "Stopping the answer…")
    #expect(caption(["correction": "stopped"]) == "Stopped the answer and sent your correction")
    #expect(caption(["correction": "followup"]) == "Sent after the answer finished")
    #expect(SteerCopy.placeholder == "Add to this answer…")
    #expect(SteerCopy.hint == "Follow-ups go to the current turn. Check the receipt below your message.")
}

@Test func steeringBubbleTracksDeliveryReceipt() {
    let row = ChatMessage(role: .user, content: "Change direction")
    #expect(UserBubbleAppearance(row) == .standard)
    for receipt in ["sent", "queued", "next"] {
        row.metadata = [SteerKey.steer: receipt]
        #expect(UserBubbleAppearance(row) == .pending)
    }
    row.metadata = [SteerKey.steer: "delivered"]
    #expect(UserBubbleAppearance(row) == .standard && SteerCopy.caption(row) == "Delivered")
    row.metadata = [SteerKey.steer: "goalContext"]
    #expect(UserBubbleAppearance(row) == .standard)
    row.metadata = [SteerKey.steer: "failed"]
    #expect(UserBubbleAppearance(row) == .unconfirmed)
    row.metadata = [SteerKey.correction: "stopping"]
    #expect(UserBubbleAppearance(row) == .pending)
    row.metadata = [SteerKey.correction: "stopped"]
    #expect(UserBubbleAppearance(row) == .standard)
}

// MARK: Steer, never stop (uxfix1)

@MainActor @Test func withoutSteerAMessageWaitsAndGoesWhenTheAnswerEnds() async throws {
    let backend = ScriptedTurnBackend(steerless: true)
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    #expect(!store.canSteer(in: bot))
    #expect(store.send(text: "and then this"), "sending during the turn is accepted, not refused")
    let waiting = try #require(bot.messages.first { $0.content == "and then this" })
    #expect(waiting.metadata[TurnWaitCopy.key] == "waiting" && store.hasWaitingTurn(in: bot))
    await backend.emit(.token("Done."), .completed); await backend.end()
    try await backend.calls.wait { $0.contains("send:and then this") }
    await backend.emit(.token("Second reply."), .completed); await backend.end()
    try await waitUntil { store.isIdle(bot) }
    #expect(await backend.calls.all == ["send:go", "send:and then this"])
    #expect(bot.messages.filter { $0.role == .user }.map(\.id) == [bot.messages[0].id, waiting.id])
}

@MainActor @Test func attachmentAndReplyReachTheActiveTurn() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: true)
    store.replyTo = bot.messages.first
    let file = ChatAttachment(id: UUID(), kind: .text, name: "notes.txt", mimeType: "text/plain", byteCount: 5, text: "notes")
    #expect(store.send(text: "see this", attachments: [file]))
    let receipt = try #require(bot.messages.last)
    try await waitUntil { receipt.metadata[SteerKey.steer] == "delivered" }
    #expect(receipt.replyToID == bot.messages.first?.id && receipt.attachments == [file])
    #expect(await backend.calls.all == ["send:go", "file:notes.txt:notes", "steer:In reply to “go”\nsee this"])
    #expect(!store.isIdle(bot))
    await backend.emit(.completed); await backend.end()
    try await waitUntil { store.isIdle(bot) }
}

@MainActor @Test func aFailedSteerKeepsTheAnswerRunning() async throws {
    let backend = ScriptedTurnBackend(steerFails: true)
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    #expect(store.send(text: "shorter"))
    try await waitUntil { bot.messages.contains { $0.metadata["steer"] == "failed" } }
    #expect(await backend.calls.all == ["send:go", "steer-failed:shorter"], "no Stop")
    let bubble = try #require(bot.messages.first { $0.content == "shorter" })
    #expect(store.canSendAsNextMessage(bubble), "Send as next message is offered")
    #expect(bubble.failedSteerRecipient == bot.id && store.hasConfirmedSendFailure(bot))
    #expect(store.anyTurnRunning && bot.messages[1].turnState == .incomplete, "the answer keeps streaming")
    let original = bot.messages[1]
    await backend.emit(.token("More."))
    try await waitUntil { original.content == "Before. More." }
    #expect(bot.messages[1] === original && bot.messages[2] === bubble)
    store.stop(); try await waitUntil { !store.anyTurnRunning }
    #expect(store.hasConfirmedSendFailure(bot))
}

@MainActor @Test func anUnconfirmedLiveFollowUpOffersNoSendAgainActionOrFailureBadge() async throws {
    let backend = ScriptedTurnBackend(steerFails: true, steerError: .http(502, "lost response"))
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    #expect(store.send(text: "shorter"))
    try await waitUntil { bot.messages.contains { $0.metadata[SteerKey.steer] == "uncertain" } }
    let bubble = try #require(bot.messages.first { $0.content == "shorter" })
    store.storeAcknowledgement("I’ll add this to my current work.", on: bubble, bot: bot)
    #expect(SteerCopy.caption(bubble) == "Delivery unconfirmed. Check the chat before sending again.")
    #expect(bubble.metadata[QuickAckKey.sentence] == nil)
    #expect(!store.canSendAsNextMessage(bubble) && !store.hasConfirmedSendFailure(bot))
    store.stop()
    try await waitUntil { !store.anyTurnRunning }
}

// MARK: D5 order on screen

// MARK: A steer the box hands back

// MARK: Groups

@MainActor @Test func anUnsupportedGroupFollowUpWaitsForItsOriginalRecipient() async throws {
    let backend = ScriptedTurnBackend(steerless: true)
    let (store, first) = steerStore(backend), second = Bot(name: "Other")
    store.bots.append(second)
    let group = try #require(store.createGroup(name: "Team", memberIDs: [first.id, second.id]))
    #expect(store.send(text: "@Steer first question", to: group))
    try await backend.calls.wait { $0.count == 1 }
    #expect(store.send(text: "@Steer second question", to: group))
    let row = try #require(group.messages.first { $0.content == "@Steer second question" })
    #expect(row.metadata[TurnWaitCopy.recipients] == first.id.uuidString && row.metadata[TurnWaitCopy.key] == "waiting")
    #expect(await backend.streamCount == 1)
    await backend.emit(.token("First reply"), .completed); await backend.end()
    try await backend.calls.wait { $0.count == 2 }
    await backend.emit(.token("Second reply"), .completed); await backend.end()
    try await waitUntil { store.isIdle(group) }
    #expect(group.messages.filter { $0.role == .user && $0.content == row.content }.map(\.id) == [row.id])
    #expect(group.messages.last { $0.role == .assistant }?.authorID == first.id)
}

@MainActor @Test func aGroupSteerIsQueuedAndTheMemberContinuesBelowIt() async throws {
    let backend = ScriptedTurnBackend()
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let dmt = Bot(name: "DMT", backend: .herdr), achilles = Bot(name: "Achilles", backend: .herdr)
    store.bots = [dmt, achilles]
    let group = try #require(store.createGroup(name: "Pair", memberIDs: [dmt.id, achilles.id]))
    #expect(store.send(text: "@DMT hello", to: group))
    try await backend.calls.wait { $0.contains { $0.hasPrefix("send:") } }
    await backend.emit(.token("Before. "))
    try await waitUntil { (store.soleTurn?.steerAvailable == true) && store.soleTurn?.assistant?.content == "Before. " }
    // No step runs, but Stop would end the round: a group steer is always queued.
    #expect(store.send(text: "shorter", to: group))
    try await waitUntil { group.messages.last?.metadata["steer"] == "delivered" }
    await backend.emit(step(.started), step(.completed), .token("After."), .completed); await backend.end()
    try await waitUntil { !store.anyTurnRunning }
    let rows = group.messages.filter { $0.role != .system }
    #expect(rows.map(\.content) == ["@DMT hello", "Before. ", "shorter", "After."])
    #expect(rows[3].authorID == dmt.id && rows[3].metadata[TurnKey.part] == "2" && rows[3].metadata[TurnKey.forUser] == rows[0].id.uuidString)
    #expect(await backend.calls.all.filter { $0.hasPrefix("stop") }.isEmpty)
}

@MainActor @Test func textTypedWhileTheAnswerOnlyWritesSteersItWithoutStoppingIt() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    #expect(store.steerHint == nil)
    #expect(store.send(text: " use metric "))
    #expect(store.steerHint == SteerCopy.hint, "the first steer shows the one-time caption")
    try await backend.calls.wait { $0.contains("steer:use metric") }
    try await waitUntil { bot.messages.last?.metadata["steer"] == "delivered" }
    #expect(await backend.calls.all == ["send:go", "steer:use metric"], "no Stop is ever requested")
    let partial = bot.messages[1]
    #expect(store.anyTurnRunning && partial.turnState == .incomplete && partial.isStreaming, "the answer keeps streaming")
    await backend.emit(.token("still writing."), .completed); await backend.end()
    try await waitUntil { !store.anyTurnRunning }
    #expect(bot.messages.map(\.content) == ["go", "Before. ", " use metric ", "still writing."])
    #expect(partial.turnState == .finished && bot.messages.last?.turnState == .finished)
    #expect(await backend.calls.all.filter { $0.hasPrefix("stop") }.isEmpty)
}

@MainActor @Test func aSteerDeliveredMidReplyContinuesInANewRowBelowIt() async throws {
    let url = temporaryStore()
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend, url: url)
    try await startSteerableTurn(store, backend, running: true)
    #expect(store.send(text: "use metric"))
    try await backend.calls.wait { $0.contains("steer:use metric") }
    try await waitUntil { bot.messages.last?.metadata["steer"] == "delivered" }
    await backend.emit(.token("New text. "), step(.completed), .token("After."), step(.started, id: "c2"), step(.completed, id: "c2"), .completed)
    await backend.end()
    try await waitUntil { !store.anyTurnRunning }

    let rows = bot.messages
    #expect(rows.map(\.role) == [.user, .assistant, .user, .assistant], "[user, assistant(part before), steer, assistant(rest)]")
    #expect(rows[1].content == "Before. " && rows[1].metadata[TurnKey.part] == "1" && rows[1].turnState == .finished)
    #expect(rows[2].isSteer && rows[2].metadata["steer"] == "delivered" && SteerCopy.caption(rows[2]) == "Delivered")
    #expect(rows[3].content == "New text. After." && rows[3].metadata[TurnKey.part] == "2" && rows[3].turnState == .finished && !rows[3].isStreaming)
    #expect(rows[1].activity?.total == 1 && rows[3].activity?.total == 1, "steps after delivery land on the new row")
    #expect(SidebarFragment.text(messages: rows, draft: nil, isWorking: false, archiveNewest: nil) == "New text. After.")

    let reloaded = try #require(AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults()).bots.first)
    #expect(reloaded.messages.map(\.content) == ["go", "Before. ", "use metric", "New text. After."])
    #expect(reloaded.messages.map { $0.metadata[TurnKey.part] } == [nil, "1", nil, "2"])
}

@MainActor @Test func aSteerDeliveredMidReplyStripsCumulativeReplacesFromEarlierParts() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    #expect(store.send(text: "go"))
    try await backend.calls.wait { $0.contains("send:go") }
    await backend.emit(.replace("First paragraph."), step(.started))
    try await waitUntil { store.soleTurn?.steerAvailable == true && store.soleTurn?.assistant?.content == "First paragraph." }

    #expect(store.send(text: "use metric"))
    try await backend.calls.wait { $0.contains("steer:use metric") }
    try await waitUntil { bot.messages.last?.metadata["steer"] == "delivered" }

    await backend.emit(step(.completed), .replace("First paragraph.\n\nSecond paragraph in metric."), step(.started, id: "c2"))
    try await waitUntil { bot.messages.count == 4 && bot.messages[3].content == "Second paragraph in metric." }

    #expect(store.send(text: "just the number"))
    try await backend.calls.wait { $0.contains("steer:just the number") }
    try await waitUntil { bot.messages.last?.metadata["steer"] == "delivered" }

    // A final replace that does not repeat earlier prefixes still lands whole in the new part.
    await backend.emit(step(.completed, id: "c2"), .replace("42"), .completed)
    await backend.end()
    try await waitUntil { !store.anyTurnRunning }

    #expect(bot.messages.map(\.content) == ["go", "First paragraph.", "use metric", "Second paragraph in metric.", "just the number", "42"])
    #expect(bot.messages.map { $0.metadata[TurnKey.part] } == [nil, "1", nil, "2", nil, "3"])
}

@MainActor @Test func multiSelectDuringBlockedCodexTurnStaysGuidance() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    store.defaults.set(false, forKey: HerdrBackend.botSteerKey(bot.id))
    #expect(store.herdrSteers(bot))
    #expect(store.defaults.object(forKey: HerdrBackend.botSteerKey(bot.id)) != nil)
    let question = "Which fixture folders?"
    let source = ChatMessage(role: .assistant, content: "```choices-multiple\n\(question)\n- A\n- B\n```")
    try await startSteerableTurn(store, backend, running: true)
    // The question must follow "go", which would otherwise answer it in chat.
    bot.messages.append(source)
    store.markAutoSwitch(bot)
    store.herdrTurnStatus(.blocked(program: "Codex"), for: bot)
    let block = try #require(ChatCardParser.parse(source.content).first)
    #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: source.id, index: 0,
                                   expected: block, choice: .multiple(["B", "A"], other: "")))
    let receipt = try #require(bot.messages.last)
    try await waitUntil { receipt.metadata[SteerKey.steer] == "delivered" }
    #expect(receipt.replyToID == source.id && receipt.content == "A\nB")
    #expect(await backend.calls.all.last == "steer:In reply to “Steer: \(question)”\nA\nB")
    #expect(store.herdrWaits(bot).waits && store.autoSwitchPending(bot))
    await backend.emit(.completed); await backend.end()
    try await waitUntil { store.isIdle(bot) }
    #expect(await backend.streamCount == 1)
}

@MainActor @Test func groupMemberCanStartWhileAnotherMemberReceivesGuidance() async throws {
    let first = ScriptedTurnBackend(), second = ScriptedTurnBackend()
    let doc = Bot(name: "Doc"), boppy = Bot(name: "Boppy")
    let id = doc.id
    let store = AppStore(storeURL: temporaryStore(), autoStart: false,
                         backendFactory: { $0.id == id ? first : second }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.bots = [doc, boppy]
    let group = try #require(store.createGroup(name: "Fixture", memberIDs: [doc.id, boppy.id]))
    #expect(store.send(text: "@Doc read this", to: group))
    try await waitUntil { store.canSteer(in: group) }
    let card = ChatMessage(role: .assistant, content: "```choices\nWhich fixture?\n- A\n- B\n```", authorID: boppy.id)
    group.messages.insert(card, at: 0)
    let block = try #require(ChatCardParser.parse(card.content).first)
    #expect(store.performCardAction(target: .group(groupID: group.id, botID: boppy.id),
                                   sourceID: card.id, index: 0, expected: block, choice: .option("B")))
    try await second.calls.wait { $0.contains { $0.contains("Which fixture?") && $0.contains("B") } }
    #expect(store.send(text: "@Doc include the filename", to: group))
    try await first.calls.wait { $0.contains("steer:@Doc include the filename") }
    #expect(await second.calls.all.allSatisfy { !$0.hasPrefix("steer:") })
    await first.emit(.completed); await first.end()
    await second.emit(.completed); await second.end()
    try await waitUntil { store.isIdle(group) }
    #expect(store.turns.nextMessages.isEmpty)
}

@MainActor @Test func unconfirmedSteerAndWarningAreReconciledWhenSubsequentReplyArrives() async throws {
    let backend = ScriptedTurnBackend(steerFails: true, steerError: .http(502, "lost response"))
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    #expect(store.send(text: "shorter"))
    try await waitUntil { bot.messages.contains { $0.metadata[SteerKey.steer] == "uncertain" } }
    let bubble = try #require(bot.messages.first { $0.content == "shorter" })
    let warningText = BackendError.http(502, "lost response").localizedDescription
    #expect(bot.messages.contains { $0.role == .system && $0.content == warningText })

    await backend.emit(.completed); await backend.end()
    try await waitUntil { store.isIdle(bot) }

    // Genuine unconfirmed delivery with no subsequent reply still shows the warning.
    #expect(bubble.metadata[SteerKey.steer] == "uncertain")
    #expect(bot.messages.contains { $0.role == .system && $0.content == warningText })

    // A subsequent non-empty assistant reply lands after the steer and warning row.
    let reply = ChatMessage(role: .assistant, content: "Got it — keeping it brief.", turnState: .finished)
    bot.messages.append(reply)
    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(bubble.metadata[SteerKey.steer] == "delivered")
    #expect(SteerCopy.caption(bubble) == "Delivered")
    #expect(!bot.messages.contains { $0.role == .system && $0.content == warningText })
}

@MainActor @Test func unconfirmedSteerIsReconciledByServerCorrelationAndNotByUnrelatedUserTurn() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Dekreta", backend: .herdr)
    store.bots = [bot]

    let steer = ChatMessage(role: .user, content: "check logs too", metadata: [SteerKey.steer: "uncertain"])
    let warningText = try #require(HerdrClient.Failure.unconfirmedDelivery.errorDescription)
    let warning = ChatMessage(role: .system, content: warningText, metadata: [TurnKey.tone: "warning"])
    let nextUser = ChatMessage(role: .user, content: "unrelated question")
    let nextReply = ChatMessage(role: .assistant, content: "Answer to unrelated question", turnState: .finished)
    bot.messages = [steer, warning, nextUser, nextReply]

    // An intervening non-steer user turn's reply does not falsely confirm the earlier uncertain steer.
    #expect(!store.reconcileUncertainSteers(in: bot))
    #expect(steer.metadata[SteerKey.steer] == "uncertain")
    #expect(bot.messages.contains { $0 === warning })

    // Explicit server correlation to the steer confirms it and clears the warning.
    nextReply.replyToID = steer.id
    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(steer.metadata[SteerKey.steer] == "server")
    #expect(!bot.messages.contains { $0 === warning })
}

@MainActor @Test func unconfirmedSteerBelowOriginAssistantIsReconciledByOriginReplyTimestampButNotEarlierTaskReply() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Dekreta", backend: .herdr)
    store.bots = [bot]

    let t0 = Date(timeIntervalSince1970: 1_700_000_000)
    let firstUser = ChatMessage(role: .user, content: "deploy app", createdAt: t0, metadata: [AppStore.herdrTaskIDKey: "srv:100"])
    let originReply = ChatMessage(role: .assistant, content: "Deploying now...", createdAt: t0.addingTimeInterval(1), turnState: .finished)
    let steer = ChatMessage(role: .user, content: "change the voice", createdAt: t0.addingTimeInterval(20),
                            metadata: [SteerKey.steer: "uncertain", TurnReplyText.origin: originReply.id.uuidString])
    let warningText = try #require(HerdrClient.Failure.unconfirmedDelivery.errorDescription)
    let warning = ChatMessage(role: .system, content: warningText, metadata: [TurnKey.tone: "warning"])
    bot.messages = [firstUser, originReply, steer, warning]

    // Reply explicitly answering the earlier non-steer task (srv:100) must not confirm the steer.
    AppStore.recordHerdrReplyTimestamp(t0.addingTimeInterval(30), on: originReply, replyToId: 100, serverID: "srv", in: bot.messages)
    #expect(!store.reconcileUncertainSteers(in: bot))
    #expect(steer.metadata[SteerKey.steer] == "uncertain")
    #expect(bot.messages.contains { $0 === warning })

    // A later reply answering the steer (e.g. replyToId 101) confirms the steer on its origin row and clears the warning.
    AppStore.recordHerdrReplyTimestamp(t0.addingTimeInterval(45), on: originReply, replyToId: 101, serverID: "srv", in: bot.messages)
    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(steer.metadata[SteerKey.steer] == "delivered")
    #expect(!bot.messages.contains { $0 === warning })
}

@MainActor @Test func ambiguousNotSentRowAndNeedsAttentionClearWhenConfirmedReplyArrives() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "SwarmHub", backend: .herdr)
    store.bots = [bot]

    let user = ChatMessage(role: .user, content: "status check")
    let ambiguousReply = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString, TurnKey.ambiguous: "1", TurnKey.why: "error"], turnState: .notSent)
    let warningText = try #require(HerdrClient.Failure.unconfirmedDelivery.errorDescription)
    let warning = ChatMessage(role: .system, content: warningText, metadata: [TurnKey.tone: "warning"])
    bot.messages = [user, ambiguousReply, warning]
    #expect(store.needsAttention(bot))

    let recovered = ChatMessage(role: .assistant, content: "All services healthy.", turnState: .finished)
    bot.messages.append(recovered)
    #expect(!store.reconcileUncertainSteers(in: bot))
    #expect(ambiguousReply.turnState == .notSent && ambiguousReply.metadata[TurnKey.ambiguous] == "1")
    recovered.replyToID = user.id
    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(ambiguousReply.metadata[TurnKey.why] == nil)
    #expect(ambiguousReply.turnState == .finished)
    #expect(ambiguousReply.metadata[TurnKey.ambiguous] == nil)
    #expect(!bot.messages.contains { $0 === warning })
    #expect(!store.needsAttention(bot))
}

@MainActor @Test func laterReplyLinkedToEarlierTaskDoesNotConfirmUncertainSteerOrAmbiguousRow() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Dekreta", backend: .herdr)
    store.bots = [bot]

    let firstUser = ChatMessage(role: .user, content: "deploy app")
    let steer = ChatMessage(role: .user, content: "check logs too", metadata: [SteerKey.steer: "uncertain"])
    let warningText = try #require(HerdrClient.Failure.unconfirmedDelivery.errorDescription)
    let steerWarning = ChatMessage(role: .system, content: warningText, metadata: [TurnKey.tone: "warning", TurnKey.deliveryWarningFor: steer.id.uuidString])
    let secondUser = ChatMessage(role: .user, content: "status check")
    let ambiguousReply = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: secondUser.id.uuidString, TurnKey.ambiguous: "1", TurnKey.why: "error"], turnState: .notSent)
    let ambiguousWarning = ChatMessage(role: .system, content: warningText, metadata: [TurnKey.tone: "warning", TurnKey.deliveryWarningFor: secondUser.id.uuidString])
    let earlierTaskReply = ChatMessage(role: .assistant, content: "Deploy finished.", turnState: .finished)
    earlierTaskReply.replyToID = firstUser.id

    bot.messages = [firstUser, steer, steerWarning, earlierTaskReply]
    #expect(!store.reconcileUncertainSteers(in: bot))
    #expect(steer.metadata[SteerKey.steer] == "uncertain")
    #expect(bot.messages.contains { $0 === steerWarning })

    bot.messages = [firstUser, secondUser, ambiguousReply, ambiguousWarning, earlierTaskReply]
    #expect(!store.reconcileUncertainSteers(in: bot))
    #expect(ambiguousReply.turnState == .notSent)
    #expect(ambiguousReply.metadata[TurnKey.ambiguous] == "1")
    #expect(bot.messages.contains { $0 === ambiguousWarning })
}

@MainActor @Test func reconcilingOneSteerPreservesIdenticalSteerWarningAndUnrelatedSystemNotices() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Dekreta", backend: .herdr)
    store.bots = [bot]

    let steer1 = ChatMessage(role: .user, content: "check logs", metadata: [SteerKey.steer: "uncertain"])
    let steer1Warning = ChatMessage(role: .system, content: "Lost connection", metadata: [TurnKey.tone: "warning", TurnKey.deliveryWarningFor: steer1.id.uuidString])
    let unrelatedNotice = ChatMessage(role: .system, content: "Rate limit approaching", metadata: [TurnKey.tone: "warning"])
    let steer1RestartNote = ReconcileNote.line(ReconcileNote.uncertainQueuePrefix + steer1.content)
    steer1RestartNote.metadata[TurnKey.deliveryWarningFor] = steer1.id.uuidString

    let steer2 = ChatMessage(role: .user, content: "check logs", metadata: [SteerKey.steer: "uncertain"])
    let steer2Warning = ChatMessage(role: .system, content: "Lost connection", metadata: [TurnKey.tone: "warning", TurnKey.deliveryWarningFor: steer2.id.uuidString])
    let steer2RestartNote = ReconcileNote.line(ReconcileNote.uncertainQueuePrefix + steer2.content)
    steer2RestartNote.metadata[TurnKey.deliveryWarningFor] = steer2.id.uuidString

    let replyToSteer1 = ChatMessage(role: .assistant, content: "Checked logs.", turnState: .finished)
    replyToSteer1.replyToID = steer1.id

    bot.messages = [steer1, steer1Warning, unrelatedNotice, steer1RestartNote, steer2, steer2Warning, steer2RestartNote, replyToSteer1]
    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(steer1.metadata[SteerKey.steer] == "server")
    #expect(!bot.messages.contains { $0 === steer1Warning })
    #expect(!bot.messages.contains { $0 === steer1RestartNote })
    #expect(bot.messages.contains { $0 === unrelatedNotice })
    #expect(steer2.metadata[SteerKey.steer] == "uncertain")
    #expect(bot.messages.contains { $0 === steer2Warning })
    #expect(bot.messages.contains { $0 === steer2RestartNote })
}

@MainActor @Test func confirmedSteerRetiresQueueJournalRecordAndRestoreDoesNotRecreateWarning() throws {
    let url = temporaryStore()
    let defaults = isolatedDefaults()
    let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let bot = Bot(name: "Dekreta", backend: .herdr)
    store.bots = [bot]

    let steer = ChatMessage(role: .user, content: "check logs", metadata: [SteerKey.steer: "uncertain"])
    let restartNote = ReconcileNote.line(ReconcileNote.uncertainQueuePrefix + steer.content)
    restartNote.metadata[TurnKey.deliveryWarningFor] = steer.id.uuidString
    let reply = ChatMessage(role: .assistant, content: "Done.", turnState: .finished)
    reply.replyToID = steer.id
    bot.messages = [steer, restartNote, reply]

    let record = NextMessageRecord(id: UUID(), anchorID: steer.id, kind: .steer, text: steer.content, state: .uncertain)
    try store.journal().put(record, kind: AppStore.nextMessageKind, id: record.id.uuidString)
    store.saveNow()

    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(steer.metadata[SteerKey.steer] == "server")
    #expect(!bot.messages.contains { $0 === restartNote })

    let recordsAfterReconcile = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
    #expect(recordsAfterReconcile.first { $0.id == record.id }?.state == .removed)
    store.saveNow()

    // Even if an uncertain record remained in the journal for an already-confirmed steer, restoreNextMessages skips recreating the warning.
    try store.journal().put(record, kind: AppStore.nextMessageKind, id: record.id.uuidString)
    let reopened = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let reopenedBot = try #require(reopened.bots.first)
    #expect(!reopenedBot.messages.contains { $0.role == .system && $0.content.hasPrefix(ReconcileNote.uncertainQueuePrefix) })
    let recordsAfterRestore = try reopened.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
    #expect(recordsAfterRestore.first { $0.id == record.id }?.state == .removed)
}

@MainActor @Test func reconcileSteerDeliveryCoalescedWithAnEarlierMessage() {
    let (store, bot) = steerStore(ScriptedTurnBackend())
    let earlier = ChatMessage(role: .user, content: "Run the checks")
    let later = ChatMessage(role: .user, content: "Include lints")
    let failed = ChatMessage(role: .assistant, content: "", metadata: [
        TurnKey.forUser: later.id.uuidString, TurnKey.ambiguous: "1"
    ], turnState: .notSent)
    let reply = ChatMessage(role: .assistant, content: "Tests and lints passed.", metadata: [
        "sharedWorkspaceQuestionIDs": [earlier.id, later.id].map(\.uuidString).joined(separator: ",")
    ], turnState: .finished)
    bot.messages = [earlier, later, failed, reply]

    #expect(store.reconcileUncertainSteers(in: bot))
    #expect(failed.turnState == .finished && failed.metadata[TurnKey.why] == "later")
    #expect(failed.metadata[TurnKey.ambiguous] == nil)
    #expect(!store.reconcileUncertainSteers(in: bot))
    #expect(failed.turnState == .finished)
}
