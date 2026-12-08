import Foundation
import Testing
@testable import AgentApp

// P32 item 9: a failed steer offers "Send as next message"; the text goes out as a normal message once the running
// turn (or group round) ends, at once when nothing runs. Scripted backend; no network.

@MainActor @Test func aFailedSteerResendsItsOriginalMessageWithoutAStaleAcknowledgement() async throws {
    let backend = ScriptedTurnBackend(steerFails: true)
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: true)
    let file = ChatAttachment(id: UUID(), kind: .text, name: "notes.txt", mimeType: "text/plain", byteCount: 5, text: "notes")
    let original = ChatMessage(role: .user, content: "fix it", metadata: [QuickAckKey.held: "1"], attachments: [file])
    let sentence = "I’ll add this to my current work."
    bot.messages.append(original)
    let bubble = store.sendHeldRows([original], bot: bot, sentence: sentence, ack: .forwarded)
    try await waitUntil { bubble.metadata[SteerKey.steer] == "failed" }
    #expect(SteerCopy.caption(bubble) == "Not delivered")
    #expect(store.canSendAsNextMessage(bubble))
    #expect(bubble.failedSteerRecipient == bot.id && store.hasConfirmedSendFailure(bot))
    #expect(bubble.metadata[QuickAckKey.sentence] == nil && bubble.metadata[QuickAckKey.forwarded] == nil)
    store.storeAcknowledgement(sentence, on: bubble, bot: bot)
    #expect(bubble.metadata[QuickAckKey.sentence] == nil)

    // Still streaming: queued, nothing sent yet, the button is gone.
    #expect(store.sendAsNextMessage(bubble))
    store.storeAcknowledgement(sentence, on: bubble, bot: bot)
    #expect(bubble.metadata[SteerKey.steer] == "next" && !store.canSendAsNextMessage(bubble))
    #expect(SteerCopy.caption(bubble) == "Sends as the next message when the answer ends")
    #expect(bubble.metadata[QuickAckKey.sentence] == nil)
    #expect(await backend.calls.all.filter { $0.hasPrefix("send:") } == ["send:go"])

    await backend.emit(step(.completed), .token("Done."), .completed); await backend.end(stream: 1)
    let resent = "send:" + AttachmentEncoder.compose(text: original.content, attachments: [file])
    try await backend.calls.wait { $0.contains(resent) }
    #expect(bubble.metadata[SteerKey.explicitNext] == "1" && !bubble.isSteer)
    store.storeAcknowledgement(sentence, on: bubble, bot: bot)
    #expect(bubble.metadata[QuickAckKey.sentence] == nil && bubble.modelText == "fix it")
    let users = bot.messages.filter { $0.role == .user }
    #expect(users.map(\.content) == ["go", "fix it"])
    #expect(users.last === original && original.attachments == [file])
    #expect(bot.messages.last?.role == .assistant && bot.messages.last?.isStreaming == true)
    await backend.emit(.token("Fixed."), .completed); await backend.end()
    try await waitUntil { !store.anyTurnRunning }
    #expect(await backend.calls.all.filter { $0.hasPrefix("send:") } == ["send:go", resent])
    #expect(store.turns.nextMessages.isEmpty)
}

@MainActor @Test func pressedWhileIdleItSendsAtOnce() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    let bubble = ChatMessage(role: .user, content: "later", metadata: [SteerKey.steer: "failed"])
    bot.messages = [ChatMessage(role: .user, content: "go"), ChatMessage(role: .assistant, content: "ok"), bubble]
    #expect(store.sendAsNextMessage(bubble))
    try await backend.calls.wait { $0.contains("send:later") }
    #expect(bubble.metadata[SteerKey.explicitNext] == "1" && !bubble.isSteer)
    await backend.end(); try await waitUntil { !store.anyTurnRunning }
}

