import Foundation
import Testing
@testable import AgentApp

struct HerdrTunnelSendTests {
    @Test @MainActor func tunnelTimeoutBeforeSubmissionIsSafeToRetry() async throws {
        let http = MockHTTPProtocol.serve { _ in (500, [:]) }
        var client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        client.prepare = { throw HerdrTunnel.Failure.timedOut }
        let id = UUID()
        let backend = HerdrBackend(client: client, botName: "Test", botID: id, template: nil)
        let stream = try await backend.send(.init(sessionID: id.uuidString, systemPrompt: "", messages: [("user", "Choice")]))
        do {
            for try await _ in stream {}
            Issue.record("Expected a pre-submission tunnel timeout.")
        } catch let failure as StreamBreak {
            #expect(!failure.delivered && failure.requestStarted == false)
            #expect(AppStore.isTransient(failure))
            #expect(!TurnOutcome.classify(error: failure).ambiguous)
        }
        #expect(MockHTTPProtocol.recorded(http.host).isEmpty)
    }

    /// The bots of a server share one connection: only a message that has to wait for it says that it connects.
    @Test(arguments: [true, false]) func aMessageSaysItConnectsOnlyWhileTheConnectionIsDown(connected: Bool) async throws {
        let id = UUID(), name = HerdrBackend.agentName(botName: "Test", botID: id)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "templates": [],
                              "agents": [["name": name, "address": "t7", "created_ms": 1, "state": "live"]]])
            case "/api/history/c/t7/1", "/api/history/c/t7/1/draft": return (200, ["items": [], "tools": []])
            case "/api/agents/t7/1/messages": return (200, MockHTTPProtocol.PendingResponse())
            default: return (404, [:])
            }
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(http.host):8787")!, token: "fixture", session: http.session)
        #expect(client.sendTransportStatus == .sending, "nothing to open first")
        client.prepare = { 8787 }
        #expect(client.sendTransportStatus == .connecting, "a connection of unknown state")
        client.isTransportConnected = { connected }
        let backend = HerdrBackend(client: client, botName: "Test", botID: id, template: nil)
        let stream = try await backend.send(.init(sessionID: id.uuidString, systemPrompt: "", messages: [("user", "Hello")]))
        let statuses = AwaitableLog<HerdrTurnStatus>()
        let consuming = Task {
            for try await event in stream {
                if case .status(let code) = event, let status = HerdrTurnStatus(code: code) { statuses.append(status) }
            }
        }
        defer { consuming.cancel() }
        try await MockHTTPProtocol.log(http.host).wait(ceiling: .seconds(5)) { $0.contains { $0.url?.path == "/api/agents/t7/1/messages" } }
        try await statuses.wait(ceiling: .seconds(5)) { $0.contains(.sending) }
        #expect(statuses.all.first == (connected ? .sending : .connecting) && statuses.all.last == .sending)
        #expect(statuses.all.contains(.connecting) == !connected)
    }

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

    @Test(arguments: [true, false])
    func transientHistoryRefusalsPreserveSubmission(withFiles: Bool) async throws {
        let bodies = AwaitableLog<Data>()
        let (host, session) = MockHTTPProtocol.serve { request in
            bodies.append(request.bodyData ?? Data())
            switch bodies.all.count {
            case 1: return (409, ["kind": "history_read_capacity", "outcome": "not_sent"])
            case 2: return (409, ["kind": "history_busy", "outcome": "not_sent", "error": "Busy"])
            default: return (202, ["queued": true, "priority": "person", "task_id": 42])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let agent = HerdrClient.Agent(address: "t7", name: "bot", state: "live", createdMs: 1, template: nil, status: nil)
        let files: [HerdrClient.TaskFile] = withFiles ? [.init(name: "a.txt", mime: "text/plain", data: Data("file".utf8))] : []
        let result = try await client.sendPreparedMessage("hello", files: files, to: agent, core: "c",
                                                         queueIfBusy: true, clientMessageID: withFiles ? "key" : nil)
        #expect(result.queued == true && result.priority == "person" && result.taskId == 42)
        #expect(bodies.all.count == 3)
        #expect(Set(bodies.all).count == 1 && bodies.all.first?.isEmpty == false)
    }

    @Test(arguments: ["unconfirmed", "missing", "writeBusy", "unrelated", "wrongStatus"])
    func historyRetryRequiresExplicitAdmissionRefusal(scenario: String) async {
        let (host, session) = MockHTTPProtocol.serve { _ in
            switch scenario {
            case "unconfirmed": return (409, ["kind": "history_busy", "outcome": "unconfirmed", "error": "Unknown"])
            case "missing": return (409, ["kind": "history_read_capacity", "error": "Unknown"])
            case "writeBusy": return (500, ["kind": "history_busy", "error": "Check delivery"])
            case "wrongStatus": return (503, ["kind": "history_busy", "outcome": "not_sent", "error": "Busy"])
            default: return (409, ["kind": "blocked", "outcome": "not_sent", "error": "Sign in"])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let agent = HerdrClient.Agent(address: "t7", name: "bot", state: "live", createdMs: 1, template: nil, status: nil)
        await #expect(throws: (any Error).self) {
            try await client.sendPreparedMessage("hello", files: [], to: agent, core: "c", queueIfBusy: true, clientMessageID: "key")
        }
        #expect(MockHTTPProtocol.recorded(host).count == 1)
    }

    @Test(arguments: [false, true])
    func lostResponseThenBusyReceiptLookupStaysUnconfirmed(retryingDelivery: Bool) async {
        let submissions = AwaitableLog<String>()
        let (host, session) = MockHTTPProtocol.serve { request in
            let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]
            submissions.append(body?["client_message_id"] as? String ?? "")
            if submissions.all.count == 1 { return (0, URLError(.timedOut)) }
            return (409, ["kind": "history_busy", "outcome": "not_sent", "error": "Busy"])
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let agent = HerdrClient.Agent(address: "t7", name: "bot", state: "live", createdMs: 1, template: nil, status: nil)
        await #expect(throws: HerdrClient.IdempotentDeliveryUnconfirmed.self) {
            try await client.sendPreparedMessage("hello", files: [], to: agent, core: "c", queueIfBusy: true,
                                                 clientMessageID: "key", retryingDelivery: retryingDelivery)
        }
        #expect(submissions.all == ["key", "key"])
    }

    @Test func persistentHistoryRefusalExhaustsAsNotDelivered() async {
        let (host, session) = MockHTTPProtocol.serve { _ in
            (409, ["kind": "history_busy", "outcome": "not_sent", "error": "Busy"])
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let agent = HerdrClient.Agent(address: "t7", name: "bot", state: "live", createdMs: 1, template: nil, status: nil)
        await #expect(throws: HerdrClient.Failure.notDelivered("Busy")) {
            try await client.sendPreparedMessage("hello", files: [], to: agent, core: "c", queueIfBusy: true, clientMessageID: "key")
        }
        #expect(MockHTTPProtocol.recorded(host).count == 5)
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

    @Test(arguments: ["replacement-core", "c"]) @MainActor
    func retryAfterDestinationChangeRequiresConfirmation(currentCore: String) async throws {
        let target = HerdrClient.DeliveryTarget(core: "c", agent: .init(address: "t7", createdMs: 1))
        let (host, session) = MockHTTPProtocol.serve { request in
            if request.url?.path == "/api/workspace" {
                return (200, ["core": currentCore, "agents": [["name": "bot", "address": "t7", "created_ms": 2, "state": "live"]],
                              "templates": [], "message_idempotency": true])
            }
            return (200, ["items": []])
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let backend = ScriptedTurnBackend()
        let (store, bot) = steerStore(backend)
        let user = ChatMessage(role: .user, content: "hello", metadata: [TurnKey.deliveryRetryTarget: "1"])
        let answer = ChatMessage(role: .assistant, content: "", metadata: [
            TurnKey.forUser: user.id.uuidString, TurnKey.deliveryRetryTarget: try #require(target.metadata)
        ], turnState: .notSent)
        bot.messages = [user, answer]
        store.updateHerdrDelivery(.unconfirmed, for: answer, in: bot)
        do {
            _ = try await client.deliver("hello", name: "bot", template: nil, clientMessageID: user.id.uuidString, retryTarget: target)
            Issue.record("The original delivery could not be verified")
        } catch {
            #expect(error is HerdrClient.DeliveryTargetChanged)
            _ = store.finishTurn(.error(error), assistant: answer, bot: bot, in: bot)
        }
        let requests = MockHTTPProtocol.recorded(host)
        #expect(requests.allSatisfy { $0.httpMethod == "GET" })
        #expect(requests.contains { $0.url?.path == "/api/history/c/t7/1" } == (currentCore == target.core))
        #expect(answer.metadata[TurnKey.deliveryRetryTarget] == nil && user.metadata[TurnKey.deliveryRetryTarget] == nil)
        #expect(store.needsDuplicateDeliveryConfirmation(answer))
        store.retry(answer)
        #expect(!store.anyTurnRunning && answer.metadata[TurnKey.retry] == "confirm")
        store.retry(answer)
        try await backend.calls.wait { $0.contains("send:hello") }
        await backend.emit(.token("Recovered"), .completed)
        await backend.end()
        try await waitUntil { !store.anyTurnRunning }
    }

    @Test func retryRecoversTheOriginalSessionByClientMessageID() async throws {
        let target = HerdrClient.DeliveryTarget(core: "c", agent: .init(address: "t7", createdMs: 1))
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [["name": "bot", "address": "t7", "created_ms": 2, "state": "live"]],
                              "templates": [], "message_idempotency": true])
            case "/api/history/c/t7/1":
                if request.url?.query != nil {
                    return (200, ["items": [["id": 40, "kind": "task", "state": "unconfirmed", "text": "hello", "client_message_id": "message"]]])
                }
                return (200, ["before": 41, "items": [["id": 41, "kind": "reply", "text": "Done", "reply_to_ids": [40]]]])
            default:
                return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let turn = try await client.deliver("hello", name: "bot", template: nil, clientMessageID: "message", retryTarget: target)
        #expect(turn.createdMs == 1 && turn.taskID == 40 && turn.after == 39)
        #expect(try await client.reply(to: turn) == "Done")
        #expect(MockHTTPProtocol.recorded(host).allSatisfy { $0.httpMethod == "GET" })
    }

    @Test(arguments: [true, false]) func retryPreservesActionableRefusals(signIn: Bool) async throws {
        let target = HerdrClient.DeliveryTarget(core: "c", agent: .init(address: "t7", createdMs: 1))
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [["name": "bot", "address": "t7", "created_ms": 1, "state": "live",
                              "status": ["state": signIn ? "blocked" : "idle", "kind": signIn ? "auth" : "ready"]]],
                              "templates": [], "message_idempotency": true])
            case "/api/history/c/t7/1":
                return (200, ["items": []])
            case "/api/history/c/t7/1/draft":
                return (200, [:])
            default:
                return signIn ? (409, ["error": "Needs sign-in", "outcome": "not_sent"])
                              : (422, ["error": "Invalid message"])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "fixture", session: session)
        let expected = signIn ? HerdrClient.Failure.signInRequired(target.agent, nil) : .http(422, "Invalid message")
        await #expect(throws: expected) {
            try await client.deliver("hello", name: "bot", template: nil, clientMessageID: "message", retryTarget: target)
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

    @Test func legacyDeliverTimeoutReconcilesAlreadyAcceptedMessageByClientID() async throws {
        let botID = UUID()
        let name = HerdrBackend.agentName(botName: "Efficiency", botID: botID)
        let messageID = UUID().uuidString
        let workspaceCalls = LockedValue(0)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                let count = workspaceCalls.swap(workspaceCalls.current + 1) + 1
                // First workspace read times out before willSubmit(), simulating a stalled pre-submit read
                // when the message was already accepted on the server under client_message_id.
                if count == 1 { return (0, URLError(.timedOut)) }
                return (200, [
                    "core": "c",
                    "templates": [],
                    "message_idempotency": true,
                    "agents": [["name": name, "address": "t7", "created_ms": 1, "state": "live", "status": ["state": "idle"]]]
                ])
            case "/api/history/c/t7/1":
                return (200, ["items": [
                    ["id": 40, "kind": "task", "state": "sent", "text": "Keep it", "client_message_id": messageID],
                    ["id": 41, "kind": "reply", "text": "Already handled", "reply_to_id": 40]
                ]])
            default:
                return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        var backend = HerdrBackend(client: client, botName: "Efficiency", botID: botID, template: nil)
        backend.serverID = "srv"
        let stream = try await backend.send(.init(
            sessionID: botID.uuidString,
            systemPrompt: "",
            messages: [("user", "Keep it")],
            clientMessageID: messageID
        ))
        var finalText: String?
        var completed = false
        var acceptedTask: Int?
        for try await event in stream {
            switch event {
            case .accepted(let receipt): acceptedTask = receipt.taskID
            case .replace(let text): finalText = text
            case .completed: completed = true
            default: break
            }
        }
        #expect(acceptedTask == 40)
        #expect(finalText == "Already handled")
        #expect(completed)
        #expect(MockHTTPProtocol.recorded(http.host).allSatisfy { $0.httpMethod == "GET" })
    }

    @Test(arguments: [URLError.Code.timedOut, URLError.Code.networkConnectionLost])
    func legacyDeliverTimeoutWhenUnreconciledNeverFalselyClaimsNotDelivered(code: URLError.Code) async throws {
        let botID = UUID()
        let http = MockHTTPProtocol.serve { _ in (0, URLError(code)) }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        var backend = HerdrBackend(client: client, botName: "Efficiency", botID: botID, template: nil)
        backend.serverID = "srv"
        let stream = try await backend.send(.init(
            sessionID: botID.uuidString,
            systemPrompt: "",
            messages: [("user", "Keep it")],
            clientMessageID: UUID().uuidString
        ))
        do {
            for try await _ in stream {}
            Issue.record("Expected an uncertain transport error.")
        } catch let failure as HerdrClient.Failure {
            Issue.record("Must not falsely report Failure.notDelivered on \(code): \(failure)")
        } catch {
            let outcome = TurnOutcome.classify(error: error)
            #expect(outcome.ambiguous, "Timeout/connection loss without server confirmation must stay ambiguous, not claim Message wasn't sent.")
        }
    }

    @Test(arguments: ["pending", "quota_choice"])
    func reconcileDeliveryBotQueueTaskWithoutSessionReturnsUncertainNilWithoutDirectRetryTarget(mode: String) async throws {
        let botID = UUID()
        let botKey = botID.uuidString.lowercased()
        let name = HerdrBackend.agentName(botName: "Efficiency", botID: botID)
        let messageID = UUID().uuidString
        let workspaceCalls = LockedValue(0)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                let count = workspaceCalls.swap(workspaceCalls.current + 1) + 1
                if count == 1 { return (0, URLError(.timedOut)) }
                return (200, [
                    "core": "c",
                    "templates": [],
                    "bot_message_queue": true,
                    "message_idempotency": true,
                    "agents": [["name": name, "address": "t7", "created_ms": 1, "state": "live", "status": ["state": "idle"]]]
                ])
            case "/api/bots/\(botKey)/messages/by-client/\(messageID)":
                return (202, ["queued": true, "task_id": 51])
            case "/api/bots/\(botKey)/messages/51":
                if mode == "quota_choice" {
                    return (200, ["core": "", "address": "", "created_ms": 0, "state": "sent", "detail": "quota_choice"])
                }
                return (200, ["core": "", "address": "", "created_ms": 0, "state": "pending"])
            default:
                return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        var backend = HerdrBackend(client: client, botName: "Efficiency", botID: botID, template: nil)
        backend.serverID = "srv"
        let stream = try await backend.send(.init(
            sessionID: botID.uuidString,
            systemPrompt: "",
            messages: [("user", "Keep it")],
            clientMessageID: messageID
        ))
        do {
            for try await _ in stream {}
            Issue.record("Expected transport timeout without direct-session retry target.")
        } catch is HerdrClient.IdempotentDeliveryUnconfirmed {
            Issue.record("Bot-queue-owned task (\(mode)) must not return a direct-session retry target.")
        } catch let urlError as URLError {
            #expect(urlError.code == .timedOut)
            #expect(TurnOutcome.classify(error: urlError).ambiguous)
        }
        let directReconcile = try await client.reconcileDelivery(name: name, botID: botID, clientMessageID: messageID)
        if case .uncertain(let target) = directReconcile {
            #expect(target == nil)
        } else {
            Issue.record("Expected .uncertain(nil) for bot-queue task without session, got \(directReconcile)")
        }
        #expect(!MockHTTPProtocol.recorded(http.host).contains { $0.url?.path.contains("/api/agents/") == true })
    }

    @Test(arguments: [URLError.Code.timedOut, URLError.Code.networkConnectionLost])
    func cancelledTurnDuringReconcileDeliveryDoesNotSurfaceNetworkError(code: URLError.Code) async throws {
        let botID = UUID()
        let workspaceCalls = LockedValue(0)
        let http = MockHTTPProtocol.serve { request in
            if request.url?.path == "/api/workspace" {
                let count = workspaceCalls.swap(workspaceCalls.current + 1) + 1
                if count == 1 { return (0, URLError(code)) }
                return (0, MockHTTPProtocol.PendingResponse())
            }
            return (404, [:])
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        var backend = HerdrBackend(client: client, botName: "Efficiency", botID: botID, template: nil)
        backend.serverID = "srv"
        let stream = try await backend.send(.init(
            sessionID: botID.uuidString,
            systemPrompt: "",
            messages: [("user", "Keep it")],
            clientMessageID: UUID().uuidString
        ))
        let surfacedError = LockedValue<Error?>(nil)
        let consumer = Task {
            do {
                for try await _ in stream {}
            } catch is CancellationError {
                // Expected when cancelled.
            } catch {
                _ = surfacedError.swap(error)
            }
        }
        try await waitUntil(timeout: .seconds(5)) {
            MockHTTPProtocol.recorded(http.host).filter { $0.url?.path == "/api/workspace" }.count >= 2
        }
        consumer.cancel()
        await consumer.value
        #expect(surfacedError.current == nil, "Cancelled turn must not surface \(code): \(String(describing: surfacedError.current))")

        // Direct reconcileDelivery call on an already-cancelled Task also throws CancellationError.
        let cancelled = Task {
            withUnsafeCurrentTask { $0?.cancel() }
            return try await client.reconcileDelivery(
                name: HerdrBackend.agentName(botName: "Efficiency", botID: botID),
                botID: botID,
                clientMessageID: UUID().uuidString
            )
        }
        await #expect(throws: CancellationError.self) {
            _ = try await cancelled.value
        }
    }

    @Test func reconcileDeliveryPercentEncodesClientMessageIDAsSinglePathSegment() async throws {
        let botID = UUID()
        let botKey = botID.uuidString.lowercased()
        let name = HerdrBackend.agentName(botName: "Efficiency", botID: botID)
        let messageID = "grp/msg?foo=1#bar 2%3"
        let expectedEncodedPath = "/api/bots/\(botKey)/messages/by-client/grp%2Fmsg%3Ffoo%3D1%23bar%202%253"
        let http = MockHTTPProtocol.serve { request in
            let encodedPath = request.url?.path(percentEncoded: true) ?? ""
            switch encodedPath {
            case "/api/workspace":
                return (200, [
                    "core": "c",
                    "templates": [],
                    "bot_message_queue": true,
                    "agents": [["name": name, "address": "t7", "created_ms": 1, "state": "live", "status": ["state": "idle"]]]
                ])
            case expectedEncodedPath:
                return (202, ["queued": true, "task_id": 61])
            case "/api/bots/\(botKey)/messages/61":
                return (200, ["core": "c", "address": "t7", "created_ms": 1, "state": "sent"])
            case "/api/history/c/t7/1":
                return (200, ["items": [
                    ["id": 61, "kind": "task", "state": "sent", "text": "Keep it", "client_message_id": messageID],
                    ["id": 62, "kind": "reply", "text": "Recovered", "reply_to_id": 61]
                ]])
            default:
                return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        let result = try await client.reconcileDelivery(name: name, botID: botID, clientMessageID: messageID)
        if case .accepted(let turn) = result {
            #expect(turn.taskID == 61)
            #expect(turn.recoveredReply?.text == "Recovered")
        } else {
            Issue.record("Expected .accepted turn after percent-encoded lookup, got \(result)")
        }
        let lookupRequest = try #require(MockHTTPProtocol.recorded(http.host).first {
            $0.url?.path(percentEncoded: true).contains("/messages/by-client/") == true
        })
        #expect(lookupRequest.url?.path(percentEncoded: true) == expectedEncodedPath)
        #expect(lookupRequest.url?.query == nil)
        #expect(lookupRequest.url?.fragment == nil)
    }
}
