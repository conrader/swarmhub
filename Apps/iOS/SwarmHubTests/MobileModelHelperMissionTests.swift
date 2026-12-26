import Foundation
import SwarmHubCore
import Testing
@testable import SwarmHub

/// Isolated URLProtocol stub for testing model catalog, helper controls, and mission/goal API calls.
private final class ModelHelperMissionStubProtocol: URLProtocol, @unchecked Sendable {
    struct RecordedRequest: Sendable {
        let method: String
        let path: String
        let body: Data?
    }

    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: @Sendable (URLRequest, Data?) throws -> (Int, Data)] = [:]
    nonisolated(unsafe) private static var recorded: [String: [RecordedRequest]] = [:]

    static func register(host: String, handler: @escaping @Sendable (URLRequest, Data?) throws -> (Int, Data)) {
        lock.lock()
        handlers[host] = handler
        recorded[host] = []
        lock.unlock()
    }

    static func unregister(host: String) {
        lock.lock()
        handlers.removeValue(forKey: host)
        recorded.removeValue(forKey: host)
        lock.unlock()
    }

    static func requests(for host: String) -> [RecordedRequest] {
        lock.lock()
        defer { lock.unlock() }
        return recorded[host] ?? []
    }

    override class func canInit(with request: URLRequest) -> Bool {
        guard let host = request.url?.host else { return false }
        lock.lock()
        defer { lock.unlock() }
        return handlers[host] != nil
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let url = request.url, let host = url.host else {
            client?.urlProtocol(self, didFailWithError: URLError(.badURL))
            return
        }
        let bodyData = readBody(from: request)
        Self.lock.lock()
        let handler = Self.handlers[host]
        Self.recorded[host, default: []].append(
            RecordedRequest(
                method: request.httpMethod ?? "GET",
                path: url.path + (url.query.map { "?\($0)" } ?? ""),
                body: bodyData
            )
        )
        Self.lock.unlock()

        guard let handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.unsupportedURL))
            return
        }
        do {
            let (status, data) = try handler(request, bodyData)
            let response = HTTPURLResponse(
                url: url,
                statusCode: status,
                httpVersion: "HTTP/1.1",
                headerFields: ["Content-Type": "application/json"]
            )!
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}

    private func readBody(from request: URLRequest) -> Data? {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var data = Data()
        let bufferSize = 4096
        let buffer = UnsafeMutablePointer<UInt8>.allocate(capacity: bufferSize)
        defer { buffer.deallocate() }
        while stream.hasBytesAvailable {
            let count = stream.read(buffer, maxLength: bufferSize)
            if count <= 0 { break }
            data.append(buffer, count: count)
        }
        return data
    }
}

private func makeStubAPI(
    host: String,
    handler: @escaping @Sendable (URLRequest, Data?) throws -> (Int, Data)
) -> WorkspaceAPI {
    ModelHelperMissionStubProtocol.register(host: host, handler: handler)
    let config = WorkspaceAPI.makeSessionConfiguration(protocolClasses: [ModelHelperMissionStubProtocol.self])
    let session = URLSession(configuration: config)
    return WorkspaceAPI(
        base: URL(string: "https://\(host)")!,
        token: "test-token",
        session: session
    )
}

private func jsonObject(_ data: Data?) throws -> [String: Any] {
    let raw = try #require(data)
    return try #require(try JSONSerialization.jsonObject(with: raw) as? [String: Any])
}

@Suite("iOS Model Switcher, Helper Controls & Mission/Goal Parity")
struct MobileModelHelperMissionTests {

    // MARK: - 1. Runtime Model Catalog & Effort (Zero Hardcoded Model Names)

