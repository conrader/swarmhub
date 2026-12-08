import Foundation
import Testing
@testable import AgentApp

// A queued message whose predecessor certainly failed (reply `notSent`, not ambiguous, no Retry running) goes without
// it, with a note, instead of holding its chat until someone presses Retry on the old row. Scripted backends; no network.

@MainActor struct FailedPredecessorQueueTests {
    let modelCheckFailure = BackendError.unavailable("The running agent changed while checking its model.")

    func reopen(_ url: URL, _ backend: ScriptedTurnBackend) -> (AppStore, Bot) {
        let store = AppStore(storeURL: url, autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = store.bots[0]; store.selectedBot = bot
        return (store, bot)
    }

    @Test func aFailedPredecessorReleasesItsFollowerWithANoteAndKeepsItsRetry() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, chat) = steerStore(backend)
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        #expect(store.send(text: "Second"))
        #expect(store.send(text: "Third"))
        let first = try #require(chat.messages.first { $0.role == .user && $0.content == "First" })
        #expect(store.turns.nextMessages.first?.predecessor == .message(first.id))
        await backend.fail(modelCheckFailure)
        try await backend.calls.wait { $0 == ["send:First", "send:Second"] }
        let failed = try #require(chat.messages.first { $0.role == .assistant && $0.metadata[TurnKey.forUser] == first.id.uuidString })
        #expect(failed.turnState == .notSent && failed.metadata[TurnKey.why] == "error" && failed.metadata[TurnKey.ambiguous] == nil)
        #expect(store.canRetry(failed))
        let second = try #require(chat.messages.first { $0.role == .user && $0.content == "Second" })
        // On Second's turn: below it (its reply row goes directly under it) and above Third.
        let index = try #require(chat.messages.firstIndex { $0 === second })
        let third = try #require(chat.messages.firstIndex { $0.role == .user && $0.content == "Third" })
        #expect(chat.messages[(index + 1)..<third].contains { $0.content == TurnWaitCopy.predecessorFailed })
        #expect(chat.messages.filter { $0.content == TurnWaitCopy.predecessorFailed }.count == 1)
        await backend.emit(.token("Two"), .completed); await backend.end()
        try await backend.calls.wait { $0 == ["send:First", "send:Second", "send:Third"] }
        await backend.emit(.token("Three"), .completed); await backend.end()
        try await waitUntil { store.isIdle(chat) && !store.hasWaitingTurn(in: chat) }
        #expect(chat.messages.filter { $0.content == TurnWaitCopy.predecessorFailed }.count == 1, "Third followed a finished reply")
        #expect(failed.turnState == .notSent && store.canRetry(failed))
        // The failed row's Retry still works later, as its own turn.
        store.retry(failed)
        try await backend.calls.wait { $0.count == 4 }
        await backend.emit(.token("One"), .completed); await backend.end()
        try await waitUntil { store.isIdle(chat) }
        #expect(failed.turnState == .finished)
    }

    @Test func aRetryInFlightHoldsTheFollower() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, chat) = steerStore(backend)
        let first = ChatMessage(role: .user, content: "First")
        let failed = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: first.id.uuidString, TurnKey.why: "error"], turnState: .notSent)
        chat.messages = [first, failed]
        store.retry(failed)
        try await backend.calls.wait { $0.count == 1 }
        #expect(store.send(text: "Second"))
        #expect(store.turns.nextMessages.first?.predecessor == .message(first.id))
        store.sendQueuedNextMessage()
        #expect(backend.calls.all.count == 1 && store.hasWaitingTurn(in: chat))
        await backend.emit(.token("One"), .completed); await backend.end()
        try await backend.calls.wait { $0.count == 2 && $0.last == "send:Second" }
        #expect(!chat.messages.contains { $0.content == TurnWaitCopy.predecessorFailed })
        await backend.emit(.completed); await backend.end()
        try await waitUntil { store.isIdle(chat) }
    }

    @Test func anAmbiguousFailureStillHolds() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, chat) = steerStore(backend)
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        #expect(store.send(text: "Second"))
        await backend.fail(HerdrClient.Failure.unconfirmedDelivery)
        try await waitUntil { store.isIdle(chat) }
        store.sendQueuedNextMessage()
        #expect(backend.calls.all == ["send:First"] && store.hasWaitingTurn(in: chat))
        store.turns.nextMessages = []
    }

    /// The drain runs on every turn end: a queue held behind a recent message must not rescan a long chat each time.
    /// Twenty held messages cost about the same per drain over 10,000 rows as over 100 (before: ~3.7 s per 500 drains).
    @Test func aHeldQueueInALongChatCostsLittlePerDrain() async throws {
        func drainCost(oldRows: Int) async throws -> Duration {
            let backend = ScriptedTurnBackend(steerless: true), (store, chat) = steerStore(backend)
            var history: [ChatMessage] = []
            for i in 0..<(oldRows / 2) {
                let user = ChatMessage(role: .user, content: "Old \(i)")
                history.append(user)
                history.append(ChatMessage(role: .assistant, content: "Done \(i)", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .finished))
            }
            chat.messages = history
            #expect(store.send(text: "Running"))
            try await backend.calls.wait { $0 == ["send:Running"] }
            for i in 1...20 { #expect(store.send(text: "Queued \(i)")) }
            #expect(store.turns.nextMessages.count == 20 && chat.messages.count > oldRows)
            let clock = ContinuousClock(), start = clock.now
            for _ in 0..<500 { store.sendQueuedNextMessage() }
            let elapsed = clock.now - start
            #expect(backend.calls.all == ["send:Running"] && store.turns.nextMessages.count == 20)
            store.turns.nextMessages = []
            await backend.emit(.completed); await backend.end()
            try await waitUntil { store.isIdle(chat) }
            return elapsed
        }
        let short = try await drainCost(oldRows: 100), long = try await drainCost(oldRows: 10_000)
        #expect(long < short * 3 + .milliseconds(150), "500 drains: \(short) over 100 rows, \(long) over 10,000 rows")
    }

    /// The person's chat: one failed image message and sixteen messages saved behind it by an older build.
    @Test func aRestoredQueueBehindAFailedMessageDrainsInOrderAfterLaunch() async throws {
        let url = temporaryStore(), backend = ScriptedTurnBackend(steerless: true)
        let (writer, bot) = steerStore(backend, url: url)
        let first = ChatMessage(role: .user, content: "Image")
        let failed = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: first.id.uuidString, TurnKey.why: "error"], turnState: .notSent)
        bot.messages = [first, failed]
        var previous = first, records: [NextMessageRecord] = []
        for i in 1...16 {
            let row = ChatMessage(role: .user, content: "Follow-up \(i)", metadata: [TurnWaitCopy.key: "waiting"])
            bot.messages.append(row)
            bot.messages.append(ChatMessage(role: .system, content: i == 1 ? TurnWaitCopy.afterAnswer : TurnWaitCopy.behind, metadata: [TurnWaitCopy.key: "line"]))
            records.append(NextMessageRecord(id: UUID(), anchorID: row.id, kind: .turn, text: row.content, state: .waiting, predecessor: .message(previous.id)))
            previous = row
        }
        writer.save()
        for record in records { try writer.journal().put(record, kind: AppStore.nextMessageKind, id: record.id.uuidString) }

        let (store, chat) = reopen(url, backend)
        #expect(store.turns.nextMessages.count == 16 && store.turns.nextMessages.allSatisfy(\.restored))
        store.resumeRestoredNextMessages()
        for i in 1...16 {
            try await backend.calls.wait { $0.count == i && $0.last == "send:Follow-up \(i)" }
            await backend.emit(.token("Answer \(i)"), .completed); await backend.end()
        }
        try await waitUntil { store.isIdle(chat) && !store.hasWaitingTurn(in: chat) }
        #expect(backend.calls.all == (1...16).map { "send:Follow-up \($0)" })
        #expect(chat.messages.filter { $0.content == TurnWaitCopy.predecessorFailed }.count == 1)
        #expect(!chat.messages.contains { $0.metadata[TurnWaitCopy.key] != nil })
        let failedRow = try #require(chat.messages.first { $0.id == failed.id })
        #expect(failedRow.turnState == .notSent && store.canRetry(failedRow))
        let (again, saved) = reopen(url, backend)
        again.resumeRestoredNextMessages()
        #expect(again.isIdle(saved) && !again.hasWaitingTurn(in: saved) && backend.calls.all.count == 16)
    }

    @Test func anErroredSessionEndSettlesTurnAndUnblocksQueue() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, chat) = steerStore(backend)
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        #expect(store.send(text: "Second"))
        let first = try #require(chat.messages.first { $0.role == .user && $0.content == "First" })
        let second = try #require(chat.messages.first { $0.role == .user && $0.content == "Second" })
        let detail = "FAILED_PRECONDITION (code 400): User location is not supported for the API use."
        await backend.fail(StreamBreak(delivered: true, underlying: HerdrClient.Failure.agentError(detail)))
        try await waitUntil { store.isIdle(chat) && !store.hasWaitingTurn(in: chat) && !store.anyTurnRunning }
        let errored = try #require(chat.messages.first { $0.role == .assistant && $0.metadata[TurnKey.forUser] == first.id.uuidString })
        #expect(errored.turnState == .incomplete && errored.metadata[TurnKey.why] == "error")
        #expect(errored.deliveryReceipt == nil)
        #expect(chat.messages.contains { $0.role == .system && $0.content == "\(chat.name): \(detail)" })
        #expect(chat.messages.contains { $0.role == .system && $0.content == TurnWaitCopy.predecessorNotConfirmed })
        #expect(store.turns.nextMessages.isEmpty && store.canSendAsNextMessage(second))
        #expect(store.send(text: "Fresh"))
        try await backend.calls.wait { $0 == ["send:First", "send:Fresh"] }
        await backend.emit(.token("Recovered"), .completed); await backend.end()
        try await waitUntil { store.isIdle(chat) && !store.hasWaitingTurn(in: chat) && !store.anyTurnRunning }
        #expect(chat.messages.contains { $0.role == .assistant && $0.turnState == .finished && $0.content == "Recovered" })
    }
}
