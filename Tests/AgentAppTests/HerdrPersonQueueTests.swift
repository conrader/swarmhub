import Foundation
import Testing
@testable import AgentApp

@Suite struct HerdrPersonQueueTests {
    @Test(arguments: [false, true])
    func busyDeliveryUsesAdvertisedBridgeAndResumesByTaskID(withFiles: Bool) async throws {
        let reads = AwaitableLog<String>()
        let path = "/api/agents/t7/9/messages" + (withFiles ? "/with-files" : "")
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "bridge": ["api": 5, "version": "0.2.86"], "attachments": true,
                              "agents": [["name": "bot", "address": "t7", "created_ms": 9, "state": "live",
                                          "status": ["state": "working"]]], "templates": []] as [String: Any])
            case path:
                let body = request.bodyData.flatMap { String(data: $0, encoding: .utf8) } ?? ""
                #expect(body.contains("\"queue_if_busy\":true"))
                if withFiles { #expect(body.contains("note.txt")) }
                return (202, ["queued": true, "priority": "person", "task_id": 25] as [String: Any])
            case "/api/history/c/t7/9":
                let priorReply: [String: Any] = ["id": 26, "kind": "reply", "reply_to_id": 23, "text": "Other work"]
                let count = reads.all.count
                reads.append("history")
                switch count {
                case 0: return (200, ["items": [["id": 24, "kind": "task", "text": "Background work"]]])
                case 1: return (200, ["items": [priorReply, ["id": 25, "kind": "task", "state": "pending", "text": "Follow-up"]]])
                case 2: return (503, ["error": "Connection dropped"])
                case 3: return (200, ["items": [priorReply, ["id": 25, "kind": "task", "state": "sent", "text": "Follow-up"]]])
                default:
                    return (200, ["items": [priorReply, ["id": 25, "kind": "task", "state": "sent", "text": "Follow-up"],
                                           ["id": 27, "kind": "reply", "reply_to_id": 25, "text": "Follow-up answered"]]])
                }
            default: return (404, [:])
            }
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
        client.pollInterval = .milliseconds(5)
        let files = withFiles ? [HerdrClient.TaskFile(name: "note.txt", mime: "text/plain", data: Data("A note".utf8))] : []
        let turn = try await HerdrClient.$allowsPersonQueue.withValue(true) {
            try await client.deliver("Follow-up", name: "bot", template: nil, files: files)
        }
        #expect(turn.personQueued && turn.taskID == 25 && turn.steerReference == nil)
        let statuses = AwaitableLog<HerdrTurnStatus>()
        let reply = try await client.replyWithActivity(to: turn, status: statuses.append, tool: { _, _ in }, partial: { _ in }, live: { _ in })
        #expect(reply.text == "Follow-up answered" && reply.ids == [27])
        #expect(statuses.all.contains(.reconnecting) && statuses.all.contains(.personSent))
        #expect(MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.count == 1)
    }

    enum OutageReceipt: CaseIterable {
        case waiting, sent, answered
    }

    @Test(arguments: OutageReceipt.allCases)
    func queuedReceiptRemainsReadableDuringWorkspaceOutage(receipt: OutageReceipt) async throws {
        let workspaceReads = AwaitableLog<String>()
        let historyReads = AwaitableLog<String>()
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                workspaceReads.append("workspace")
                return (503, ["error": "Workspace health unavailable"])
            case "/api/history/c/t7/9":
                historyReads.append("history")
                let afterWorkspaceFailure = !workspaceReads.all.isEmpty
                let sent = afterWorkspaceFailure && receipt != .waiting
                let answered = afterWorkspaceFailure && receipt == .answered
                let task: [String: Any] = ["id": 25, "kind": "task", "state": sent ? "sent" : "pending"]
                let reply: [String: Any] = ["id": 27, "kind": "reply", "reply_to_id": 25, "text": "Follow-up answered"]
                return (200, ["items": answered ? [task, reply] : [task]])
            default: return (404, [:])
            }
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
        client.pollInterval = .milliseconds(5)
        client.agentCheckInterval = .milliseconds(100)
        client.reconnectLimit = .milliseconds(180)
        let turn = HerdrClient.Turn(core: "c", address: "t7", createdMs: 9, after: 24,
                                  launched: false, personQueued: true, taskID: 25)
        let statuses = AwaitableLog<HerdrTurnStatus>()
        if receipt == .answered {
            let reply = try await client.reply(to: turn, status: statuses.append)
            #expect(reply == "Follow-up answered")
            #expect(statuses.all == [.reconnecting, .personSent])
        } else {
            await #expect(throws: HerdrClient.Failure.http(503, "Workspace health unavailable")) {
                try await client.reply(to: turn, status: statuses.append)
            }
            #expect(historyReads.all.count > workspaceReads.all.count)
            #expect(statuses.all == [.reconnecting])
        }
    }

    @Test @MainActor func explicitQueueReachesWorkspaceWhileCurrentTurnStaysSteerable() async throws {
        let (store, bot) = steerStore(ScriptedTurnBackend())
        let name = bot.herdrAgentName
        let question = ChatMessage(role: .user, content: "Current question")
        let answer = ChatMessage(role: .assistant, content: "", isStreaming: true,
                                 metadata: [TurnKey.forUser: question.id.uuidString], turnState: .incomplete)
        let active = store.beginTurn(in: bot, bot: bot, assistant: answer)
        active.steerAvailable = true
        answer.deliveryReceipt = HerdrDeliveryReceipt(server: HerdrServer.defaultID,
            turn: .init(core: "c", address: "t7", createdMs: 9, after: 12, launched: false, taskID: 13), text: question.content)
        bot.messages = [question, answer]
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "bridge": ["api": 5, "version": "0.2.86"],
                              "agents": [["name": name, "address": "t7", "created_ms": 9, "state": "live",
                                          "status": ["state": "working"]]], "templates": []] as [String: Any])
            case "/api/agents/t7/9/messages":
                return (202, ["queued": true, "priority": "person", "task_id": 25] as [String: Any])
            case "/api/history/c/t7/9":
                return (200, ["items": [["id": 25, "kind": "task", "state": "sent", "text": "Queue this"],
                                        ["id": 26, "kind": "reply", "reply_to_id": 25, "text": "Follow-up answered"]]])
            default: return (404, [:])
            }
        }
        let address = "http://\(host)"
        let client = HerdrClient(baseURL: URL(string: address)!, token: "t", session: session)
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: address), token: "t")
        store.herdrClientSetup = { $0.session = session }
        active.backend = HerdrBackend(client: client, botName: bot.name, botID: bot.id, agentName: name, template: nil)
        #expect(store.send(text: "Queue this", queueFollowUp: true))
        let user = try #require(bot.messages.first { $0.content == "Queue this" })
        store.submitDirectFollowUps(in: bot)
        try await waitUntil(timeout: .seconds(8)) { bot.messages.contains { $0.role == .assistant && $0.content == "Follow-up answered" } }
        #expect(store.turn(in: bot) === active && active.steerAvailable)
        #expect(user.metadata[SteerKey.steer] == nil && HerdrMessageDelivery(user) == .sent)
        #expect(MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.map { $0.url?.path } == ["/api/agents/t7/9/messages"])
        #expect(store.turns.nextMessages.isEmpty)
    }

    @Test func existingTurnIgnoresTheNextTaskAndItsReply() {
        var follower = HerdrTurnFollower(after: 10, submittedText: "First")
        follower.submittedTaskID = 11
        follower.take(rows: [
            .init(id: 11, kind: "task", text: "First", state: "sent"),
            .init(id: 12, kind: "task", text: "Follow-up", state: "sent"),
            .init(id: 13, kind: "reply", text: "First answer", replyToId: 11),
            .init(id: 14, kind: "reply", text: "Second answer", replyToId: 12)
        ])
        #expect(follower.judgeSaved(now: .now) == .reply("First answer"))
        #expect(follower.replyIDs == [13])
    }

    @Test func existingTurnRejectsLinksToTasksBeforeItsCursor() {
        var follower = HerdrTurnFollower(after: 10, submittedText: "Current")
        follower.submittedTaskID = 11
        follower.take(rows: [
            .init(id: 9, kind: "task", text: "Earlier"),
            .init(id: 11, kind: "task", text: "Current", state: "sent"),
            .init(id: 12, kind: "reply", text: "Earlier answer", replyToId: 9),
            .init(id: 13, kind: "reply", text: "Another earlier answer", replyToIds: [8, 9])
        ])
        #expect(follower.judgeSaved(now: .now) == .waiting)
        #expect(follower.replyIDs.isEmpty)
        follower.take(rows: [.init(id: 14, kind: "reply", text: "Unlinked current answer")])
        #expect(follower.judgeSaved(now: .now) == .reply("Unlinked current answer"))
        #expect(follower.replyIDs == [14])
    }

    @Test(arguments: [false, true], ["pending", "missing", "answered", "not_sent", "unavailable"])
    func queuedReceiptGetsFinalOriginReadWhenSessionEnds(coreChanged: Bool, finalState: String) async throws {
        let historyReads = AwaitableLog<String>()
        let historyPath = "/api/history/origin/t7/9"
        let pending: [String: any Sendable] = ["id": 25, "kind": "task", "state": "pending", "text": "Follow-up"]
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                let matchingAgent = ["name": "bot", "address": "t7", "created_ms": 9, "state": "live"] as [String: Any]
                return (200, ["core": coreChanged ? "replacement" : "origin", "agents": coreChanged ? [matchingAgent] : [], "templates": []])
            case historyPath:
                historyReads.append(historyPath)
                switch historyReads.all.count {
                case 1: return (200, ["items": coreChanged ? [] : [pending]])
                case 2:
                    var task = pending
                    switch finalState {
                    case "missing": return (200, ["items": []])
                    case "unavailable": return (404, ["error": "Journal unavailable"])
                    case "answered":
                        task["state"] = "sent"
                        return (200, ["items": [task, ["id": 26, "kind": "reply", "reply_to_id": 25, "text": "Saved at exit"]]])
                    case "not_sent":
                        task["state"] = "not_sent"
                        task["detail"] = "Session ended before delivery"
                    default: break
                    }
                    return (200, ["items": [task]])
                default: return (403, ["error": "Unexpected extra read"])
                }
            default: return (404, [:])
            }
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
        client.pollInterval = .milliseconds(5)
        let turn = HerdrClient.Turn(core: "origin", address: "t7", createdMs: 9, after: 24, launched: false,
                                   personQueued: true, taskID: 25)
        switch finalState {
        case "answered":
            #expect(try await client.reply(to: turn) == "Saved at exit")
        case "not_sent":
            await #expect(throws: HerdrClient.Failure.notDelivered("Session ended before delivery")) {
                try await client.reply(to: turn)
            }
        default:
            await #expect(throws: HerdrClient.Failure.personQueueUnconfirmed) {
                try await client.reply(to: turn)
            }
        }
        #expect(MockHTTPProtocol.recorded(host).compactMap { $0.url?.path } == [historyPath, "/api/workspace", historyPath])
    }

    @Test @MainActor func queuedRuntimeWarningClearsOnWorkAndAnIdenticalRetryReappears() async throws {
        let workspaceReads = AwaitableLog<String>()
        let retry = "Reconnecting... 1/5"
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                workspaceReads.append("status")
                let detail = workspaceReads.all.count == 2 ? "" : retry
                return (200, ["core": "c", "templates": [], "agents": [
                    ["name": "bot", "address": "t7", "created_ms": 9, "state": "live",
                     "status": ["state": "working", "msg": detail]]
                ]])
            case "/api/history/c/t7/9":
                let task: [String: Any] = ["id": 25, "kind": "task", "state": "sent", "text": "Follow-up"]
                let reply: [String: Any] = ["id": 26, "kind": "reply", "reply_to_id": 25, "text": "Answer"]
                return (200, ["items": workspaceReads.all.count >= 3 ? [task, reply] : [task]])
            default: return (404, [:])
            }
        }
        var client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
        client.pollInterval = .milliseconds(5)
        client.agentCheckInterval = .zero
        let turn = HerdrClient.Turn(core: "c", address: "t7", createdMs: 9, after: 24, launched: false,
                                   program: "OpenCode", personQueued: true, taskID: 25)
        let statuses = AwaitableLog<HerdrTurnStatus>()
        #expect(try await client.reply(to: turn, status: statuses.append) == "Answer")
        let reconnecting = HerdrTurnStatus.runtimeReconnecting(program: "OpenCode", detail: retry)
        let working = HerdrTurnStatus.working(program: "OpenCode")
        #expect(statuses.all == [.personSent, reconnecting, working, reconnecting, .personSent])

        let (store, _) = steerStore(ScriptedTurnBackend())
        let row = ChatMessage(role: .assistant, content: "")
        let key = HerdrMessageDelivery.runtimeWarningKey
        #expect(store.updateHerdrRuntimeWarning(reconnecting, for: row))
        let first = try #require(row.metadata[key])
        #expect(store.updateHerdrRuntimeWarning(working, for: row))
        #expect(row.metadata[key] == nil)
        #expect(store.updateHerdrRuntimeWarning(reconnecting, for: row))
        #expect(row.metadata[key] == first)
    }

    @Test func missingAdmissionReceiptIsUnconfirmedAndIsNotPostedAgain() async throws {
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "bridge": ["api": 5, "version": "0.2.86"],
                              "agents": [["name": "bot", "address": "t7", "created_ms": 9, "state": "live",
                                          "status": ["state": "working"]]], "templates": []] as [String: Any])
            case "/api/history/c/t7/9": return (200, ["items": []])
            case "/api/agents/t7/9/messages": return (503, ["error": "Response lost at gateway"])
            default: return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
        await HerdrClient.$allowsPersonQueue.withValue(true) {
            await #expect(throws: HerdrClient.Failure.personQueueUnconfirmed) {
                try await client.deliver("Follow-up", name: "bot", template: nil)
            }
        }
        #expect(MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.count == 1)
    }

    @Test func olderBridgeKeepsBusyMessagesLocal() async throws {
        let (host, session) = MockHTTPProtocol.serve { _ in
            (200, ["core": "c", "bridge": ["api": 5, "version": "0.2.69"],
                   "agents": [["name": "bot", "address": "t7", "created_ms": 9, "state": "live",
                               "status": ["state": "working"]]], "templates": []] as [String: Any])
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
        await HerdrClient.$queueWhenBusy.withValue(true) {
            await HerdrClient.$allowsPersonQueue.withValue(true) {
                await #expect(throws: HerdrClient.BusySession.self) {
                    try await client.deliver("Follow-up", name: "bot", template: nil)
                }
            }
        }
        #expect(MockHTTPProtocol.recorded(host).allSatisfy { $0.httpMethod == "GET" })
    }

    @Test @MainActor func onlyCertifiedFailureOffersRetry() throws {
        let (store, bot) = steerStore(ScriptedTurnBackend())
        let user = ChatMessage(role: .user, content: "follow-up")
        let answer = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .notSent)
        bot.messages = [user, answer]
        for state: HerdrMessageDelivery in [.queued, .sent, .unconfirmed] {
            store.updateHerdrDelivery(state, for: answer, in: bot)
            #expect(!store.canRetry(answer, in: bot))
            store.retry(answer, sendAnyway: true)
            #expect(!store.anyTurnRunning)
        }
        store.updateHerdrDelivery(.failed, for: answer, in: bot)
        #expect(store.canRetry(answer, in: bot))
    }

    @Test @MainActor func composerShowsOnlyTheActiveCodexTurnsProviderHealth() async throws {
        typealias Feed = AsyncThrowingStream<Data, Error>.Continuation
        let feeds = AwaitableLog<Feed>(), references = AwaitableLog<String>()
        let bot = Bot(name: "Codex chat", backend: .herdr, sessionID: "codex-fixture")
        let idle: [String: any Sendable] = ["address": "t7", "created_ms": 9, "name": bot.herdrAgentName,
                                            "state": "live", "template": "codex", "status": ["state": "idle"]]
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "codex_turn_steer": true, "bridge": ["api": 5, "version": "0.2.86"],
                              "templates": [["name": "codex", "runtime": ["harness": "Codex"]]], "agents": [idle]] as [String: Any])
            case "/api/agents/t7/9/messages":
                let fields = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
                if let reference = fields?["turn_reference"] as? String { references.append(reference) }
                return (200, ["task_id": 10 + references.all.count, "queued": false] as [String: Any])
            case "/api/history/c/t7/9":
                return (200, ["items": []])
            case "/api/history/c/t7/9/draft":
                return (200, ["draft": NSNull()])
            default: return (404, [:])
            }
        }
        let url = try #require(URL(string: "http://\(host)"))
        var client = HerdrClient(baseURL: url, token: "t", session: session)
        client.byteSource = { _ in AsyncThrowingStream { feeds.append($0) } }
        let backend = HerdrBackend(client: client, botName: bot.name, botID: bot.id, agentName: bot.herdrAgentName, template: "codex")
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = [bot]; store.selectedBot = bot
        func send(_ event: String, _ payload: [String: Any], to feed: Feed) throws {
            let json = String(decoding: try JSONSerialization.data(withJSONObject: payload), as: UTF8.self)
            feed.yield(Data("event: \(event)\ndata: \(json)\n\n".utf8))
        }
        func agent(_ health: [[String: Any]], marker: String = "") -> [String: Any] {
            var reading: [String: Any] = idle
            reading["status"] = ["state": "working", "msg": marker]
            reading["codex_health"] = health
            return reading
        }
        func snapshot(_ health: [[String: Any]], id: Int, to feed: Feed) throws {
            try send("snapshot", ["core": "c", "address": "t7", "created_ms": 9, "agent": agent(health),
                                  "history": ["items": [["id": id, "kind": "task", "state": "sent", "text": "Question"]]],
                                  "draft": NSNull(), "tools": [], "helpers": NSNull()], to: feed)
        }
        func notice(_ phrase: String) -> Bool { store.herdrComposerNotice(for: bot)?.contains(phrase) == true }

        try #require(store.send(text: "Question"))
        try await feeds.wait(ceiling: .seconds(8)) { !$0.isEmpty }
        let first = try #require(references.all.first), feed = try #require(feeds.all.first)
        try snapshot([["reference": first, "state": "running"]], id: 11, to: feed)
        try await waitUntil(timeout: .seconds(8)) {
            store.turn(in: bot)?.assistant?.metadata[TurnKey.agent] == HerdrTurnStatus.working(program: "Codex").code
        }
        #expect(!notice("reconnecting"))
        try send("agent", agent([["reference": first, "state": "reconnecting", "attempt": [2, 5]]],
                                marker: "private token"), to: feed)
        try await waitUntil(timeout: .seconds(8)) { notice("Attempt 2 of 5") }
        try send("agent", agent([], marker: "Reconnecting... PRIVATE"), to: feed)
        try send("draft", ["id": "m1", "text": "Still a draft"], to: feed)
        try await waitUntil(timeout: .seconds(8)) { store.turn(in: bot)?.assistant?.content == "Still a draft" }
        #expect(notice("Attempt 2 of 5") && !notice("PRIVATE"))
        try send("agent", agent([["reference": first, "state": "recovered"]]), to: feed)
        try await waitUntil(timeout: .seconds(8)) { !notice("Attempt 2 of 5") }

        let failure = ["reference": first, "state": "connection_failed"]
        try send("agent", agent([failure]), to: feed)
        try await waitUntil(timeout: .seconds(8)) { store.isIdle(bot) && notice("provider connection failure") }
        try #require(store.send(text: "Next"))
        try await feeds.wait(ceiling: .seconds(8)) { $0.count == 2 }
        let second = try #require(references.all.last), next = try #require(feeds.all.last)
        #expect(first != second)
        try snapshot([failure, ["reference": second, "state": "running"]], id: 12, to: next)
        try send("draft", ["id": "m2", "text": "New turn"], to: next)
        try await waitUntil(timeout: .seconds(8)) { store.turn(in: bot)?.assistant?.content == "New turn" }
        #expect(!notice("provider connection failure"))
        try send("history", ["id": 13, "kind": "reply", "reply_to_id": 12, "text": "Answer"], to: next)
        try await waitUntil(timeout: .seconds(8)) { store.isIdle(bot) && bot.messages.last?.content == "Answer" }
    }
}