    @Test func decodesDynamicWorkspaceTemplatesAndMergesDiscoveredCatalog() async throws {
        let host = "catalog-\(UUID().uuidString.lowercased()).test"
        defer { ModelHelperMissionStubProtocol.unregister(host: host) }

        let api = makeStubAPI(host: host) { req, _ in
            if req.url?.path == "/api/workspace" {
                let json = """
                {
                  "core": "core-1",
                  "agents": [
                    {
                      "address": "bot-1",
                      "name": "planner",
                      "state": "live",
                      "created_ms": 1000,
                      "template": "runtime-alpha",
                      "codex_session_model": "model-alpha-1"
                    }
                  ],
                  "templates": [
                    {
                      "name": "runtime-alpha",
                      "description": "Primary runtime",
                      "runtime": {
                        "harness": "harness-alpha",
                        "provider": "provider-alpha",
                        "display_name": "Alpha Runtime"
                      },
                      "model_agent": "AlphaAgent",
                      "discover_models": true,
                      "models": [
                        {
                          "id": "model-alpha-1",
                          "label": "Alpha One"
                        }
                      ]
                    }
                  ],
                  "bot_reasoning_efforts": {
                    "bot-id-1": "high"
                  }
                }
                """
                return (200, Data(json.utf8))
            }
            if req.url?.path == "/api/runtime-models/runtime-alpha", req.httpMethod == "POST" {
                let json = """
                {
                  "models": [
                    {
                      "id": "model-alpha-1",
                      "supported_efforts": ["low", "medium", "high"],
                      "default_effort": "medium"
                    },
                    {
                      "id": "model-alpha-2",
                      "label": "Alpha Two",
                      "supported_efforts": ["medium", "high"],
                      "default_effort": "high"
                    }
                  ],
                  "truncated": false
                }
                """
                return (200, Data(json.utf8))
            }
            return (404, Data("{}".utf8))
        }

        let workspace = try await api.workspace()
        let template = try #require(workspace.templates.first)
        #expect(template.name == "runtime-alpha")
        #expect(template.displayLabel == "Alpha Runtime")
        #expect(template.takesModel == true)
        #expect(template.discoverModels == true)
        #expect(workspace.botReasoningEfforts?["bot-id-1"] == "high")

        let discovered = try await api.runtimeModels(for: template)
        #expect(discovered.count == 2)
        // Preset label preserved while live effort metadata from discovery is attached
        #expect(discovered[0].id == "model-alpha-1")
        #expect(discovered[0].label == "Alpha One")
        #expect(discovered[0].supportedEfforts == ["low", "medium", "high"])
        #expect(discovered[0].defaultEffort == "medium")
        #expect(discovered[1].id == "model-alpha-2")
        #expect(discovered[1].displayLabel == "Alpha Two")

        let effort = MobileModelChoice.effortOptions(for: "model-alpha-1", in: discovered)
        #expect(effort.levels == ["low", "medium", "high"])
        #expect(effort.defaultLevel == "medium")

        let bot = Bot(
            id: "bot-id-1",
            name: "Planner",
            agentName: "planner",
            main: true,
            template: "runtime-alpha",
            model: "",
            instructions: ""
        )
        #expect(MobileModelChoice.pillLabel(bot: bot, workspace: workspace) == "Alpha One")

        let switchedTemplateBot = Bot(
            id: "bot-id-1",
            name: "Planner",
            agentName: "planner",
            main: true,
            template: "runtime-beta",
            model: "",
            instructions: ""
        )
        #expect(MobileModelChoice.pillLabel(bot: switchedTemplateBot, workspace: workspace) == "runtime-beta")
    }

