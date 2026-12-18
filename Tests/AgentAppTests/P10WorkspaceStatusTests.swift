import Foundation
import Testing
@testable import AgentApp

private func p10Status(_ user: ChatMessage, bot: Bot, state: String = "working", text: String = "Working.",
                       revision: String = "first") -> HerdrClient.TaskStatus {
    .init(bot: bot.id.uuidString.lowercased(), clientId: user.id.uuidString, taskId: 41,
          revision: revision, state: state, text: text, final: false)
}

@MainActor @Test func p10ReconnectProjectsOneNonfinalLineAndPreservesProgress() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    store.bots = [bot]
    let server = store.herdrServer(for: bot)
    let user = ChatMessage(role: .user, content: "yes", metadata: [AppStore.herdrTaskIDKey: "\(server.id):41"])
    let row = ChatMessage(role: .assistant, content: "", isStreaming: true)
    row.workspaceQuestion = user
    bot.messages = [user, row]
    let payload: [String: Any] = ["agents": [], "templates": [], "task_statuses": [
        ["bot": bot.id.uuidString, "client_id": user.id.uuidString, "task_id": 41, "revision": "first",
         "state": "queued_behind_active_work", "text": "Queued behind active work.", "final": false]
    ]]
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let workspace = try decoder.decode(HerdrClient.Workspace.self, from: JSONSerialization.data(withJSONObject: payload))
    let statuses = try #require(workspace.taskStatuses)
    let start = ContinuousClock.now
    store.projectWorkspaceStatuses(statuses, on: server, started: start)
    #expect(user.workspaceLine == "Queued behind active work.")
    #expect(user.modelText == "yes")
    #expect(bot.messages.count == 2)
    let approval = p10Status(user, bot: bot, state: "awaiting_approval", text: "Waiting for approval.")
    store.projectWorkspaceStatuses([approval], on: server, started: .now)
    store.projectWorkspaceStatuses(statuses, on: server, started: start)
    #expect(user.workspaceLine == "Waiting for approval.")
    store.projectWorkspaceStatuses([p10Status(user, bot: bot, revision: "stale")], on: server, started: .now)
    #expect(user.workspaceLine == "Waiting for approval.")
    store.projectWorkspaceStatuses([p10Status(user, bot: bot)], on: server, started: .now)
    #expect(user.workspaceLine == "Working.")
    row.applyStreamedText("First", replacing: false, at: .now)
    #expect(user.workspaceLine == nil)
    store.projectWorkspaceStatuses(statuses, on: server, started: .now)
    row.applyStreamedText(" second", replacing: false, at: .now)
    #expect(row.content == "First second")
    #expect(user.workspaceLine == nil)
}

@MainActor @Test func p10PreAdmissionRosterCannotRetireConfirmedReceipt() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    store.bots = [bot]
    let server = store.herdrServer(for: bot)
    let user = ChatMessage(role: .user, content: "yes")
    bot.messages = [user]
    store.pinSubmission(user, bot: bot)
    user.metadata[AppStore.Submission.attempted] = "1"

    // Two overlapping reads start before admission. Only the first sees the new task.
    let first = ContinuousClock.now.advanced(by: .seconds(-2))
    let stale = first.advanced(by: .seconds(1))
    store.projectWorkspaceStatuses([p10Status(user, bot: bot)], on: server, started: first)
    #expect(user.workspaceLine == "Working.")
    user.confirmWorkspaceTask(41, server: server.id)
    store.projectWorkspaceStatuses([], on: server, started: stale)
    #expect(!user.workspaceRetired)
    #expect(user.workspaceLine == "Working.")
    let approval = p10Status(user, bot: bot, state: "awaiting_approval", text: "Waiting for approval.")
    store.projectWorkspaceStatuses([approval], on: server, started: .now)
    #expect(user.workspaceLine == "Waiting for approval.")
    store.projectWorkspaceStatuses([], on: server, started: .now)
    #expect(user.workspaceRetired)
}

