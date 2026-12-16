import Foundation
import Testing
@testable import AgentApp

@Test func workspaceSubmissionReusesIdentityAcrossLostAcknowledgement() async throws {
    let bot = UUID(), id = UUID()
    let first = LockedValue(true)
    let (host, session) = MockHTTPProtocol.serve { request in
        if first.swap(false) { return (0, URLError(.networkConnectionLost)) }
        return (202, ["queued": true, "task_id": 41])
    }
    let client = HerdrClient(baseURL: URL(string: "https://\(host)")!, token: "fixture", session: session)
    func upload() async throws -> HerdrClient.MessageDelivery {
        try await client.enqueue(bot: bot, id: id, text: "fixture", files: [], template: "coding", model: "selected")
    }
    _ = try? await upload()
    let receipt = try await upload()
    #expect(receipt.taskId == 41)
    let requests = MockHTTPProtocol.recorded(host)
    #expect(requests.count >= 2)
    for request in requests {
        #expect(request.url?.path == "/api/bots/\(bot.uuidString.lowercased())/messages")
        let data = try #require(request.bodyData)
        let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: String])
        #expect(body["client_message_id"] == id.uuidString)
        #expect(body["requested_model"] == "selected")
        #expect(body["requested_template"] == "coding")
    }
}

@Test func workspaceSubmissionReceiptSurvivesQuit() throws {
    let turn = HerdrClient.Turn(core: "", address: "", createdMs: 0, after: 40, launched: false, personQueued: true, taskID: 41)
    var receipt = HerdrDeliveryReceipt(server: "fixture", turn: turn, text: "hello")
    receipt.botID = UUID()
    let restored = try JSONDecoder().decode(HerdrDeliveryReceipt.self, from: JSONEncoder().encode(receipt))
    #expect(restored == receipt)
    if case .waiting = restored.resolve([.init(id: 41, kind: "task", text: "hello", state: "pending")]) {} else {
        Issue.record("An accepted message must remain pending until the server updates it")
    }
}

@Test(arguments: [true, false]) @MainActor
func workspaceSubmissionMigratesWhileBusyAndReconcilesOnReconnect(pathChanged: Bool) async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let endpoint = "/api/bots/\(id)/messages"
    let offline = LockedValue(true)
    let bodies = AwaitableLog<Data>()
    let http = MockHTTPProtocol.serve { request in
        if request.url?.path == "/api/workspace" {
            if offline.current { return (503, [:]) }
            return (200, ["core": "new", "agents": [], "templates": [], "helper_session_parents": [],
                          "archived_helper_parents": [], "bot_message_queue": true])
        }
        if request.url?.path == endpoint, let data = request.bodyData {
            bodies.append(data)
            if offline.current { return (0, URLError(.networkConnectionLost)) }
            return (202, ["queued": true, "task_id": 41])
        }
        if request.url?.path.hasPrefix(endpoint + "/by-client/") == true {
            if offline.current { return (401, ["error": "Expired token"]) }
            return (200, ["queued": true, "task_id": 41])
        }
        if request.url?.path == endpoint + "/41" {
            return (200, ["core": "", "address": "", "created_ms": 0, "state": "pending", "detail": "Waiting for work."])
        }
        return (404, [:])
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    store.burstQuiet = .seconds(5)
    store.setHerdrTemplate("codex", for: bot)
    store.setHerdrModel("selected", for: bot)
    // Workspace-queued bots hold rapid composer bursts before admission so multiple lines
    // merge into one durable submission; once submitted, `foldableWaitingClaim` stays nil.
    #expect(store.burstEligible(bot, replyToID: nil))
    let user = ChatMessage(role: .user, content: "fixture", metadata: [
        TurnWaitCopy.promptServer: server.id, TurnWaitCopy.modelSwitch: "1", TurnWaitCopy.busyCore: "old"
    ])
    bot.messages.append(user)
    #expect(store.waitForTurn(user, in: bot, reason: TurnWaitCopy.busy, predecessor: .independent))
    #expect(store.foldableWaitingClaim(for: bot) == nil)
    store.sendQueuedNextMessage()
    try await waitUntil { user.metadata[AppStore.Submission.problem] != nil }
    #expect(HerdrMessageDelivery(user) == nil)
    #expect(store.cancelQueuedChain(in: bot) == 0)
    store.retrySubmission(user)
    try await waitUntil { user.metadata[AppStore.Submission.problem] != nil }
    #expect(user.metadata[AppStore.Submission.attempted] == "1")
    #expect(store.cancelQueuedChain(in: bot) == 0)
    if !pathChanged { await store.refreshHerdrHelpers(on: server.id) }
    _ = offline.swap(false)
    if pathChanged { await store.handle(.pathUp) }
    else { await store.refreshHerdrHelpers(on: server.id) }
    try await waitUntil { user.metadata[AppStore.herdrTaskIDKey] != nil }
    #expect(HerdrMessageDelivery(user) == .queued)
    #expect(store.turns.nextMessages.isEmpty)
    #expect(bodies.all.count == 1)
    for data in bodies.all {
        let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(body["client_message_id"] as? String == user.id.uuidString)
        #expect(body["requested_model"] as? String == "selected")
        #expect(body["legacy_created_ms"] != nil)
    }
    #expect(!MockHTTPProtocol.recorded(http.host).contains { $0.url?.path.contains("/agents/") == true })
}

