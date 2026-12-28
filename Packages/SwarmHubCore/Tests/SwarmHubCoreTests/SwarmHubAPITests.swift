import Foundation
import Testing
@testable import SwarmHubCore

private final class MockSwarmHubTransport: SwarmHubHTTPTransport, @unchecked Sendable {
    struct RecordedCall: Sendable {
        let endpoint: SwarmHubEndpoint
    }

    private let lock = NSLock()
    private var _calls: [RecordedCall] = []
    private let handler: @Sendable (SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse

    var calls: [RecordedCall] {
        lock.withLock { _calls }
    }

    init(handler: @escaping @Sendable (SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse) {
        self.handler = handler
    }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        lock.withLock { _calls.append(RecordedCall(endpoint: endpoint)) }
        return try await handler(endpoint)
    }
}

private func jsonObject(from data: Data?) throws -> [String: Any] {
    let raw = try #require(data)
    return try #require(JSONSerialization.jsonObject(with: raw) as? [String: Any])
}

struct SwarmHubAPITests {
    // MARK: - Path Validation & URLRequest Construction

    @Test func validatedPathSegmentRejectsTraversalAndEscapesSlashes() throws {
        #expect(throws: SwarmHubEndpointError.invalidPathComponent("")) {
            _ = try SwarmHubWire.validatedPathSegment("")
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent(".")) {
            _ = try SwarmHubWire.validatedPathSegment(".")
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent("..")) {
            _ = try SwarmHubWire.validatedPathSegment("..")
        }
        #expect(try SwarmHubWire.validatedPathSegment("core-1.v2") == "core-1.v2")
        #expect(try SwarmHubWire.validatedPathSegment("a/b") == "a%2Fb")

        let endpoint = SwarmHubEndpoint(method: .post, path: "/api/fleet/todos", body: Data("{}".utf8), timeout: 42)
        let req = try endpoint.urlRequest(
            baseURL: try #require(URL(string: "https://host.ts.net:8444/")),
            bearerToken: "secret-tok",
            additionalHeaders: ["X-SwarmHub-App": "test"]
        )
        #expect(req.url?.absoluteString == "https://host.ts.net:8444/api/fleet/todos")
        #expect(req.httpMethod == "POST")
        #expect(req.timeoutInterval == 42)
        #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer secret-tok")
        #expect(req.value(forHTTPHeaderField: "Accept") == "application/json")
        #expect(req.value(forHTTPHeaderField: "Content-Type") == "application/json")
        #expect(req.value(forHTTPHeaderField: "X-SwarmHub-App") == "test")
    }