@MainActor @Test(arguments: ["edit", "cancel", "missing", "linked"])
func p10SuppressesLateStatusAfterInvalidation(reason: String) {
    let bot = Bot(name: "Fixture", backend: .herdr)
    let user = ChatMessage(role: .user, content: "yes", metadata: [AppStore.herdrTaskIDKey: "s:41"])
    let status = p10Status(user, bot: bot)
    func apply(_ value: HerdrClient.TaskStatus?) {
        user.projectWorkspaceStatus(value, task: 41, bot: bot.id, server: "s", started: .now)
    }
    apply(p10Status(ChatMessage(role: .user, content: "different"), bot: bot))
    user.projectWorkspaceStatus(status, task: 41, bot: UUID(), server: "s", started: .now)
    user.projectWorkspaceStatus(status, task: 42, bot: bot.id, server: "s", started: .now)
    #expect(user.workspaceLine == nil)
    apply(status)
    #expect(user.workspaceLine == "Working.")
    switch reason {
    case "edit": user.content = "edited"
    case "cancel": user.retireWorkspaceStatus()
    case "missing": apply(nil)
    default:
        let reply = ChatMessage(role: .assistant, content: "Progress")
        AppStore.applyHerdrReplyCorrelation(to: reply, replyToId: 41, replyToExcerpt: nil, serverID: "s", in: [user, reply])
    }
    apply(status)
    #expect(user.workspaceLine == nil)
}

@MainActor @Test func p10UnconfirmedTimerCannotClaimReceiptOrOverwriteConfirmation() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    store.bots = [bot]
    let user = ChatMessage(role: .user, content: "yes")
    bot.messages = [user]
    store.pinSubmission(user, bot: bot)
    store.turns.nextMessages = [QueuedNextMessage(conversation: bot, bubble: user)]
    store.armWorkspaceReceipt(user, bot: bot, delay: .zero)
    try await waitUntil(timeout: .seconds(10)) { user.workspaceLine != nil }
    #expect(user.workspaceLine?.contains("unconfirmed") == true)
    #expect(HerdrMessageDelivery(user) == nil)
    store.armWorkspaceReceipt(user, bot: bot, delay: .zero)
    user.metadata[AppStore.herdrTaskIDKey] = "s:41"
    user.projectWorkspaceStatus(p10Status(user, bot: bot), task: 41, bot: bot.id, server: "s", started: .now)
    await Task.yield()
    #expect(user.workspaceLine == "Working.")
}

@MainActor @Test func p10YesBypassesHoldAndUsesExplicitQueueOnly() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    let path = "/api/bots/\(bot.id.uuidString.lowercased())/messages"
    let owner = bot.id.uuidString
    let user = ChatMessage(role: .user, content: "yes", metadata: [TurnWaitCopy.explicitQueue: "1"])
    let id = user.id.uuidString
    let http = MockHTTPProtocol.serve { request in
        if request.url?.path == path { return (202, ["queued": true, "task_id": 41]) }
        if request.url?.path == path + "/41" {
            return (200, ["core": "", "address": "", "created_ms": 0, "state": "pending",
                          "task_status": ["bot": owner, "client_id": id, "task_id": 41, "revision": "r",
                                          "state": "awaiting_approval", "text": "Waiting for approval.", "final": false]])
        }
        return (404, [:])
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    store.defaults.set([owner.lowercased()], forKey: "herdrTeamMembers.\(server.id)")
    store.burstQuiet = .seconds(30)
    // Plain composer sends remain burst-eligible on workspace-queued bots, while explicit
    // queue-only dispatch (`queueFollowUp: true` / `explicitQueue`) bypasses the hold and skips quick-ack.
    #expect(store.burstEligible(bot, replyToID: nil))
    try #require(store.dispatch(user, bot: bot, conversation: bot, waitWhenFull: true))
    try await waitUntil(timeout: .seconds(10)) { user.workspaceLine == "Waiting for approval." }
    let requests = MockHTTPProtocol.recorded(http.host)
    let data = try #require(requests.first(where: { $0.url?.path == path })?.bodyData)
    let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
    #expect(body["text"] as? String == "yes")
    #expect(body["queue_only"] as? Bool == true)
    #expect(!requests.contains { $0.url?.path.contains("quick_ack") == true })
    #expect(HerdrMessageDelivery(user) == .queued)
    user.metadata[AppStore.Submission.reason] = "Waiting for approval or a terminal decision."
    #expect(user.workspaceStatusLine == "Waiting for approval.")
    store.projectWorkspaceStatuses([p10Status(user, bot: bot, state: "received", text: "Received.", revision: "r")],
                                   on: server, started: .now)
    #expect(user.workspaceStatusLine == "Received. Waiting for approval or a terminal decision.")
}