@Test @MainActor func workspaceSubmissionReusesTeamAnswerAfterReconnect() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    let user = ChatMessage(role: .user, content: "question", metadata: [AppStore.herdrTaskIDKey: "server:41"])
    let row = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
    let turn = HerdrClient.Turn(core: "", address: "", createdMs: 0, after: 40, launched: false, personQueued: true, taskID: 41)
    var receipt = HerdrDeliveryReceipt(server: "server", turn: turn, text: user.content)
    receipt.botID = bot.id
    row.deliveryReceipt = receipt
    let imported = ChatMessage(role: .assistant, content: "answer", metadata: ["herdrJournal": "server:45"])
    bot.messages = [user, row, imported]
    let reply = HerdrClient.Item(id: 45, kind: "reply", text: "answer", state: "received", replyToId: 41)
    store.restoreSavedAnswer(reply, results: [], for: row, in: bot, group: nil, serverID: "server")
    #expect(bot.messages.count == 2)
    #expect(bot.messages.last === imported)
    #expect(imported.replyToID == user.id)
}

@Test @MainActor func workspaceSubmissionAdmitsNextModelBeforeFirstDispatch() async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let path = "/api/bots/\(id)/messages"
    let posts = AwaitableLog<Data>()
    let http = MockHTTPProtocol.serve { request in
        if request.url?.path == path, let data = request.bodyData {
            posts.append(data)
            return (202, ["queued": true, "task_id": 40 + posts.all.count])
        }
        if request.url?.path.hasPrefix(path + "/") == true {
            return (200, ["core": "", "address": "", "created_ms": 0, "state": "pending", "detail": "Waiting for work."])
        }
        return (404, [:])
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    store.burstQuiet = .seconds(30)
    store.setHerdrTemplate("codex", for: bot)
    for model in ["first", "second"] {
        store.setHerdrModel(model, for: bot)
        #expect(store.send(text: model, bot: bot, conversation: bot, replyToID: nil))
    }
    // Neither task has yielded to the network. A repeated drain must leave
    // exactly the head claimed until its POST receives a workspace task ID.
    store.sendQueuedNextMessage()
    let head = try #require(store.turns.nextMessages.first)
    #expect(store.turns.submittingDirectFollowUps == [head.bubble.id])
    try await waitUntil { posts.all.count == 2 && store.turns.nextMessages.isEmpty }
    let bodies = try posts.all.map { try #require(JSONSerialization.jsonObject(with: $0) as? [String: String]) }
    #expect(bodies.compactMap { $0["requested_model"] } == ["first", "second"])
    #expect(bodies.compactMap { $0["client_message_id"] } == bot.messages.filter { $0.role == .user }.map { $0.id.uuidString })
    #expect(bot.messages.compactMap { $0.deliveryReceipt?.taskID } == [41, 42])
}

@Test @MainActor func workspaceSubmissionRequiresCapabilityAndQuotesRecoveredJournal() async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let path = "/api/bots/\(id)/messages"
    let supported = LockedValue(false)
    let answered = LockedValue(false)
    let posts = AwaitableLog<Data>()
    let http = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            var body: [String: Any] = ["core": "new", "agents": [], "templates": [], "helper_session_parents": [], "archived_helper_parents": []]
            if supported.current { body["bot_message_queue"] = true }
            return (200, body)
        case path + "/41":
            return (200, ["core": "original", "address": "t1", "created_ms": 42, "state": "start_not_observed"])
        case "/api/history/original/t1/42":
            var items: [[String: Any]] = [["id": 41, "kind": "task", "state": "start_not_observed", "text": "hello"]]
            if answered.current { items.append(["id": 45, "kind": "reply", "reply_to_id": 41, "text": "answer"]) }
            return (200, ["items": items])
        case path:
            if let data = request.bodyData { posts.append(data) }
            return (202, ["queued": true, "task_id": 46])
        default: return (404, [:])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    store.burstQuiet = .seconds(5)
    await store.refreshHerdrHelpers(on: server.id)
    #expect(!store.usesWorkspaceQueue(bot))
    #expect(store.burstEligible(bot, replyToID: nil))
    _ = supported.swap(true)
    await store.refreshHerdrHelpers(on: server.id)
    try #require(store.usesWorkspaceQueue(bot))
    #expect(store.burstEligible(bot, replyToID: nil))

    let user = ChatMessage(role: .user, content: "hello", metadata: [AppStore.herdrTaskIDKey: "\(server.id):41"])
    let row = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
    let turn = HerdrClient.Turn(core: "", address: "", createdMs: 0, after: 40, launched: false, personQueued: true, taskID: 41)
    var receipt = HerdrDeliveryReceipt(server: server.id, turn: turn, text: user.content)
    receipt.botID = bot.id
    row.deliveryReceipt = receipt
    bot.messages = [user, row]
    let waiting = await store.checkRecoveredReply(receipt, bot: bot, row: row)
    #expect(waiting)
    #expect(row.deliveryReceipt == receipt)
    _ = answered.swap(true)
    let finished = await store.checkRecoveredReply(receipt, bot: bot, row: row)
    #expect(!finished)
    #expect(row.content == "answer")
    #expect(store.send(text: "follow up", bot: bot, conversation: bot, replyToID: row.id))
    try await waitUntil { posts.all.count == 1 && store.turns.nextMessages.isEmpty }
    let body = try #require(JSONSerialization.jsonObject(with: posts.all[0]) as? [String: Any])
    let quote = try #require(body["reply_to"] as? [String: Any])
    #expect(quote["id"] as? Int == 45)
    #expect(quote["core"] as? String == "original")
    #expect(body["text"] as? String == "follow up")
}

