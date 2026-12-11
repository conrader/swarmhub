import Foundation
import Testing
@testable import AgentApp

struct HerdrTunnelSendTests {
    @Test func consecutiveTimeoutsAndRecycleBackoff() {
        var health = HerdrTunnelHealth()
        let start = ContinuousClock.now
        func stalled(_ seconds: Int) -> Bool { health.stalled(at: start + .seconds(seconds)) }
        #expect(!stalled(0))
        health.answered()
        #expect(!stalled(1))
        #expect(stalled(2))
        health.recycled(at: start + .seconds(2))
        #expect(!stalled(3))
        #expect(!stalled(16))
        #expect(stalled(17))
    }

    @Test func timedOutReadUsesNewForwardAndTimedOutPostIsNotReplayed() async throws {
        let recovered = LockedValue<[Int]>([])
        let (host, session) = MockHTTPProtocol.serve { request in
            if request.url?.port == 49153, request.httpMethod == "GET" { return (200, ["ok": true]) }
            return (0, URLError(.timedOut))
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(host):8787")!, token: "fixture", session: session)
        client.prepare = { 8787 }
        client.recoverTunnel = { port in
            _ = recovered.swap(recovered.current + [port])
            return 49153
        }
        let status = try await client.raw(client.request("/api/workspace", method: "GET", body: nil)).status
        #expect(status == 200)
        await #expect(throws: URLError.self) {
            _ = try await client.raw(client.request("/api/agents/t7/1/messages", method: "POST", body: Data("{}".utf8)))
        }
        let requests = MockHTTPProtocol.recorded(host)
        #expect(requests.compactMap { $0.url?.port } == [8787, 49153, 8787])
        #expect(recovered.current == [8787, 8787])
    }