@Test func p10SteerUsesCurrentSessionAndStableIdentity() async throws {
    let id = UUID()
    let http = MockHTTPProtocol.serve { _ in (200, ["delivered": true, "task_id": 42]) }
    let client = HerdrClient(baseURL: URL(string: "https://\(http.host)")!, token: "fixture", session: http.session)
    let agent = HerdrClient.Agent(address: "t1", name: "bot", state: "live", createdMs: 1, template: nil, status: .init(state: "working"), activeHumanTask: 41)
    let task = try await client.steerCurrentTurn(of: agent, core: "core", text: "yes", clientID: id)
    #expect(task == 42)
    let request = try #require(MockHTTPProtocol.recorded(http.host).first)
    #expect(request.url?.path == "/api/agents/t1/1/steer")
    let data = try #require(request.bodyData)
    let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
    #expect(body["expected_human_task"] as? Int == 41)
    #expect(body["reference"] as? String == "current")
    #expect(body["client_message_id"] as? String == id.uuidString)
    #expect(body["queue_only"] == nil)
}

@MainActor @Test func p10WorkspaceSteerSupportsRoutineTurnAndFallsBackToQueueOn409() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    let botID = bot.id.uuidString.lowercased()
    let agentName = bot.herdrAgentName
    let enqueuePath = "/api/bots/\(botID)/messages"
    let steerPath = "/api/agents/t1/1/steer"
    let steerStatus = LockedValue(200)
    let http = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        if path == "/api/workspace" {
            return (200, [
                "core": "core",
                "current_turn_steer": true,
                "bot_message_queue": true,
                "task_statuses": [],
                "templates": [],
                "agents": [[
                    "address": "t1",
                    "name": agentName,
                    "state": "live",
                    "created_ms": 1,
                    "status": ["state": "working"]
                ]]
            ])
        }
        if path == steerPath {
            if steerStatus.current == 200 {
                return (200, ["delivered": true, "task_id": 51])
            }
            return (409, ["error": "The intended turn is no longer available."])
        }
        if path == enqueuePath {
            return (202, ["queued": true, "task_id": 52])
        }
        if path.hasPrefix(enqueuePath + "/") {
            return (200, ["core": "core", "address": "t1", "created_ms": 1, "state": "sent"])
        }
        return (404, [:])
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    store.defaults.set([botID], forKey: "herdrTeamMembers.\(server.id)")

    // 1. Routine/outbox working turn (no active_human_task) still steers directly without expected_human_task.
    let routineSteer = ChatMessage(role: .user, content: "stop background check")
    let routineTarget = WorkspaceSteerTarget(session: .init(address: "t1", createdMs: 1), task: nil)
    #expect(store.sendWorkspaceSteer(routineSteer, bot: bot, session: routineTarget))
    try await waitUntil(timeout: .seconds(10)) { routineSteer.metadata["steer"] == "server" }
    let firstSteerReq = try #require(MockHTTPProtocol.recorded(http.host).first(where: { $0.url?.path == steerPath }))
    let firstBodyData = try #require(firstSteerReq.bodyData)
    let firstBody = try #require(JSONSerialization.jsonObject(with: firstBodyData) as? [String: Any])
    #expect(firstBody["expected_human_task"] == nil)
    #expect(firstBody["reference"] as? String == "current")

    // 2. If /steer returns 409 because the turn just ended, fall back cleanly to enqueue with the same client_message_id.
    _ = steerStatus.swap(409)
    let fallbackUser = ChatMessage(role: .user, content: "after race")
    #expect(store.sendWorkspaceSteer(fallbackUser, bot: bot, session: routineTarget))
    try await waitUntil(timeout: .seconds(10)) {
        MockHTTPProtocol.recorded(http.host).contains(where: { $0.url?.path == enqueuePath })
    }
    let enqueueReq = try #require(MockHTTPProtocol.recorded(http.host).first(where: { $0.url?.path == enqueuePath }))
    let enqueueBodyData = try #require(enqueueReq.bodyData)
    let enqueueBody = try #require(JSONSerialization.jsonObject(with: enqueueBodyData) as? [String: Any])
    #expect(enqueueBody["client_message_id"] as? String == fallbackUser.id.uuidString)
    #expect(enqueueBody["text"] as? String == "after race")
}