@Test(arguments: [true, false]) @MainActor
func workspaceSubmissionUpgradesWaitingHeadWithoutAnotherSend(promptCheck: Bool) async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let endpoint = "/api/bots/\(id)/messages"
    let available = LockedValue(false)
    let posts = AwaitableLog<Data>()
    let http = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            return (200, ["core": "new", "agents": [], "templates": [], "helper_session_parents": [],
                          "archived_helper_parents": [], "bot_message_queue": available.current])
        case endpoint:
            if let data = request.bodyData { posts.append(data) }
            return (202, ["queued": true, "task_id": 41])
        case endpoint + "/41":
            return (200, ["core": "", "address": "", "created_ms": 0, "state": "pending"])
        default: return (404, [:])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    let prior = ChatMessage(role: .user, content: "prior")
    let user = ChatMessage(role: .user, content: "kept")
    bot.messages = [prior, user]
    await store.refreshHerdrHelpers(on: server.id)
    try #require(!store.usesWorkspaceQueue(bot))
    if promptCheck {
        user.metadata[TurnWaitCopy.promptServer] = server.id
        user.metadata[TurnWaitCopy.busyCore] = "old"
    } else {
        store.turns.inFlightSteers.insert(prior.id)
    }
    try #require(store.waitForTurn(user, in: bot, reason: TurnWaitCopy.busy,
                                   predecessor: promptCheck ? .independent : .message(prior.id)))
    store.sendQueuedNextMessage()
    #expect(posts.all.isEmpty)
    #expect(store.turns.nextMessages.first?.bubble === user)
    _ = available.swap(true)
    if promptCheck {
        try await waitUntil { store.turns.checkingPromptQueues.isEmpty }
    } else {
        await store.refreshHerdrHelpers(on: server.id)
    }
    try #require(store.turns.submittingDirectFollowUps.contains(user.id) || user.metadata[AppStore.herdrTaskIDKey] != nil)
    await store.refreshHerdrHelpers(on: server.id)
    await store.handle(.pathUp)
    try await waitUntil { store.turns.nextMessages.isEmpty }
    #expect(posts.all.count == 1)
    let data = try #require(posts.all.first)
    let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
    #expect(body["text"] as? String == "kept")
    #expect(body["client_message_id"] as? String == user.id.uuidString)
    #expect(body["legacy_created_ms"] != nil)
    #expect(bot.messages.compactMap { $0.deliveryReceipt?.taskID } == [41])
}