    @Test func postsModelEffortAndQuotaFallbackUpdatesToServer() async throws {
        let host = "model-update-\(UUID().uuidString.lowercased()).test"
        defer { ModelHelperMissionStubProtocol.unregister(host: host) }

        let api = makeStubAPI(host: host) { req, body in
            let path = req.url?.path ?? ""
            if path == "/api/bots/bot-123", req.httpMethod == "POST" {
                let obj = (try? JSONSerialization.jsonObject(with: body ?? Data()) as? [String: Any]) ?? [:]
                if let fallback = obj["fallback"] as? Bool {
                    let json = """
                    {"bot":{"id":"bot-123","template":"runtime-alpha","model":"model-alpha-2","fallback":\(fallback)}}
                    """
                    return (200, Data(json.utf8))
                }
                let template = obj["template"] as? String ?? ""
                let model = obj["model"] as? String ?? ""
                let json = """
                {"bot":{"id":"bot-123","template":"\(template)","model":"\(model)","fallback":true}}
                """
                return (200, Data(json.utf8))
            }
            if path == "/api/bot-agent-settings/bot-123", req.httpMethod == "POST" {
                let obj = (try? JSONSerialization.jsonObject(with: body ?? Data()) as? [String: Any]) ?? [:]
                let effortVal = obj["reasoning_effort"] as? String
                let effortJSON = effortVal.map { "\"\($0)\"" } ?? "null"
                let json = """
                {"supports_reasoning_effort":true,"reasoning_effort":\(effortJSON),"auto_mode":true}
                """
                return (200, Data(json.utf8))
            }
            return (404, Data("{}".utf8))
        }

        let savedBot = try await api.updateBotModel(botID: "BOT-123", template: "runtime-alpha", model: "model-alpha-2")
        #expect(savedBot.template == "runtime-alpha")
        #expect(savedBot.model == "model-alpha-2")

        let setEffort = try await api.setBotReasoningEffort(botID: "BOT-123", effort: "high")
        #expect(setEffort.supportsReasoningEffort == true)
        #expect(setEffort.reasoningEffort == "high")

        let resetEffort = try await api.setBotReasoningEffort(botID: "BOT-123", effort: nil)
        #expect(resetEffort.reasoningEffort == nil)

        let fallbackSaved = try await api.setBotQuotaFallback(botID: "BOT-123", enabled: false)
        #expect(fallbackSaved == false)

        let recorded = ModelHelperMissionStubProtocol.requests(for: host)
        #expect(recorded.count == 4)

        let modelPayload = try jsonObject(recorded[0].body)
        #expect(modelPayload["template"] as? String == "runtime-alpha")
        #expect(modelPayload["model"] as? String == "model-alpha-2")

        let effortPayload = try jsonObject(recorded[1].body)
        #expect(effortPayload["reasoning_effort"] as? String == "high")

        let resetPayload = try jsonObject(recorded[2].body)
        #expect(resetPayload["reasoning_effort"] is NSNull)

        let fallbackPayload = try jsonObject(recorded[3].body)
        #expect(fallbackPayload["fallback"] as? Bool == false)
    }