@MainActor @Test func onlyFailedSteersOfferIt() {
    let (store, bot) = steerStore(ScriptedTurnBackend())
    let delivered = ChatMessage(role: .user, content: "a", metadata: [SteerKey.steer: "delivered"])
    let plain = ChatMessage(role: .user, content: "b")
    let leftOver = ChatMessage(role: .user, content: "c", metadata: [SteerKey.steer: "next"])
    let stray = ChatMessage(role: .user, content: "d", metadata: [SteerKey.steer: "failed"])
    bot.messages = [delivered, plain, leftOver]
    #expect(!store.canSendAsNextMessage(delivered) && !store.canSendAsNextMessage(plain))
    #expect(store.canSendAsNextMessage(leftOver), "a queued text lost to a quit offers the button again")
    #expect(!store.canSendAsNextMessage(stray) && !store.sendAsNextMessage(stray), "not in any chat")
}

@MainActor @Test func aFailedGroupSteerIsSentToTheGroupAfterTheRound() async throws {
    let backend = ScriptedTurnBackend(steerFails: true)
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let dmt = Bot(name: "DMT", backend: .herdr), achilles = Bot(name: "Achilles", backend: .herdr)
    store.bots = [dmt, achilles]
    let group = try #require(store.createGroup(name: "Pair", memberIDs: [dmt.id, achilles.id]))
    #expect(store.send(text: "@DMT hello", to: group))
    try await backend.calls.wait { $0.contains { $0.hasPrefix("send:") } }
    await backend.emit(.token("Before. "))
    try await waitUntil { (store.soleTurn?.steerAvailable == true) && store.soleTurn?.assistant?.content == "Before. " }
    #expect(store.send(text: "@DMT shorter", to: group))
    try await waitUntil { group.messages.contains { $0.metadata[SteerKey.steer] == "failed" } }
    let bubble = try #require(group.messages.first { $0.metadata[SteerKey.steer] == "failed" })
    #expect(store.sendAsNextMessage(bubble) && bubble.metadata[SteerKey.steer] == "next")

    await backend.emit(.token("After."), .completed); await backend.end(stream: 1)
    try await waitUntil { await backend.streamCount == 2 }
    #expect(bubble.metadata[SteerKey.explicitNext] == "1" && !bubble.isSteer)
    #expect(group.messages.filter { $0.role == .user && !$0.isSteer }.map(\.content) == ["@DMT hello", "@DMT shorter"])
    await backend.emit(.token("Shorter."), .completed); await backend.end()
    try await waitUntil { !store.anyTurnRunning }
    #expect(group.messages.last { $0.role == .assistant }?.authorID == dmt.id)
}

@MainActor @Test func isTurnUnavailableSteerErrorMatchesOnlyEndedTurnErrors() {
    let (store, _) = steerStore(ScriptedTurnBackend())
    #expect(store.isTurnUnavailableSteerError(BackendError.unavailable(SteerCopy.endedFirst)))
    #expect(store.isTurnUnavailableSteerError(BackendError.http(409, "The intended turn is no longer available.")))
    #expect(store.isTurnUnavailableSteerError(HerdrClient.Failure.http(409, "The intended turn is no longer available.")))
    #expect(store.isTurnUnavailableSteerError(BackendError.unavailable("This turn is not ready for live guidance.")))

    #expect(!store.isTurnUnavailableSteerError(BackendError.unavailable("This recipient is unavailable.")))
    #expect(!store.isTurnUnavailableSteerError(BackendError.unavailable("This recipient left the group.")))
    #expect(!store.isTurnUnavailableSteerError(HerdrClient.Failure.http(409, "No steerable session.")))
    #expect(!store.isTurnUnavailableSteerError(HerdrClient.Failure.http(409, "The selected workspace cannot receive this follow-up.")))
    #expect(!store.isTurnUnavailableSteerError(BackendError.http(409, "steer broke (steer_failed)")))
    #expect(!store.isTurnUnavailableSteerError(BackendError.http(502, "The intended turn is no longer available.")))
}