@Test @MainActor func workspaceSubmissionRejectsReplacementEndpoint() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    let user = ChatMessage(role: .user, content: "private")
    store.bots = [bot]
    bot.messages = [user]
    let http = MockHTTPProtocol.serve { _ in (404, [:]) }
    var server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://original")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.pinSubmission(user, bot: bot)
    user.metadata[AppStore.Submission.attempted] = "1"
    try #require(store.waitForTurn(user, in: bot, reason: "waiting", predecessor: .independent))
    server.address = "http://\(http.host)"
    store.saveHerdrServer(server, token: "fixture")
    store.sendQueuedNextMessage()
    try await waitUntil { user.metadata[AppStore.Submission.problem] != nil }
    let row = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
    let turn = HerdrClient.Turn(core: "", address: "", createdMs: 0, after: 40, launched: false, personQueued: true, taskID: 41)
    var receipt = HerdrDeliveryReceipt(server: server.id, turn: turn, text: user.content)
    receipt.botID = bot.id
    row.deliveryReceipt = receipt
    bot.messages.append(row)
    #expect(!store.canRecoverSavedReply(row, in: bot))
    store.cancelSubmission(user)
    try await waitUntil { store.errorMessage != nil }
    #expect(MockHTTPProtocol.recorded(http.host).isEmpty)
    server.kind = .ssh
    server.sshHost = "one"
    store.saveHerdrServers([server])
    let another = ChatMessage(role: .user, content: "private")
    store.pinSubmission(another, bot: bot)
    server.sshHost = "two"
    #expect(!store.matchesSubmission(another, server: server))
}