    @Test func claudeEffortOptionsDefaultLabelsResetOnModelChangeAndOlderServers() throws {
        let claudeModels: [Workspace.Template.Model] = [
            .init(id: "opus", label: "Opus 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high"),
            .init(id: "sonnet", label: "Sonnet 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high"),
            .init(id: "claude-opus-4-6", label: "Opus 4.6", supportedEfforts: ["low", "medium", "high", "max"], defaultEffort: "high"),
            .init(id: "claude-haiku-4-5-20251001", label: "Haiku 4.5", supportedEfforts: nil, defaultEffort: nil),
        ]

        // Claude models with server-sent levels expose options for explicit and Recommended choices.
        let opusOptions = MobileModelChoice.effortOptions(for: "opus", in: claudeModels)
        #expect(opusOptions.levels == ["low", "medium", "high", "xhigh", "max"])
        #expect(opusOptions.defaultLevel == "high")

        let recOptions = MobileModelChoice.effortOptions(for: MobileModelChoice.recommended, in: claudeModels)
        #expect(recOptions.levels == ["low", "medium", "high", "xhigh", "max"])
        #expect(recOptions.defaultLevel == "high")

        // Model without levels (Haiku 4.5) and older server models without levels produce empty levels (no picker).
        let haikuOptions = MobileModelChoice.effortOptions(for: "claude-haiku-4-5-20251001", in: claudeModels)
        #expect(haikuOptions.levels.isEmpty)
        #expect(haikuOptions.defaultLevel == nil)

        let olderServerModels: [Workspace.Template.Model] = [
            .init(id: "opus", label: "Opus", supportedEfforts: nil, defaultEffort: nil),
        ]
        #expect(MobileModelChoice.effortOptions(for: "opus", in: olderServerModels).levels.isEmpty)

        // Switching models keeps supported effort and resets unsupported effort to Default (nil).
        #expect(MobileModelChoice.resolvedEffort("xhigh", for: "sonnet", in: claudeModels) == "xhigh")
        #expect(MobileModelChoice.resolvedEffort("xhigh", for: "claude-opus-4-6", in: claudeModels) == nil)
        #expect(MobileModelChoice.resolvedEffort("max", for: "claude-opus-4-6", in: claudeModels) == "max")
        #expect(MobileModelChoice.resolvedEffort("high", for: "claude-haiku-4-5-20251001", in: claudeModels) == nil)
        #expect(MobileModelChoice.resolvedEffort(nil, for: "opus", in: claudeModels) == nil)

        // Clear "Default" label names default level, and no text mentions Codex in any of the 12 locales.
        #expect(MobileModelChoice.defaultEffortLabel(defaultLevel: "high", locale: "en") == "Default (high)")
        #expect(MobileModelChoice.defaultEffortLabel(defaultLevel: nil, locale: "en") == "Default")
        #expect(MobileModelChoice.effortFooterText(saving: false, defaultLevel: "high", locale: "en") == "Applies to new sessions. Default is high.")
        #expect(MobileModelChoice.effortFooterText(saving: false, defaultLevel: nil, locale: "en") == "Applies to new sessions.")

        for locale in L10n.supportedLocales {
            let defaultWithLevel = MobileModelChoice.defaultEffortLabel(defaultLevel: "high", locale: locale)
            let defaultPlain = MobileModelChoice.defaultEffortLabel(defaultLevel: nil, locale: locale)
            let footerWithDefault = MobileModelChoice.effortFooterText(saving: false, defaultLevel: "high", locale: locale)
            let footerPlain = MobileModelChoice.effortFooterText(saving: false, defaultLevel: nil, locale: locale)
            let unavailable = MobileModelChoice.unavailableEffortLabel("xhigh", locale: locale)
            for text in [defaultWithLevel, defaultPlain, footerWithDefault, footerPlain, unavailable] {
                #expect(!text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, "Empty iOS effort label in \(locale)")
                #expect(!text.lowercased().contains("codex"), "iOS effort label must not mention Codex in \(locale): \(text)")
            }
            #expect(defaultWithLevel.contains("high"), "iOS Default choice must name default level in \(locale): \(defaultWithLevel)")
            #expect(footerWithDefault.contains("high"), "iOS effort footer must name default level in \(locale): \(footerWithDefault)")
        }
    }

    @Test func formatsQuotaFallbackSummaryLine() throws {
        let now = Date(timeIntervalSince1970: 1_700_000_000)
        let untilMs = Int64((now.timeIntervalSince1970 + 3600) * 1000)
        let fallback = BotQuotaFallback(
            to: .init(template: "runtime-beta", model: "model-beta-1"),
            until: untilMs,
            provider: "ProviderX"
        )
        let line = try #require(fallback.summaryLine(templateLabel: "Beta", now: now, timeZone: TimeZone(secondsFromGMT: 0)!))
        #expect(line.contains("On model-beta-1 until ProviderX’s quota resets ("))
    }

    // MARK: - 2. Active Helper Controls (Steer / Follow-Up & Stop)