@MainActor @Test func turnUnavailable409SteerAutoPromotesToNextMessageWithNoWarningOrFailure() async throws {
    let backend = ScriptedTurnBackend(
        steerFails: true,
        steerError: .http(409, "The intended turn is no longer available.")
    )
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: true)

    #expect(store.send(text: "follow up now"))
    let bubble = try #require(bot.messages.first { $0.content == "follow up now" })

    // While the first turn is still running, the 409 turn-unavailable steer is auto-promoted to "next"
    // with NO failed badge and NO warning row.
    try await waitUntil { bubble.metadata[SteerKey.steer] == "next" }
    #expect(!store.hasConfirmedSendFailure(bot))
    #expect(!bot.messages.contains { $0.role == .system && $0.content.contains("no longer available") })
    #expect(store.turns.nextMessages.contains { $0.bubble === bubble })

    // As soon as the first turn finishes, the promoted message sends automatically as the next turn.
    await backend.emit(step(.completed), .token("First done."), .completed)
    await backend.end(stream: 1)
    try await backend.calls.wait { $0.contains("send:follow up now") }
    #expect(!bubble.isSteer && bubble.metadata[SteerKey.steer] == nil)
    #expect(!bot.messages.contains { $0.role == .system && $0.content.contains("no longer available") })

    await backend.emit(.token("Second done."), .completed)
    await backend.end()
    try await waitUntil { store.isIdle(bot) }
    #expect(await backend.calls.all == ["send:go", "steer-failed:follow up now", "send:follow up now"])
    #expect(bot.messages.filter { $0.role == .user }.map(\.content) == ["go", "follow up now"])
    #expect(store.turns.nextMessages.isEmpty)
}

@MainActor @Test func lateTurnUnavailable409AfterTurnEndedSendsImmediatelyWithNoWarning() async throws {
    let backend = ScriptedTurnBackend(
        steerFails: true,
        steerError: .http(409, "The intended turn is no longer available.")
    )
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    await backend.holdSteers()

    #expect(store.send(text: "caught right at turn end"))
    try await backend.calls.wait { $0.contains("steer-held:caught right at turn end") }
    let bubble = try #require(bot.messages.first { $0.content == "caught right at turn end" })

    // First turn completes while the steer RPC is in flight.
    await backend.emit(.token("Done."), .completed)
    await backend.end(stream: 1)
    try await waitUntil { store.isIdle(bot) }

    // Server answers 409 "The intended turn is no longer available." -> promotes and dispatches immediately!
    await backend.releaseSteers()
    try await backend.calls.wait { $0.contains("send:caught right at turn end") }
    #expect(!bubble.isSteer && bubble.metadata[SteerKey.steer] == nil)
    #expect(!store.hasConfirmedSendFailure(bot))
    #expect(!bot.messages.contains { $0.role == .system && $0.content.contains("no longer available") })

    await backend.emit(.token("Handled!"), .completed)
    await backend.end()
    try await waitUntil { store.isIdle(bot) }
    #expect(bot.messages.filter { $0.role == .user }.map(\.content) == ["go", "caught right at turn end"])
    #expect(store.turns.nextMessages.isEmpty)
}

@MainActor @Test func localTurnEndedFirstRaceAutoSendsAsNextMessageWithNoWarning() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: false)
    await backend.holdSteers()

    // First steer holds the serial steer chain while the second steer waits behind `preceding`.
    #expect(store.send(text: "first steer"))
    try await backend.calls.wait { $0.contains("steer-held:first steer") }
    #expect(store.send(text: "second steer"))
    let second = try #require(bot.messages.first { $0.content == "second steer" })

    // Turn finishes while first steer is still in flight; when released, second steer hits the local
    // `SteerCopy.endedFirst` guard and must auto-promote + send immediately with no warning row.
    await backend.emit(.token("Done."), .completed)
    await backend.end(stream: 1)
    try await waitUntil { store.isIdle(bot) }

    await backend.releaseSteers()
    try await backend.calls.wait { $0.contains("send:second steer") }
    #expect(!second.isSteer && second.metadata[SteerKey.steer] == nil)
    #expect(!store.hasConfirmedSendFailure(bot))
    #expect(!bot.messages.contains { $0.role == .system && $0.content == SteerCopy.endedFirst })

    await backend.emit(.token("Second reply."), .completed)
    await backend.end()
    try await waitUntil { store.isIdle(bot) }
    #expect(store.turns.nextMessages.isEmpty)
}