@Test @MainActor func workspaceSubmissionAbandonsUnverifiedLegacyAndKeepsHistoricalQuote() async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let posts = AwaitableLog<Data>()
    let http = MockHTTPProtocol.serve { request in
        if request.url?.path == "/api/bots/\(id)/messages", let data = request.bodyData {
            posts.append(data)
            if posts.all.count == 1 { return (409, ["error":"Cannot verify"]) }
            return (202, ["queued":true, "task_id":41])
        }
        return (404, [:])
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "new"
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    let old = ChatMessage(role: .assistant, content: "historical", metadata: ["herdrJournal":"\(server.id):45"])
    let user = ChatMessage(role: .user, content: "legacy", metadata: [
        AppStore.Submission.reconcileOnly:"1", AppStore.Submission.attempted:"1"
    ])
    bot.messages = [old, user]
    try #require(store.waitForTurn(user, in: bot, reason: "waiting", predecessor: .independent))
    try #require(store.send(text: "next", bot: bot, conversation: bot, replyToID: old.id))
    try await waitUntil { user.metadata[AppStore.Submission.problem] != nil }
    #expect(posts.all.count == 1)
    store.abandonSubmission(user)
    try await waitUntil { posts.all.count == 2 && store.turns.nextMessages.isEmpty }
    #expect(bot.messages.contains { $0.content == AppStore.Submission.abandoned })
    let bodies = try posts.all.map { try #require(JSONSerialization.jsonObject(with: $0) as? [String: Any]) }
    #expect(bodies[0]["reconcile_only"] as? Bool == true)
    #expect(bodies[1]["reply_to"] == nil)
    #expect(bodies[1]["text"] as? String == "In reply to “historical”\nnext")
}

enum SubmissionFault: CaseIterable, Sendable {
    case refused, lost, missingID, unconfirmed, malformed, gateway, gatewayTimeout, ambiguousServerError, tunnel
}

@Test(arguments: SubmissionFault.allCases) @MainActor
func workspaceSubmissionRecoversWithoutPathOrRosterChange(fault: SubmissionFault) async throws {
    let accepted = fault != .refused && fault != .tunnel
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let endpoint = "/api/bots/\(id)/messages"
    let posts = AwaitableLog<Data>()
    let delays = AwaitableLog<Duration>()
    let http = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        if path == endpoint, let data = request.bodyData {
            posts.append(data)
            if posts.all.count == 1 {
                switch fault {
                case .refused: return (0, URLError(.cannotConnectToHost))
                case .lost: return (0, URLError(.networkConnectionLost))
                case .missingID: return (202, ["queued": true])
                case .unconfirmed: return (500, ["error": "unknown", "outcome": "unconfirmed"])
                case .malformed: return (202, ["queued": true, "task_id": "invalid"])
                case .gateway: return (503, ["error": "Unavailable"])
                case .gatewayTimeout: return (504, [:])
                case .ambiguousServerError: return (500, ["error": "Internal error"])
                case .tunnel: break
                }
            }
            return (202, ["queued": true, "task_id": 41])
        }
        if path.hasPrefix(endpoint + "/by-client/") {
            return accepted ? (200, ["queued": true, "task_id": 41]) : (404, [:])
        }
        if path == endpoint + "/41" {
            return (200, ["core": "core", "address": "t1", "created_ms": 42, "state": "sent"])
        }
        if path == "/api/history/core/t1/42" {
            let items: [[String: Any]] = [
                ["id": 41, "kind": "task", "state": "sent", "text": "fixture"],
                ["id": 45, "kind": "reply", "reply_to_id": 41, "text": "answer"]
            ]
            return (200, ["items": items])
        }
        return (404, [:])
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    let stalled = LockedValue(fault == .tunnel)
    store.herdrClientSetup = { client in
        client.session = http.session
        if fault == .tunnel {
            client.prepare = {
                if stalled.swap(false) { throw HerdrTunnel.Failure.timedOut }
                return 8787
            }
        }
    }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    store.sendRetryDelays = [.seconds(1), .seconds(3)]
    store.sendRetrySleep = { delays.append($0) }
    try #require(store.send(text: "fixture", bot: bot, conversation: bot, replyToID: nil))
    let user = try #require(bot.messages.first { $0.role == .user })
    try await waitUntil(timeout: .seconds(10)) { bot.messages.contains { $0.content == "answer" } }
    #expect(store.turns.nextMessages.isEmpty)
    #expect(delays.all == [.seconds(1)])
    #expect(posts.all.count == (fault == .refused ? 2 : 1))
    for data in posts.all {
        let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(body["client_message_id"] as? String == user.id.uuidString)
    }
    let requests = MockHTTPProtocol.recorded(http.host)
    let lookup = endpoint + "/by-client/" + user.id.uuidString
    let paths = [endpoint, lookup, endpoint + "/41", "/api/history/core/t1/42"]
    let delivery = requests.filter { paths.contains($0.url?.path ?? "") }
    let initial = fault == .tunnel ? [lookup] : [endpoint, lookup]
    let expected = initial + (accepted ? [] : [endpoint]) + [endpoint + "/41", "/api/history/core/t1/42"]
    #expect(delivery.compactMap { $0.url?.path } == expected)
    for request in delivery {
        let limit: TimeInterval = request.httpMethod == "POST" ? 15 : 8
        #expect(request.timeoutInterval <= limit, "\(request.url?.path ?? "")")
    }
    #expect(bot.messages.filter { $0.role == .assistant }.count == 1)
}

@Test(arguments: [true, false]) @MainActor
func workspaceSubmissionStopsWhenLookupFails(refused: Bool) async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let endpoint = "/api/bots/\(id)/messages"
    let delays = AwaitableLog<Duration>()
    let http = MockHTTPProtocol.serve { request in
        if request.url?.path == endpoint { return (0, URLError(.timedOut)) }
        if request.url?.path.hasPrefix(endpoint + "/by-client/") == true {
            if refused { return (401, ["error": "Expired token"]) }
            return (0, URLError(.timedOut))
        }
        return (404, [:])
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    store.sendRetryDelays = [.seconds(1), .seconds(3)]
    store.sendRetrySleep = { delays.append($0) }
    for text in ["first", "second"] {
        try #require(store.send(text: text, bot: bot, conversation: bot, replyToID: nil))
    }
    let user = try #require(bot.messages.first { $0.role == .user })
    let lookups = refused ? 1 : 2
    try await waitUntil(timeout: .seconds(10)) {
        store.turns.nextMessages.first?.submissionAttempts == 1 + lookups &&
            store.turns.submittingDirectFollowUps.isEmpty && user.metadata[AppStore.Submission.problem] != nil
    }
    let requests = MockHTTPProtocol.recorded(http.host)
    #expect(delays.all == Array(store.sendRetryDelays.prefix(lookups)))
    #expect(requests.filter { $0.httpMethod == "POST" }.count == 1)
    #expect(requests.filter { $0.url?.path == endpoint + "/by-client/" + user.id.uuidString }.count == lookups)
    #expect(store.turns.nextMessages.map { $0.bubble.content } == ["first", "second"])
    #expect(user.metadata[AppStore.Submission.attempted] == "1")
}

@Test(arguments: [true, false]) @MainActor
func choiceCardReplyRoutesThroughDurableWorkspaceSubmissionWithIdempotencyAndCardClosure(supportsChoiceReply: Bool) async throws {
    let defaults = isolatedDefaults()
    let bot = Bot(name: "Fixture", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let endpoint = "/api/bots/\(id)/messages"
    let posts = AwaitableLog<Data>()
    let delays = AwaitableLog<Duration>()
    let http = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        if path == "/api/workspace" {
            var body: [String: Any] = ["core": "core", "agents": [], "templates": [],
                                       "helper_session_parents": [], "archived_helper_parents": [],
                                       "bot_message_queue": true]
            if supportsChoiceReply { body["bot_choice_reply"] = true }
            return (200, body)
        }
        if path == endpoint, let data = request.bodyData {
            posts.append(data)
            // First POST loses its acknowledgement after the server already accepted it.
            if posts.all.count == 1 { return (0, URLError(.timedOut)) }
            return (202, ["queued": true, "task_id": 51])
        }
        if path.hasPrefix(endpoint + "/by-client/") {
            return (202, ["queued": true, "task_id": 51])
        }
        if path == endpoint + "/51" {
            return (200, ["core": "core", "address": "t1", "created_ms": 42, "state": "sent"])
        }
        if path == "/api/history/core/t1/42" {
            let items: [[String: Any]] = [
                ["id": 51, "kind": "task", "state": "sent", "text": "In reply to “Fixture: Keep the old lease?”\nKeep it"],
                ["id": 52, "kind": "reply", "reply_to_id": 51, "text": "Kept the lease."]
            ]
            return (200, ["items": items])
        }
        return (404, [:])
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")
    store.sendRetryDelays = [.seconds(1), .seconds(3)]
    store.sendRetrySleep = { delays.append($0) }
    await store.refreshHerdrHelpers(on: server.id)
    try #require(store.usesWorkspaceQueue(bot))
    #expect(store.botChoiceReplyServers.contains(server) == supportsChoiceReply)

    let cardContent = "Before I go on:\n\n```choices\nKeep the old lease?\n- Keep it\n- Replace it\n```"
    let source = ChatMessage(role: .assistant, content: cardContent, metadata: [
        "herdrJournal": "\(server.id):45",
        AppStore.Submission.journalCore: "core"
    ], turnState: .finished)
    bot.messages = [source]
    let blocks = ChatCardParser.parseVisibleReply(cardContent)
    let cardIndex = try #require(blocks.firstIndex { if case .choices = $0 { true } else { false } })

    // Draft/page approvals remain excluded from durable workspace submission.
    let draftRow = ChatMessage(role: .user, content: "Send it", metadata: [ChoiceReply.cardKey: "draftSent.0"], replyToID: source.id)
    let pageRow = ChatMessage(role: .user, content: "Approve", metadata: [ChoiceReply.cardKey: "pageReview.0"], replyToID: source.id)
    #expect(!store.canSubmitToWorkspace(draftRow, bot: bot))
    #expect(!store.canSubmitToWorkspace(pageRow, bot: bot))

    #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: source.id, index: cardIndex,
                                    expected: blocks[cardIndex], choice: .option("Keep it")))
    let user = try #require(bot.messages.first { $0.role == .user })
    #expect(source.metadata["picked.\(cardIndex)"] == "Keep it")
    #expect(user.metadata[ChoiceReply.cardKey] == "picked.\(cardIndex)")
    #expect(user.displayedChoiceQuote == "Fixture: Keep the old lease?")

    try await waitUntil(timeout: .seconds(10)) { bot.messages.contains { $0.content == "Kept the lease." } }
    #expect(store.turns.nextMessages.isEmpty)
    #expect(posts.all.count == 1)
    #expect(delays.all == [.seconds(1)])
    let body = try #require(JSONSerialization.jsonObject(with: posts.all[0]) as? [String: Any])
    #expect(body["client_message_id"] as? String == user.id.uuidString)
    if supportsChoiceReply {
        #expect(body["text"] as? String == "Keep it")
        let replyTo = try #require(body["reply_to"] as? [String: Any])
        #expect(replyTo["core"] as? String == "core" && replyTo["id"] as? Int == 45)
        let choice = try #require(body["choice_reply"] as? [String: Any])
        #expect(choice["card"] as? Int == 0)
        #expect(choice["card_key"] as? String == "picked.\(cardIndex)")
        #expect(choice["quote"] as? String == "Fixture: Keep the old lease?")
    } else {
        #expect(body["choice_reply"] == nil)
        #expect(body["reply_to"] == nil)
        #expect(body["text"] as? String == "In reply to “Fixture: Keep the old lease?”\nKeep it")
    }
    let requests = MockHTTPProtocol.recorded(http.host)
    #expect(!requests.contains { $0.url?.path.contains("/agents/") == true })
    #expect(requests.contains { $0.url?.path == endpoint + "/by-client/" + user.id.uuidString })
    #expect(!bot.messages.contains { $0.turnState == .notSent })
}