@Test func p10SteerCurrentTurnDecodesQueuedReceiptWithoutDeliveredAndRejectsMissingTaskID() async throws {
    let agent = HerdrClient.Agent(address: "t1", name: "bot", state: "live", createdMs: 1, template: nil, status: .init(state: "working"), activeHumanTask: 41)

    // Queued receipt omitting "delivered" key decodes cleanly and returns task_id.
    let queuedHTTP = MockHTTPProtocol.serve { _ in (202, ["queued": true, "task_id": 123]) }
    let queuedClient = HerdrClient(baseURL: URL(string: "https://\(queuedHTTP.host)")!, token: "fixture", session: queuedHTTP.session)
    let task = try await queuedClient.steerCurrentTurn(of: agent, core: "core", text: "yes", clientID: UUID())
    #expect(task == 123)

    // Queued receipt without task_id must not be accepted as confirmed delivery.
    let missingTaskHTTP = MockHTTPProtocol.serve { _ in (202, ["queued": true]) }
    let missingTaskClient = HerdrClient(baseURL: URL(string: "https://\(missingTaskHTTP.host)")!, token: "fixture", session: missingTaskHTTP.session)
    do {
        _ = try await missingTaskClient.steerCurrentTurn(of: agent, core: "core", text: "yes", clientID: UUID())
        Issue.record("Expected unconfirmedDelivery when queued receipt omits task_id")
    } catch let failure as HerdrClient.Failure {
        if case .unconfirmedDelivery = failure {} else {
            Issue.record("Expected unconfirmedDelivery, got \(failure)")
        }
    }
}

@MainActor @Test(arguments: ["idle", "active_human_task", "opencode_routine", "opencode_human"])
func p10WorkspaceSteerPreflightGuardRejectsInvalidTargetsAndFallsBackToQueue(scenario: String) async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Fixture", backend: .herdr)
    let botID = bot.id.uuidString.lowercased()
    let agentName = bot.herdrAgentName
    let enqueuePath = "/api/bots/\(botID)/messages"
    let steerPath = "/api/agents/t1/1/steer"

    let targetTask: Int? = scenario == "opencode_human" ? 41 : nil

    let http = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        if path == "/api/workspace" {
            var agentPayload: [String: Any] = [
                "address": "t1",
                "name": agentName,
                "state": "live",
                "created_ms": 1,
                "status": ["state": scenario == "idle" ? "idle" : "working"]
            ]
            switch scenario {
            case "active_human_task":
                agentPayload["active_human_task"] = 99
            case "opencode_routine":
                agentPayload["opencode_api"] = true
            case "opencode_human":
                agentPayload["opencode_api"] = true
                agentPayload["active_human_task"] = 41
            default:
                break
            }
            return (200, [
                "core": "core",
                "current_turn_steer": true,
                "bot_message_queue": true,
                "task_statuses": [],
                "templates": [],
                "agents": [agentPayload]
            ])
        }
        if path == enqueuePath {
            return (202, ["queued": true, "task_id": 60])
        }
        if path.hasPrefix(enqueuePath + "/") {
            return (200, ["core": "core", "address": "t1", "created_ms": 1, "state": "pending"])
        }
        return (404, [:])
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.botQueueCores[server] = "core"
    store.defaults.set([botID], forKey: "herdrTeamMembers.\(server.id)")

    let user = ChatMessage(role: .user, content: "guard \(scenario)")
    let target = WorkspaceSteerTarget(session: .init(address: "t1", createdMs: 1), task: targetTask)
    #expect(store.sendWorkspaceSteer(user, bot: bot, session: target))
    try await waitUntil(timeout: .seconds(10)) {
        MockHTTPProtocol.recorded(http.host).contains(where: { $0.url?.path == enqueuePath })
    }
    let requests = MockHTTPProtocol.recorded(http.host)
    #expect(!requests.contains(where: { $0.url?.path == steerPath }))
    let enqueueReq = try #require(requests.first(where: { $0.url?.path == enqueuePath }))
    let bodyData = try #require(enqueueReq.bodyData)
    let body = try #require(JSONSerialization.jsonObject(with: bodyData) as? [String: Any])
    #expect(body["client_message_id"] as? String == user.id.uuidString)
    #expect(body["text"] as? String == "guard \(scenario)")
}