    @Test func warmDeliveryReadsOnlyJournalTailAndSessionChangeReadsOlderPagesAgain() async throws {
        let latest = LockedValue(20)
        let created = LockedValue(1)
        let pending = LockedValue(true)
        let reject = LockedValue(false)
        let (host, session) = MockHTTPProtocol.serve { request in
            guard let url = request.url else { return (404, [:]) }
            if url.path == "/api/workspace" {
                return (200, ["core": "c", "agents": [["name": "bot", "address": "t7", "created_ms": created.current, "state": "live"]],
                              "templates": [], "bridge": ["version": "0.2.92", "api": 3]])
            }
            if url.path.hasSuffix("/draft") { return (200, ["tools": [["seq": 3, "tool": "Bash", "detail": "", "finished": true, "failed": false]]]) }
            if url.path.hasSuffix("/messages") {
                if reject.current { return (409, ["error": "Herdr Core changed. The task was not sent."]) }
                return (200, ["task_id": 100])
            }
            if url.path.hasPrefix("/api/history/") {
                if url.query != nil {
                    return (200, ["items": [
                        ["kind": "task", "id": 1, "text": "once note"],
                        ["kind": "task", "id": 2, "text": "roster old"]
                    ]])
                }
                return (200, ["before": 10, "items": [
                    ["kind": "task", "id": 10, "text": "roster new", "state": pending.current ? "pending" : "not_sent"],
                    ["kind": "reply", "id": latest.current, "text": "older reply"]
                ] + (latest.current == 21 ? [["kind": "reply", "id": 20, "text": "earlier reply"]] : [])])
            }
            return (404, [:])
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        client.readCache = HerdrWorkspaceCache()
        _ = try await client.workspace()
        func send() async throws -> HerdrClient.Turn {
            try await client.deliver("hello", name: "bot", template: nil, once: [("once", "once note")],
                                     changing: [("roster", "roster new")])
        }
        let first = try await send()
        #expect(first.after == 20 && first.afterTool == 3 && first.submittedText == "hello")
        #expect(MockHTTPProtocol.recorded(host).filter { $0.url?.path == "/api/workspace" }.count == 1)

        _ = latest.swap(21)
        _ = pending.swap(false)
        let second = try await send()
        #expect(second.after == 21 && second.submittedText == "roster new\n\nhello")
        #expect(MockHTTPProtocol.recorded(host).filter { $0.url?.query != nil }.count == 1)

        _ = created.swap(2)
        let replacement = try await send()
        #expect(replacement.createdMs == 2 && replacement.submittedText == "roster new\n\nhello")
        #expect(MockHTTPProtocol.recorded(host).filter { $0.url?.query != nil }.count == 2)

        _ = reject.swap(true)
        await #expect(throws: HerdrClient.Failure.self) { try await send() }
        _ = reject.swap(false)
        _ = try await send()
        #expect(MockHTTPProtocol.recorded(host).filter { $0.url?.query != nil }.count == 3)
    }

    @Test(arguments: [true, false]) func ambiguousPostRetriesOnlyWithIdempotency(capable: Bool) async throws {
        let submissions = AwaitableLog<String>()
        let clientMessageID = UUID().uuidString
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [["name": "bot", "address": "t7", "created_ms": 1, "state": "live"]],
                              "templates": [], "bridge": ["version": "0.2.92", "api": 3], "message_idempotency": capable])
            case "/api/history/c/t7/1":
                return (200, ["items": [["id": 40, "kind": "task", "text": "already saved by the workspace"]]])
            case "/api/history/c/t7/1/draft":
                return (200, [:])
            case "/api/agents/t7/1/message", "/api/agents/t7/1/messages":
                let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]
                submissions.append(body?["client_message_id"] as? String ?? "")
                return submissions.all.count == 1 ? (0, URLError(.timedOut)) : (200, ["task_id": 40])
            default:
                return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        try await HerdrClient.$allowsPersonQueue.withValue(true) {
            if capable {
                let sent = try await client.deliver("hello", name: "bot", template: nil, clientMessageID: clientMessageID)
                #expect(sent.taskID == 40 && sent.after == 39)
                #expect(submissions.all == [clientMessageID, clientMessageID])
            } else {
                await #expect(throws: HerdrClient.Failure.personQueueUnconfirmed) {
                    try await client.deliver("hello", name: "bot", template: nil, clientMessageID: clientMessageID)
                }
                #expect(submissions.all == [""])
            }
        }
    }

    @Test @MainActor func deliveryNoticeClearsOnDismissResolutionAndNewTurn() async throws {
        let backend = ScriptedTurnBackend()
        let (store, bot) = steerStore(backend)
        let user = ChatMessage(role: .user, content: "first")
        let answer = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .notSent)
        bot.messages = [user, answer]
        let failure = HerdrMessageDelivery.unconfirmed.line
        store.updateHerdrDelivery(.unconfirmed, for: answer, in: bot)
        #expect(store.herdrComposerNotice(for: bot)?.contains(failure) == true)
        store.dismissHerdrDeliveryNotice(for: bot)
        #expect(store.herdrComposerNotice(for: bot)?.contains(failure) != true)
        #expect(HerdrMessageDelivery(user) == .unconfirmed)

        store.updateHerdrDelivery(.unconfirmed, for: answer, in: bot)
        store.updateHerdrDelivery(.delivered, for: answer, in: bot)
        #expect(store.herdrComposerNotice(for: bot)?.contains(failure) != true)
        store.updateHerdrDelivery(.unconfirmed, for: answer, in: bot)
        bot.messages.append(ChatMessage(role: .assistant, content: "Unrelated mission result.", turnState: .finished))
        #expect(store.herdrComposerNotice(for: bot)?.contains(failure) != true)
        let (reopened, _) = steerStore(ScriptedTurnBackend())
        reopened.bots = [bot]
        bot.messages = [user, answer]
        #expect(reopened.herdrComposerNotice(for: bot)?.contains(failure) != true)

        let target = HerdrClient.DeliveryTarget(core: "c", agent: .init(address: "t7", createdMs: 1))
        answer.metadata[TurnKey.deliveryRetryTarget] = target.metadata
        answer.metadata[TurnKey.ambiguous] = "1"
        user.metadata[TurnKey.deliveryRetryTarget] = "1"
        #expect(store.idempotentRetryRow(for: user, in: bot) === answer)
        #expect(!store.needsDuplicateDeliveryConfirmation(answer))
        store.retry(answer)
        #expect(store.herdrComposerNotice(for: bot)?.contains(failure) != true)
        try await backend.calls.wait { $0.contains("send:first") }
        await backend.emit(.token("Recovered"), .completed)
        await backend.end()
        try await waitUntil { !store.anyTurnRunning }
    }

    @Test func stalledSendReportsTransportInsteadOfAgentWork() {
        let start = Date(timeIntervalSinceReferenceDate: 1_000)
        let stages: [HerdrTurnStatus] = [.connecting, .sending, .reconnectingTunnel]
        for stage in stages {
            #expect(HerdrTurnStatus(code: stage.code) == stage)
            #expect(ActivityCopy.liveLine(nil, since: start, now: start + 372, status: stage) == stage.line)
        }
        #expect(ActivityCopy.liveLine(nil, since: start + 372, now: start + 374, status: .working(program: "Gemini"))
                == "Gemini is working… · 2 s")
    }

    @Test @MainActor func failedSendAndUnconfirmedPredecessorExposeRetry() {
        let (store, bot) = steerStore(ScriptedTurnBackend())
        let user = ChatMessage(role: .user, content: "first")
        let answer = ChatMessage(role: .assistant, content: "", isStreaming: true, metadata: [TurnKey.forUser: user.id.uuidString])
        let waiting = ChatMessage(role: .user, content: "second")
        bot.messages = [user, answer, waiting]
        let failure = StreamBreak(delivered: false, underlying: URLError(.timedOut), requestStarted: false)
        _ = store.finishTurn(.error(failure), assistant: answer, bot: bot, in: bot)
        #expect(answer.turnState == .notSent && answer.metadata[TurnKey.ambiguous] == nil)
        #expect(store.canRetry(answer, in: bot))
        store.updateHerdrDelivery(.unconfirmed, for: answer, in: bot)
        answer.metadata[TurnKey.ambiguous] = "1"
        #expect(store.canRetry(answer, in: bot))
        store.retry(answer)
        #expect(answer.metadata[TurnKey.retry] == "confirm" && !store.anyTurnRunning)
        store.giveBackBubble(.init(conversation: bot, bubble: waiting, kind: .turn, predecessor: .message(user.id)),
                             warning: TurnWaitCopy.predecessorNotConfirmed)
        #expect(store.canSendAsNextMessage(waiting, in: bot))
        #expect(store.resendTitle(for: waiting) == "Retry")
        #expect(bot.messages.contains { $0.role == .system && $0.content == TurnWaitCopy.predecessorNotConfirmed })
    }
}