    @Test func postsHelperSteerFollowUpAndStopRequests() async throws {
        let host = "helper-controls-\(UUID().uuidString.lowercased()).test"
        defer { ModelHelperMissionStubProtocol.unregister(host: host) }

        let api = makeStubAPI(host: host) { req, _ in
            let path = req.url?.path ?? ""
            if path == "/api/agents/helper-a/99001/steer", req.httpMethod == "POST" {
                return (200, Data(#"{"delivered":true,"task_id":42}"#.utf8))
            }
            if path == "/api/agents/helper-a/99001/messages", req.httpMethod == "POST" {
                return (200, Data(#"{"started":true,"task_id":43}"#.utf8))
            }
            if path == "/api/agents/helper-a/99001/end", req.httpMethod == "POST" {
                return (200, Data(#"{}"#.utf8))
            }
            return (404, Data("{}".utf8))
        }

        let session = SessionRef(core: "core-9", address: "helper-a", createdMs: 99001)

        let steerReceipt = try await api.steerHelper(session, text: "Focus on unit tests first")
        #expect(steerReceipt.delivered == true)
        #expect(steerReceipt.taskId == 42)

        let followUpReceipt = try await api.sendHelperFollowUp(session, text: "Now summarize the diff")
        #expect(followUpReceipt.started == true)
        #expect(followUpReceipt.taskId == 43)

        try await api.stopHelper(session)

        let recorded = ModelHelperMissionStubProtocol.requests(for: host)
        #expect(recorded.count == 3)
        #expect(recorded[0].path == "/api/agents/helper-a/99001/steer")
        let steerPayload = try jsonObject(recorded[0].body)
        #expect(steerPayload["text"] as? String == "Focus on unit tests first")
        #expect(steerPayload["expected_core"] as? String == "core-9")
        #expect(steerPayload["reference"] as? String == "current")

        #expect(recorded[1].path == "/api/agents/helper-a/99001/messages")
        let msgPayload = try jsonObject(recorded[1].body)
        #expect(msgPayload["text"] as? String == "Now summarize the diff")
        #expect(msgPayload["expected_core"] as? String == "core-9")

        #expect(recorded[2].path == "/api/agents/helper-a/99001/end")
        #expect(recorded[2].method == "POST")
    }

    // MARK: - 3. Mission Editing & Goal Controls

    @Test func missionFormValidatesObjectiveBudgetAndClearing() {
        var fresh = MobileMissionForm(baseline: nil, isMainBot: false)
        #expect(fresh.wakeMode == "main_directed")
        #expect(fresh.canSave(busy: false) == false)

        fresh.objective = "Keep nightly CI green"
        fresh.dailyBudget = "3.50"
        #expect(fresh.canSave(busy: false) == true)
        #expect(fresh.parsedBudget == .some(3.5))

        fresh.dailyBudget = "not-a-number"
        #expect(fresh.parsedBudget == nil)
        #expect(fresh.canSave(busy: false) == false)

        let active = Mission(
            id: 7,
            bot: "bot-1",
            objective: "Existing direction",
            state: "active",
            intervalSeconds: 3600,
            dailyBudgetUsd: 5.0,
            spentTodayUsd: 1.0,
            cycle: 3,
            nextMs: 0,
            running: false,
            stalls: 0,
            detail: "",
            nextStep: "",
            wakeMode: "self_timer"
        )
        var editing = MobileMissionForm(baseline: active, isMainBot: true)
        #expect(editing.wakeMode == "self_timer")
        #expect(editing.dailyBudget == "5")
        editing.objective = "   "
        #expect(editing.willClearMission == true)
        #expect(editing.canSave(busy: false) == true)
    }

    @Test func postsMissionEditNoteAndGoalControlEndpoints() async throws {
        let host = "mission-goal-\(UUID().uuidString.lowercased()).test"
        defer { ModelHelperMissionStubProtocol.unregister(host: host) }

        let goalJSON = """
        {
          "goal": {
            "id": 19,
            "bot": "bot-42",
            "objective": "Ship mobile parity",
            "state": "waiting",
            "pause": "budget",
            "iteration": 4,
            "step_limit": 20,
            "detail": "Waiting for budget approval",
            "budget_usd": 5.0,
            "per_goal_budget": true,
            "spent_usd": 2.25,
            "plan_approval": "pending",
            "subtasks": [
              {
                "id": 101,
                "goal_id": 19,
                "assignee_name": "Worker",
                "assignee_provider": "runtime-alpha",
                "objective": "Run tests",
                "verification_mode": "auto",
                "mutating": true,
                "review_provider": "",
                "state": "running",
                "report_summary": "",
                "review_notes": ""
              }
            ]
          }
        }
        """

        let missionJSON = """
        {
          "mission": {
            "id": 5,
            "bot": "bot-42",
            "objective": "Ship mobile parity daily",
            "state": "active",
            "interval_seconds": 7200,
            "daily_budget_usd": 8.0,
            "spent_today_usd": 0.0,
            "cycle": 1,
            "next_ms": 0,
            "running": false,
            "stalls": 0,
            "detail": "",
            "next_step": "",
            "wake_mode": "self_timer"
          }
        }
        """

        let api = makeStubAPI(host: host) { req, _ in
            switch (req.httpMethod ?? "GET", req.url?.path ?? "") {
            case ("POST", "/api/bots/bot-42/mission"):
                return (200, Data(missionJSON.utf8))
            case ("POST", "/api/bots/bot-42/mission/note"):
                return (200, Data(#"{"kept":true}"#.utf8))
            case ("GET", "/api/bots/bot-42/goal"):
                return (200, Data(goalJSON.utf8))
            case ("POST", "/api/bots/bot-42/goal"):
                return (201, Data(goalJSON.utf8))
            case ("POST", "/api/bots/bot-42/goal/approve"):
                return (200, Data(goalJSON.utf8))
            case ("POST", "/api/bots/bot-42/goal/resume"):
                return (200, Data(goalJSON.utf8))
            case ("POST", "/api/bots/bot-42/goal/stop"):
                return (200, Data(goalJSON.utf8))
            default:
                return (404, Data("{}".utf8))
            }
        }

        let savedMission = try await api.saveMission(
            bot: "bot-42",
            objective: "Ship mobile parity daily",
            intervalSeconds: 7200,
            dailyBudgetUSD: 8.0,
            noBudget: false,
            wakeMode: "self_timer"
        )
        #expect(savedMission?.objective == "Ship mobile parity daily")
        #expect(savedMission?.dailyBudgetUsd == 8.0)

        try await api.noteMission(bot: "bot-42", text: "Prioritize iOS tests on build-host")

        let loadedGoal = try #require(try await api.goal(bot: "bot-42"))
        #expect(loadedGoal.id == 19)
        #expect(loadedGoal.isActive == true)
        #expect(loadedGoal.isWaiting == true)
        #expect(loadedGoal.needsPlanApproval == true)
        #expect(loadedGoal.stepProgressText == "Step 4 of 20")
        #expect(loadedGoal.budgetProgressText == "$2.25 / $5.00 USD (goal)")
        #expect(loadedGoal.subtasks?.count == 1)

        _ = try await api.startGoal(bot: "bot-42", objective: "Ship mobile parity", stepLimit: 20, budgetUSD: 10.0, perGoalBudget: true)
        _ = try await api.approveGoal(bot: "bot-42")
        _ = try await api.resumeGoal(bot: "bot-42")
        _ = try await api.stopGoal(bot: "bot-42")

        let recorded = ModelHelperMissionStubProtocol.requests(for: host)
        #expect(recorded.count == 7)

        let missionPayload = try jsonObject(recorded[0].body)
        #expect(missionPayload["objective"] as? String == "Ship mobile parity daily")
        #expect(missionPayload["interval_seconds"] as? Int == 7200)
        #expect(missionPayload["daily_budget_usd"] as? Double == 8.0)
        #expect(missionPayload["wake_mode"] as? String == "self_timer")

        let notePayload = try jsonObject(recorded[1].body)
        #expect(notePayload["text"] as? String == "Prioritize iOS tests on build-host")

        let startGoalPayload = try jsonObject(recorded[3].body)
        #expect(startGoalPayload["objective"] as? String == "Ship mobile parity")
        #expect(startGoalPayload["step_limit"] as? Int == 20)
        #expect(startGoalPayload["budget_usd"] as? Double == 10.0)
        #expect(startGoalPayload["per_goal_budget"] as? Bool == true)

        #expect(recorded[4].path == "/api/bots/bot-42/goal/approve")
        #expect(recorded[5].path == "/api/bots/bot-42/goal/resume")
        #expect(recorded[6].path == "/api/bots/bot-42/goal/stop")
    }
}