    @Test func urlRequestRejectsRelativeAndHostOverridePathsWithoutLeakingBearerToken() throws {
        let baseURL = try #require(URL(string: "https://host.ts.net:8444/"))
        for craftedPath in ["@attacker.example/api", ".attacker.example/api", "//attacker.example/api", "api/fleet/todos"] {
            let endpoint = SwarmHubEndpoint(method: .get, path: craftedPath)
            #expect(throws: SwarmHubEndpointError.invalidURL(craftedPath)) {
                _ = try endpoint.urlRequest(baseURL: baseURL, bearerToken: "secret-tok")
            }
        }
    }

    @Test func botHistoryPercentEncodesQueryDelimitersAndAllowsDots() throws {
        let injected = try SwarmHubEndpoint.botHistory(bot: "a&compact=1+x=y", limit: 50)
        #expect(injected.path == "/api/bots/history?limit=50&bot=a%26compact%3D1%2Bx%3Dy")

        let dot = try SwarmHubEndpoint.botHistory(bot: ".", limit: 10)
        #expect(dot.path == "/api/bots/history?limit=10&bot=.")

        let doubleDot = try SwarmHubEndpoint.botHistory(bot: "..", limit: 10)
        #expect(doubleDot.path == "/api/bots/history?limit=10&bot=..")
    }

    // MARK: - Todos API

    @Test func apiClientRoundTripsFleetAndBotTodoEndpoints() async throws {
        let todoJSON = """
        {"id":42,"bot_id":"bot-1","bot_name":"Builder","title":"Ship Phase 1B","status":"in_review","source":"bot","created_ms":100,"updated_ms":200}
        """
        let transport = MockSwarmHubTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/fleet/todos"):
                return SwarmHubHTTPResponse(data: Data(#"{"generated_ms":999,"todos":[\#(todoJSON)]}"#.utf8))
            case (.post, "/api/bots/bot-1/todos"):
                return SwarmHubHTTPResponse(data: Data(#"{"todo":\#(todoJSON)}"#.utf8), statusCode: 201)
            case (.patch, "/api/bots/bot-1/todos/42"):
                return SwarmHubHTTPResponse(data: Data(#"{"todo":\#(todoJSON),"unblocked":[]}"#.utf8))
            default:
                Issue.record("Unexpected todo route: \(endpoint.method.rawValue) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }
        let client = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: true)

        let snapshot = try await client.fleetTodos()
        #expect(snapshot.generatedMs == 999)
        #expect(snapshot.openBadgeCount == 1)

        let created = try await client.createTodo(
            botID: "bot-1",
            title: "Ship Phase 1B",
            status: "queued",
            eta: " ~10m ",
            parentID: 7,
            dependsOn: [3, 4],
            detail: "Phase 1B"
        )
        #expect(created.todo.id == 42)

        let updated = try await client.updateTodo(
            botID: "bot-1",
            todoID: 42,
            status: "done",
            detail: " Approved ",
            eta: "   ",
            force: true
        )
        #expect(updated.todo.id == 42)
        #expect(updated.unblocked == [])

        _ = try await client.renameTodo(botID: "bot-1", todoID: 42, title: "Renamed")
        _ = try await client.dismissTodo(botID: "bot-1", todoID: 42, force: false)

        let calls = transport.calls
        #expect(calls.count == 5)
        let createBody = try jsonObject(from: calls[1].endpoint.body)
        #expect(createBody["title"] as? String == "Ship Phase 1B")
        #expect(createBody["eta"] as? String == "~10m")
        #expect(createBody["parent_id"] as? Int == 7)
        #expect(createBody["depends_on"] as? [Int] == [3, 4])

        let updateBody = try jsonObject(from: calls[2].endpoint.body)
        #expect(updateBody["status"] as? String == "done")
        #expect(updateBody["detail"] as? String == "Approved")
        #expect(updateBody["eta"] == nil)
        #expect(updateBody["force"] as? Bool == true)

        let renameBody = try jsonObject(from: calls[3].endpoint.body)
        #expect(renameBody["title"] as? String == "Renamed")

        let dismissBody = try jsonObject(from: calls[4].endpoint.body)
        #expect(dismissBody["status"] as? String == "dismissed")
        #expect(dismissBody["force"] as? Bool == false)
    }

    // MARK: - Playbooks & Standing Rules API

    @Test func apiClientRoundTripsPlaybookEndpoints() async throws {
        let row = #"{"slug":"s24","title":"S24","body_md":"Steps","bot_id":"bot-1","is_fleet":true,"enabled":true}"#
        let transport = MockSwarmHubTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/bots/bot-1/playbooks"):
                return SwarmHubHTTPResponse(data: Data(#"{"playbooks":[\#(row)]}"#.utf8))
            case (.post, "/api/bots/bot-1/playbooks"):
                return SwarmHubHTTPResponse(data: Data(#"{"playbook":\#(row)}"#.utf8), statusCode: 201)
            case (.post, "/api/bots/bot-1/playbooks/s24/verify"):
                return SwarmHubHTTPResponse(data: Data(#"{"playbook":\#(row)}"#.utf8))
            case (.patch, "/api/bots/bot-1/playbooks/s24"):
                return SwarmHubHTTPResponse(data: Data(#"{"playbook":\#(row)}"#.utf8))
            default:
                Issue.record("Unexpected playbook route: \(endpoint.method.rawValue) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }
        let client = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: false)

        let listed = try await client.listPlaybooks(botID: "bot-1")
        #expect(listed.map(\.slug) == ["s24"])
        let saved = try await client.upsertPlaybook(botID: "bot-1", draft: BotPlaybookDraft(slug: "s24", title: "S24", bodyMd: "Steps", fleet: true))
        #expect(saved.isFleet)
        _ = try await client.verifyPlaybook(botID: "bot-1", slug: "s24", isFleet: true)
        _ = try await client.setPlaybookEnabled(botID: "bot-1", slug: "s24", enabled: false, isFleet: true)

        let calls = transport.calls
        #expect(calls.count == 4)
        #expect(try jsonObject(from: calls[2].endpoint.body)["fleet"] as? Bool == true)
        let toggleBody = try jsonObject(from: calls[3].endpoint.body)
        #expect(toggleBody["enabled"] as? Bool == false)
        #expect(toggleBody["fleet"] as? Bool == true)
    }

    // MARK: - Missions API

    @Test func apiClientRoundTripsMissionEndpoints() async throws {
        let missionJSON = """
        {"id":5,"bot":"bot-1","objective":"Keep CI green","state":"active","interval_seconds":3600,"spent_today_usd":0,"cycle":2,"next_ms":1000,"running":false,"stalls":0,"detail":"OK","next_step":"Check"}
        """
        let transport = MockSwarmHubTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/bots/bot-1/mission?limit=60"):
                return SwarmHubHTTPResponse(data: Data(#"{"mission":\#(missionJSON),"journal":[]}"#.utf8))
            case (.post, "/api/bots/bot-1/mission"):
                return SwarmHubHTTPResponse(data: Data(#"{"mission":\#(missionJSON)}"#.utf8))
            case (.post, "/api/bots/bot-1/mission/plant"):
                return SwarmHubHTTPResponse(data: Data(#"{"mission":\#(missionJSON)}"#.utf8))
            case (.post, "/api/bots/bot-1/mission/wake"):
                return SwarmHubHTTPResponse(data: Data(#"{"mission":\#(missionJSON)}"#.utf8))
            case (.post, "/api/bots/bot-1/mission/note"):
                return SwarmHubHTTPResponse(data: Data(#"{"kept":true}"#.utf8))
            case (.post, "/api/bots/bot-1/mission/rate"):
                return SwarmHubHTTPResponse(data: Data(#"{"mission":\#(missionJSON)}"#.utf8))
            default:
                Issue.record("Unexpected mission route: \(endpoint.method.rawValue) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }
        let client = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: true)

        let page = try await client.mission(botID: "bot-1", limit: 60)
        #expect(page.mission?.id == 5)

        _ = try await client.setMission(
            botID: "bot-1",
            objective: "Keep CI green",
            intervalSeconds: 3600,
            dailyBudgetUSD: 5.0,
            noBudget: false,
            wakeMode: "main_directed"
        )
        _ = try await client.plantMission(botID: "bot-1", objective: "Keep CI green", chiefID: "chief-1", reason: "Owner")
        _ = try await client.changeMission(botID: "bot-1", action: .wake)
        try await client.noteMission(botID: "bot-1", text: "Good cycle")
        _ = try await client.rateMission(botID: "bot-1", value: "productive", note: "Shipped fix")

        let calls = transport.calls
        #expect(calls.count == 6)
        let setBody = try jsonObject(from: calls[1].endpoint.body)
        #expect(setBody["interval_seconds"] as? Int == 3600)
        #expect(setBody["daily_budget_usd"] as? Double == 5.0)
        #expect(setBody["no_budget"] == nil)
        #expect(setBody["wake_mode"] as? String == "main_directed")

        let plantBody = try jsonObject(from: calls[2].endpoint.body)
        #expect(plantBody["chief"] as? String == "chief-1")

        let noteBody = try jsonObject(from: calls[4].endpoint.body)
        #expect(noteBody["text"] as? String == "Good cycle")

        let rateBody = try jsonObject(from: calls[5].endpoint.body)
        #expect(rateBody["value"] as? String == "productive")
        #expect(rateBody["note"] as? String == "Shipped fix")
    }

    @Test func missionSettingsAloneLeaveTheObjectiveOut() throws {
        let on = try jsonObject(from: JSONEncoder().encode(MissionSetRequest(intervalSeconds: 3600, wakeMode: "self_timer")))
        #expect(Set(on.keys) == ["interval_seconds", "wake_mode"])
        let off = try jsonObject(from: JSONEncoder().encode(MissionSetRequest(wakeMode: "main_directed")))
        #expect(Set(off.keys) == ["wake_mode"])
        // An empty objective is something else: it clears the mission, so it must reach the server.
        let clear = try jsonObject(from: JSONEncoder().encode(MissionSetRequest(objective: "")))
        #expect(clear["objective"] as? String == "")
        #expect(try JSONDecoder().decode(MissionSetRequest.self, from: Data(#"{"wake_mode":"self_timer"}"#.utf8)).objective == nil)
    }

    @Test func heartbeatSettingFollowsTheMissionAndSaysWhyItWaits() {
        func mission(_ wakeMode: String?, interval: Int = 7200, state: String = "active") -> WorkspaceMission {
            WorkspaceMission(id: 1, bot: "bot-1", objective: "Keep CI green", state: state, intervalSeconds: interval,
                             cycle: 0, nextMs: 0, running: false, stalls: 0, detail: "", nextStep: "", wakeMode: wakeMode)
        }
        func setting(_ mission: WorkspaceMission?, main: Bool = false, sleeping: Bool = false, initiative: Bool = true) -> HeartbeatSetting {
            HeartbeatSetting(mission: mission, isMainBot: main, isSleeping: sleeping, takesInitiative: initiative)
        }
        let on = setting(mission("self_timer"))
        #expect(on.isOn && on.showsInterval && on.intervalSeconds == 7200 && on.hold == nil)
        #expect(on.intervals.first == 1_800 && on.intervals.last == 86_400)
        #expect(!setting(mission("main_directed")).showsInterval)
        #expect(!setting(nil).isOn && !setting(mission("self_timer", state: "stopped")).isOn)
        // Another rhythm, set by the main bot, stays among the choices.
        #expect(setting(mission("self_timer", interval: 5_400)).intervals.contains(5_400))
        // The main bot keeps its interval, with or without a mission.
        #expect(setting(nil, main: true).showsInterval && setting(mission("main_directed"), main: true).isOn)
        #expect(setting(mission("self_timer"), sleeping: true, initiative: false).hold == .sleeping)
        #expect(setting(mission("self_timer"), initiative: false).hold == .initiativeOff)
        let captions = [on, setting(nil), setting(nil, main: true), setting(nil, sleeping: true), setting(nil, initiative: false)].map(\.captionKey)
        #expect(Set(captions).count == 5)
    }

    // MARK: - Email Drafts & Bot Directory / History API

    @Test func apiClientRoundTripsEmailDraftsAndBotDirectoryHistoryEndpoints() async throws {
        struct SimpleDraftSuggestion: Decodable, Equatable {
            let state: String
            let revision: Int64
        }
        struct SimplePending: Decodable, Equatable {
            let message: Int64
            let botId: String
        }
        struct SimpleHistory: Decodable, Equatable {
            let more: Bool
        }

        let session = WorkspaceSessionRef(core: "core-1", address: "addr/1", createdMs: 12345)
        let transport = MockSwarmHubTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/history/core-1/addr%2F1/12345/email-drafts/77"):
                return SwarmHubHTTPResponse(data: Data(#"{"state":"suggested","revision":1}"#.utf8))
            case (.post, "/api/history/core-1/addr%2F1/12345/email-drafts/77/send"):
                return SwarmHubHTTPResponse(data: Data(#"{"state":"sent","revision":2}"#.utf8))
            case (.post, "/api/history/core-1/addr%2F1/12345/email-drafts/77/dismiss"):
                return SwarmHubHTTPResponse(data: Data(#"{"dismissed":true}"#.utf8))
            case (.get, "/api/email-drafts/pending?bot=bot%201"):
                return SwarmHubHTTPResponse(data: Data(#"{"drafts":[{"message":77,"bot_id":"bot 1"}]}"#.utf8))
            case (.get, "/api/bots"):
                return SwarmHubHTTPResponse(data: Data(#"{"bots":[],"main":null}"#.utf8))
            case (.get, "/api/bots/history?limit=50&bot=bot-1&compact=1&after=10&include_person=1"):
                return SwarmHubHTTPResponse(data: Data(#"{"more":false}"#.utf8))
            case (.post, "/api/bots/bot-1/read"):
                return SwarmHubHTTPResponse(data: Data("{}".utf8))
            case (.get, "/api/browser-box/bot"):
                return SwarmHubHTTPResponse(data: Data(#"{"bot":"bot-1"}"#.utf8))
            default:
                Issue.record("Unexpected route: \(endpoint.method.rawValue) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }
        let client = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: true)

        let draft = try await client.emailDraft(session: session, message: 77, as: SimpleDraftSuggestion.self)
        #expect(draft == SimpleDraftSuggestion(state: "suggested", revision: 1))

        let sent = try await client.sendEmailDraft(
            session: session,
            message: 77,
            request: EmailDraftSendRequest(revision: 1, accountId: "acct-1", to: ["a@b.com"], subject: "Hi", body: "Text"),
            timeout: 60,
            as: SimpleDraftSuggestion.self
        )
        #expect(sent.state == "sent")

        let dismissResp = try await client.dismissEmailDraftResponse(session: session, message: 77, revision: 1, timeout: 20)
        let ack = try SwarmHubWire.makeDecoder().decode(EmailDraftDismissAck.self, from: dismissResp.data)
        #expect(ack.dismissed)

        let pending = try await client.pendingEmailDrafts(bot: "bot 1", as: SimplePending.self)
        #expect(pending == [SimplePending(message: 77, botId: "bot 1")])

        let dir = try await client.botDirectory()
        #expect(dir.bots.isEmpty)

        let history = try await client.botHistory(bot: "bot-1", after: 10, limit: 50, compact: true, includePerson: true, as: SimpleHistory.self)
        #expect(history.more == false)

        try await client.markBotRead(botID: "bot-1", through: 88)
        let holder = try await client.browserBoxBot()
        #expect(holder.bot == "bot-1")

        #expect(transport.calls.count == 8)
        #expect(try jsonObject(from: transport.calls[6].endpoint.body)["through"] as? Int == 88)
    }

    // MARK: - Pure-Swift Shared State & Presentation Helpers

    @Test func todoGroupingFilteringAndPlaybookPartitioningWorkConsistently() {
        let parent = FleetBotTodo(id: 1, botID: "11111111-1111-1111-1111-111111111111", botName: "Alpha", title: "Epic", status: "in_progress", source: "bot", createdMs: 10, updatedMs: 20)
        let review = FleetBotTodo(id: 2, botID: "11111111-1111-1111-1111-111111111111", botName: "Alpha", title: "Sign off", status: "in_review", source: "bot", createdMs: 11, updatedMs: 25, parentID: 1, blockedBy: [1])
        let failed = FleetBotTodo(id: 3, botID: "22222222-2222-2222-2222-222222222222", botName: "Beta", title: "Fix CI", status: "failed", source: "bot", createdMs: 12, updatedMs: 30)
        let helper = FleetBotTodo(id: 4, botID: "11111111-1111-1111-1111-111111111111", botName: "Alpha", title: "Helper", status: "in_progress", source: "helper")

        let snapshot = FleetTodosSnapshot(generatedMs: 100, todos: [parent, review, failed, helper])
        let sections = snapshot.groupedOpenSections()
        #expect(sections.map(\.rank) == [0, 1, 2])
        #expect(sections.map(\.statusLabel) == ["Failed", "In review", "In progress"])
        #expect(sections[0].items.map(\.id) == [3])
        #expect(sections[1].items.map(\.id) == [2])
        #expect(sections[2].items.map(\.id) == [1])

        #expect(review.displayTitle(parent: snapshot.todoLookup[1]) == "Epic · Sign off")
        #expect(review.blockedReferencesText == "Blocked · After #todo-1")
        #expect(parent.blockedReferencesText == nil)
        #expect(snapshot.filteredOpenTodos(botID: "11111111-1111-1111-1111-111111111111").map(\.id) == [2, 1])

        let rule1 = BotPlaybook(slug: "r1", title: "R1", triggers: .init(always: true), bodyMd: String(repeating: "a", count: 2048), enabled: true, botID: "b1")
        let rule2 = BotPlaybook(slug: "r2", title: "R2", triggers: .init(always: true), bodyMd: String(repeating: "b", count: 2048), enabled: true, botID: "b1")
        let disabledRule = BotPlaybook(slug: "r3", title: "R3", triggers: .init(always: true), bodyMd: "x", enabled: false, botID: "b1")
        let conditional = BotPlaybook(slug: "p1", title: "P1", triggers: .init(keywords: ["ci"]), bodyMd: "steps", enabled: true, botID: "b1")

        let partition = BotPlaybookPartition([rule1, rule2, disabledRule, conditional])
        #expect(partition.standingRules.map(\.slug) == ["r1", "r2", "r3"])
        #expect(partition.conditionalPlaybooks.map(\.slug) == ["p1"])
        #expect(partition.activeStandingRules.map(\.slug) == ["r1", "r2"])
        #expect(partition.usedBytes == 4096)
        #expect(partition.overBudget == true)
        #expect(partition.budgetSummary == "2/3 active · 4.0 / 3.0 KiB")

        let replaced = BotPlaybook(slug: "r1", title: "R1 updated", triggers: .init(always: true), bodyMd: "short", enabled: true, botID: "b1")
        let updatedList = BotPlaybookPartition.applying(replaced, to: [rule1, conditional])
        #expect(updatedList.count == 2)
        #expect(updatedList.first?.title == "R1 updated")

        var folds = BotExchangeFoldState<String>()
        #expect(!folds.isOpen("ex-1"))
        folds.toggle("ex-1")
        #expect(folds.isOpen("ex-1"))
        folds.foldAll()
        #expect(!folds.isOpen("ex-1"))

        let keys = BotExchangeDedupeKey.keys(exchangeID: 10, aboutID: 5, isReply: true)
        #expect(keys == [BotExchangeDedupeKey(exchangeID: 10, isReply: true), BotExchangeDedupeKey(exchangeID: 5, isReply: true)])

        #expect(MissionPresentation.rhythm(14_400) == "Every 4 hours")
        #expect(MissionPresentation.budget("2,50") == .some(2.5))
        #expect(MissionPresentation.budget("") == .some(nil))
        #expect(MissionPresentation.budget("0") == nil)
        #expect(MissionPresentation.kind("skipped_all_quiet") == "Skipped (quiet)")
    }

    @Test func fleetBotTodoMatchesBotRequiresNonEmptyIDsBeforeIDMatch() {
        let emptyIDTodo = FleetBotTodo(
            id: 99,
            botID: "",
            botName: "Alpha",
            title: "Task",
            status: "queued",
            source: "bot",
            createdMs: 1,
            updatedMs: 1
        )
        #expect(emptyIDTodo.matchesBot(id: "", name: "Beta") == false)
        #expect(emptyIDTodo.matchesBot(id: "", name: "alpha") == true)
    }

    @Test func apiClientDecodesPlaybooksInSnakeCaseModeAndFleetTodosInDefaultMode() async throws {
        let row = #"{"slug":"s24","title":"S24","body_md":"Steps","bot_id":"bot-1","is_fleet":true,"enabled":true}"#
        let todoJSON = """
        {"id":42,"bot_id":"bot-1","bot_name":"Builder","title":"Ship Phase 1B","status":"in_review","source":"bot","created_ms":100,"updated_ms":200}
        """
        let transport = MockSwarmHubTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/bots/bot-1/playbooks"):
                return SwarmHubHTTPResponse(data: Data(#"{"playbooks":[\#(row)]}"#.utf8))
            case (.post, "/api/bots/bot-1/playbooks"):
                return SwarmHubHTTPResponse(data: Data(#"{"playbook":\#(row)}"#.utf8), statusCode: 201)
            case (.get, "/api/fleet/todos"):
                return SwarmHubHTTPResponse(data: Data(#"{"generated_ms":999,"todos":[\#(todoJSON)]}"#.utf8))
            default:
                Issue.record("Unexpected route: \(endpoint.method.rawValue) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }

        let iosClient = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: true)
        let listed = try await iosClient.listPlaybooks(botID: "bot-1")
        #expect(listed.map(\.slug) == ["s24"])
        #expect(listed.first?.bodyMd == "Steps")
        #expect(listed.first?.isFleet == true)
        let saved = try await iosClient.upsertPlaybook(botID: "bot-1", draft: BotPlaybookDraft(slug: "s24", title: "S24", bodyMd: "Steps", fleet: true))
        #expect(saved.botID == "bot-1")
        #expect(saved.isFleet)

        let macClient = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: false)
        let snapshot = try await macClient.fleetTodos()
        #expect(snapshot.generatedMs == 999)
        #expect(snapshot.todos.first?.id == 42)
        #expect(snapshot.todos.first?.botID == "bot-1")
        #expect(snapshot.todos.first?.botName == "Builder")
    }
}
