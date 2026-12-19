import Foundation

/// The workspace server's HTTP API, as much of it as the phone uses (`HerdrWorkspace/README.md`, "Bots on the
/// server"). Every request carries the access token; the server lets a native client in on an address listed in
/// `SWARMHUB_REMOTE_HOSTS`, such as a `tailscale serve` name.
struct WorkspaceAPI: Sendable {
    let base: URL
    let token: String
    var session: URLSession = .shared
    /// Optional override for SSE streaming (tests inject a URLProtocol-backed session here).
    var sseSession: URLSession? = nil

    enum Failure: LocalizedError, Equatable {
        case badAddress, unauthorized, forbidden, unreachable(String), http(Int, String), notSent(String, Int?), unconfirmed(String, Int?), undecodable

        var errorDescription: String? {
            switch self {
            case .badAddress: "Enter the server address, for example https://workstation.tail1234.ts.net:8444."
            case .unauthorized: "The access token was not accepted. Copy it again from the server."
            case .forbidden: "The server refused this address. Add it to SWARMHUB_REMOTE_HOSTS on the server and restart the workspace."
            case .unreachable(let why): "The server could not be reached. Check that Tailscale is on. (\(why))"
            case .http(_, let reason), .notSent(let reason, _), .unconfirmed(let reason, _): reason
            case .undecodable: "The server answered in a way this app does not understand. Update the app or the server."
            }
        }
    }

    /// `https://host:port` from what the person typed; plain `http` only for a loopback address.
    static func address(_ typed: String) -> URL? {
        var text = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        while text.hasSuffix("/") { text.removeLast() }
        if !text.contains("://") { text = "https://" + text }
        guard let url = URL(string: text), let scheme = url.scheme?.lowercased(), let host = url.host, !host.isEmpty,
              url.path.isEmpty || url.path == "/", url.query == nil else { return nil }
        if scheme == "https" { return url }
        if scheme == "http", ["127.0.0.1", "localhost"].contains(host.lowercased()) { return url }
        return nil
    }

    static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }()

    func request(_ path: String, method: String = "GET", body: Data? = nil, timeout: TimeInterval = 20) -> URLRequest {
        var request = URLRequest(url: URL(string: path, relativeTo: base)!.absoluteURL, timeoutInterval: timeout)
        request.httpMethod = method
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.setValue("ios", forHTTPHeaderField: "X-SwarmHub-App")
        if let body {
            request.httpBody = body
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        return request
    }

    private func response(for request: URLRequest, sendingTask: Bool = false) async throws -> (Data, Int) {
        let (data, response): (Data, URLResponse)
        do { (data, response) = try await session.data(for: request) }
        catch { throw Failure.unreachable(error.localizedDescription) }
        guard let http = response as? HTTPURLResponse else { throw Failure.undecodable }
        switch http.statusCode {
        case 200..<300: return (data, http.statusCode)
        case 401: throw Failure.unauthorized
        case 403: throw Failure.forbidden
        default:
            let refusal = try? JSONDecoder().decode(ErrorBody.self, from: data)
            let reason = refusal?.error
            if let reason, refusal?.outcome == "not_sent" { throw Failure.notSent(reason, refusal?.taskID) }
            if let reason, refusal?.outcome == "unconfirmed" { throw Failure.unconfirmed(reason, refusal?.taskID) }
            // These task routes return StoreError before delivery. A failure to
            // record the outcome after delivery is reported separately as uncertain.
            if sendingTask, http.statusCode == 500, let reason,
               reason == "The workspace could not access its saved history. Check the workspace server." {
                throw Failure.notSent(reason, nil)
            }
            if http.statusCode == 409, let reason,
               refusal?.kind == "not_ready" || reason == "Herdr Core changed. The task was not sent." {
                throw Failure.notSent(reason, nil)
            }
            throw Failure.http(http.statusCode, reason ?? "The server answered with status \(http.statusCode).")
        }
    }

    private func decode<T: Decodable>(_ data: Data, as type: T.Type) throws -> T {
        do { return try Self.decoder.decode(type, from: data.isEmpty ? Data("{}".utf8) : data) }
        catch { throw Failure.undecodable }
    }

    func send<T: Decodable>(_ request: URLRequest, as type: T.Type = T.self) async throws -> T {
        let (data, _) = try await response(for: request)
        return try decode(data, as: type)
    }

    func get<T: Decodable>(_ path: String, as type: T.Type = T.self, timeout: TimeInterval = 20) async throws -> T {
        try await send(request(path, timeout: timeout), as: type)
    }

    func post<T: Decodable>(_ path: String, json: Any, timeout: TimeInterval = 20, as type: T.Type = T.self) async throws -> T {
        let body = try JSONSerialization.data(withJSONObject: json, options: [.fragmentsAllowed])
        return try await send(request(path, method: "POST", body: body, timeout: timeout), as: type)
    }

    func patch<T: Decodable>(_ path: String, json: Any, timeout: TimeInterval = 20, as type: T.Type = T.self) async throws -> T {
        let body = try JSONSerialization.data(withJSONObject: json, options: [.fragmentsAllowed])
        return try await send(request(path, method: "PATCH", body: body, timeout: timeout), as: type)
    }

    private struct ErrorBody: Decodable {
        let error: String
        let kind: String?
        let outcome: String?
        let taskID: Int?
        enum CodingKeys: String, CodingKey { case error, kind, outcome, taskID = "task_id" }
    }
    struct Empty: Decodable {}

    static func segment(_ text: String) -> String {
        text.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))) ?? text
    }

    static func queryValue(_ text: String) -> String {
        text.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed.subtracting(CharacterSet(charactersIn: "&=+#?"))) ?? text
    }

    // MARK: Reading

    /// `codejobs`: with the code jobs on the server's hosts, which the list counts as work like the Mac.
    func workspace(codejobs: Bool = false) async throws -> Workspace { try await get(codejobs ? "/api/workspace?codejobs=true" : "/api/workspace") }
    func bots() async throws -> Directory { try await get("/api/bots") }
    func profiles() async throws -> [Profile] { try await get("/api/profiles") }

    func history(
        _ session: SessionRef,
        before: Int? = nil,
        after: Int64? = nil,
        limit: Int? = nil,
        markup: Bool = false
    ) async throws -> HistoryPage {
        var path = "/api/history/\(Self.segment(session.core))/\(Self.segment(session.address))/\(session.createdMs)"
        var queryItems: [String] = []
        if let before { queryItems.append("before=\(before)") }
        if let after, before == nil { queryItems.append("after=\(after)") }
        if let limit { queryItems.append("limit=\(limit)") }
        if !markup { queryItems.append("markup=0") }
        if !queryItems.isEmpty { path += "?" + queryItems.joined(separator: "&") }
        return try await get(path)
    }

    func draftPreview(_ session: SessionRef) async throws -> DraftPreview {
        try await get("/api/history/\(Self.segment(session.core))/\(Self.segment(session.address))/\(session.createdMs)/draft", timeout: 8)
    }

    func botHistory(bot: String, after: Int64? = nil, limit: Int = 200, compact: Bool = true) async throws -> BotHistory {
        var path = "/api/bots/history?limit=\(limit)"
        if !bot.isEmpty {
            path += "&bot=\(Self.segment(bot))"
            if compact { path += "&compact=1" }
        }
        if let after { path += "&after=\(after)" }
        return try await get(path)
    }

    /// The Mac's sidebar arrangement, or nil from a workspace that keeps none (an older one answers 404).
    func layout() async throws -> PhoneLayout? {
        let (data, response): (Data, URLResponse)
        do { (data, response) = try await session.data(for: request("/api/app/layout")) }
        catch { throw Failure.unreachable(error.localizedDescription) }
        guard let http = response as? HTTPURLResponse else { throw Failure.undecodable }
        if http.statusCode == 404 { return nil }
        guard http.statusCode == 200 else { throw Failure.http(http.statusCode, "The layout could not be read.") }
        return try PhoneLayout.decodeAnswer(data)
    }

    /// The helpers of a bot's running agent, as the Mac's sidebar reads them. A short wait: the list shows none
    /// for that bot this time rather than hold up the refresh.
    func helpers(of agent: Agent) async throws -> HelperList {
        try await get("/api/agents/\(Self.segment(agent.address))/\(agent.createdMs)/helpers", timeout: 8)
    }

    func mission(bot: String) async throws -> MissionPage { try await get("/api/bots/\(Self.segment(bot))/mission?limit=60") }
    /// Which bot holds the server's Browser Box (`GET /api/browser-box/bot`); a server without the route has none.
    func browserBot() async throws -> BrowserHolder { try await get("/api/browser-box/bot") }
    func approvals() async throws -> Approvals { try await get("/api/approvals?pending_only=true") }
    func fleetTodos() async throws -> FleetTodosSnapshot { try await get("/api/fleet/todos") }

    // MARK: Email Drafts

    private struct PendingEmailDraftsEnvelope: Decodable { let drafts: [PendingEmailDraft] }
    private struct DismissEmailDraftAck: Decodable { let dismissed: Bool }

    private static func emailDraftPath(session: SessionRef, message: Int64, suffix: String = "") -> String {
        "/api/history/\(Self.segment(session.core))/\(Self.segment(session.address))/\(session.createdMs)/email-drafts/\(message)\(suffix)"
    }

    func emailDraft(session: SessionRef, message: Int64) async throws -> EmailDraftSuggestion {
        try await get(Self.emailDraftPath(session: session, message: message))
    }

    func sendEmailDraft(
        session: SessionRef,
        message: Int64,
        revision: Int64,
        accountID: String? = nil,
        to: [String]? = nil,
        subject: String? = nil,
        body: String? = nil
    ) async throws -> EmailDraftSuggestion {
        let payload = EmailDraftSendRequest(
            revision: revision,
            accountId: accountID,
            to: to,
            subject: subject,
            body: body
        )
        let encoded = try JSONEncoder().encode(payload)
        return try await send(
            request(Self.emailDraftPath(session: session, message: message, suffix: "/send"), method: "POST", body: encoded, timeout: 60)
        )
    }

    func dismissEmailDraft(
        session: SessionRef,
        message: Int64,
        revision: Int64
    ) async throws -> EmailDraftSuggestion {
        let payload = EmailDraftDismissRequest(revision: revision)
        let encoded = try JSONEncoder().encode(payload)
        let (data, _) = try await response(
            for: request(Self.emailDraftPath(session: session, message: message, suffix: "/dismiss"), method: "POST", body: encoded, timeout: 20)
        )
        if let suggestion = try? Self.decoder.decode(EmailDraftSuggestion.self, from: data) {
            return suggestion
        }
        if let ack = try? Self.decoder.decode(DismissEmailDraftAck.self, from: data), ack.dismissed {
            return EmailDraftSuggestion(state: EmailDraftState.dismissed.rawValue, revision: revision + 1)
        }
        throw Failure.undecodable
    }

    func pendingEmailDrafts(bot: String? = nil) async throws -> [PendingEmailDraft] {
        var path = "/api/email-drafts/pending"
        if let bot = bot?.trimmingCharacters(in: .whitespacesAndNewlines), !bot.isEmpty {
            path += "?bot=\(Self.queryValue(bot))"
        }
        do {
            let envelope: PendingEmailDraftsEnvelope = try await get(path)
            return envelope.drafts
        } catch Failure.http(404, _) {
            return []
        }
    }

    // MARK: Persistent SSE Streaming

    func streamAgentEvents(_ session: SessionRef, after: Int64? = nil) -> AsyncThrowingStream<AgentSSEEvent, Error> {
        SSEClient.streamAgentEvents(api: self, session: session, after: after)
    }

    func streamBotEvents(after: Int64? = nil) -> AsyncThrowingStream<BotSSEEvent, Error> {
        SSEClient.streamBotEvents(api: self, after: after)
    }

    // MARK: Standing Rules & Playbooks

    private struct PlaybooksEnvelope: Decodable { let playbooks: [BotPlaybook] }
    private struct PlaybookEnvelope: Decodable { let playbook: BotPlaybook }

    func listPlaybooks(botID: String) async throws -> [BotPlaybook] {
        let envelope: PlaybooksEnvelope = try await get("/api/bots/\(Self.segment(botID))/playbooks")
        return envelope.playbooks
    }

    func upsertPlaybook(botID: String, draft: BotPlaybookDraft) async throws -> BotPlaybook {
        let body = try JSONEncoder().encode(draft)
        let envelope: PlaybookEnvelope = try await send(
            request("/api/bots/\(Self.segment(botID))/playbooks", method: "POST", body: body)
        )
        return envelope.playbook
    }

    func setPlaybookEnabled(botID: String, slug: String, enabled: Bool, isFleet: Bool = false) async throws -> BotPlaybook {
        let payload: [String: Any] = ["enabled": enabled, "fleet": isFleet]
        let body = try JSONSerialization.data(withJSONObject: payload)
        let envelope: PlaybookEnvelope = try await send(
            request("/api/bots/\(Self.segment(botID))/playbooks/\(Self.segment(slug))", method: "PATCH", body: body)
        )
        return envelope.playbook
    }

    // MARK: Acting

    func markRead(bot: String, through: Int) async throws {
        let _: Empty = try await post("/api/bots/\(Self.segment(bot))/read", json: ["through": through])
    }

    func decide(approval id: String, _ decision: String) async throws {
        let _: Empty = try await post("/api/approvals/\(Self.segment(id))", json: decision)
    }

    func multipartRequest(_ path: String, messageJSON: Data, files: [TaskAttachment], timeout: TimeInterval = 180) -> URLRequest {
        let boundary = UUID().uuidString
        var body = Data("--\(boundary)\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\n".utf8)
        body.append(messageJSON)
        for file in files {
            let mime = file.mime.range(of: #"^[A-Za-z0-9.+-]+/[A-Za-z0-9.+-]+$"#, options: .regularExpression) != nil
                ? file.mime : "application/octet-stream"
            body.append(Data("\r\n--\(boundary)\r\nContent-Disposition: form-data; name=\"file\"; filename=\"\(file.uploadName)\"\r\nContent-Type: \(mime)\r\n\r\n".utf8))
            body.append(file.data)
        }
        body.append(Data("\r\n--\(boundary)--\r\n".utf8))
        var upload = request(path, method: "POST", body: body, timeout: timeout)
        upload.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        return upload
    }

    func enqueue(_ bot: Bot, id: String, text: String, files: [TaskAttachment]) async throws -> MessageReceipt {
        var payload = ["text": text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? TaskAttachment.emptyTextFallback : text,
                       "client_message_id": id]
        if !bot.template.isEmpty { payload["requested_template"] = bot.template }
        if !bot.model.isEmpty { payload["requested_model"] = bot.model }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let path = "/api/bots/\(Self.segment(bot.id))/messages"
        let req = files.isEmpty ? request(path, method: "POST", body: body, timeout: 60)
            : multipartRequest(path + "/with-files", messageJSON: body, files: files)
        let (data, _) = try await response(for: req, sendingTask: true)
        return try decode(data, as: MessageReceipt.self)
    }

    func steer(
        _ agent: Agent,
        core: String,
        text: String,
        files: [TaskAttachment] = [],
        clientID: String? = nil,
        expectedHumanTask: Int? = nil
    ) async throws -> SteerReceipt {
        let effectiveText = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && !files.isEmpty
            ? TaskAttachment.emptyTextFallback
            : text
        var payload: [String: Any] = [
            "text": effectiveText,
            "expected_core": core,
            "reference": "current",
        ]
        if let clientID {
            payload["client_message_id"] = clientID
        }
        if let expected = expectedHumanTask ?? agent.activeHumanTask {
            payload["expected_human_task"] = expected
        }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let path = "/api/agents/\(Self.segment(agent.address))/\(agent.createdMs)/steer"
        let req: URLRequest
        if files.isEmpty {
            req = request(path, method: "POST", body: body, timeout: 60)
        } else {
            try TaskAttachment.validate(files)
            req = multipartRequest(path + "/with-files", messageJSON: body, files: files, timeout: 180)
        }
        let (data, _) = try await response(for: req, sendingTask: true)
        return try decode(data, as: SteerReceipt.self)
    }

    func message(_ agent: Agent, core: String, text: String, files: [TaskAttachment] = []) async throws -> MessageReceipt {
        let effectiveText = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && !files.isEmpty
            ? TaskAttachment.emptyTextFallback
            : text
        let body = try JSONSerialization.data(withJSONObject: ["text": effectiveText, "expected_core": core])
        let basePath = "/api/agents/\(Self.segment(agent.address))/\(agent.createdMs)/messages"
        let req: URLRequest
        if files.isEmpty {
            req = request(basePath, method: "POST", body: body, timeout: 180)
        } else {
            try TaskAttachment.validate(files)
            req = multipartRequest(basePath + "/with-files", messageJSON: body, files: files, timeout: 180)
        }
        // Held sends can wait 75 seconds on the server before typing begins.
        let (data, status) = try await response(for: req, sendingTask: true)
        if status == 202 {
            var receipt = (try? decode(data, as: MessageReceipt.self)) ?? MessageReceipt()
            receipt.queued = true
            return receipt
        }
        return try decode(data, as: MessageReceipt.self)
    }

    /// Starts an agent; `body` is the JSON of `MobileStore.launchBody`.
    func launch(_ body: Data, files: [TaskAttachment] = []) async throws -> Launched {
        let req: URLRequest
        if files.isEmpty {
            req = request("/api/agents", method: "POST", body: body, timeout: 180)
        } else {
            try TaskAttachment.validate(files)
            req = multipartRequest("/api/agents/with-files", messageJSON: body, files: files, timeout: 180)
        }
        let (data, _) = try await response(for: req, sendingTask: true)
        return try decode(data, as: Launched.self)
    }

    func changeMission(bot: String, _ action: String) async throws {
        let _: Empty = try await post("/api/bots/\(Self.segment(bot))/mission/\(action)", json: [String: String]())
    }

    /// Transitions a tracked bot todo (`PATCH /api/bots/{id}/todos/{todo_id}`).
    func updateTodo(
        botID: String,
        todoID: Int,
        status: String,
        detail: String? = nil,
        eta: String? = nil,
        force: Bool? = nil
    ) async throws -> BotTodoEnvelope {
        var body: [String: Any] = ["status": status]
        if let force { body["force"] = force }
        if let detail = detail?.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty {
            body["detail"] = detail
        }
        if let eta = eta?.trimmingCharacters(in: .whitespacesAndNewlines), !eta.isEmpty {
            body["eta"] = eta
        }
        return try await patch("/api/bots/\(Self.segment(botID))/todos/\(todoID)", json: body)
    }

    enum InterruptOutcome: String, Sendable, Equatable {
        case stopped
        case stillWorking
        case unconfirmed
    }

    func interrupt(_ agent: Agent) async throws -> InterruptOutcome {
        struct Outcome: Decodable { let outcome: String? }
        let result: Outcome = try await post(
            "/api/agents/\(Self.segment(agent.address))/\(agent.createdMs)/interrupt",
            json: [String: String]()
        )
        switch result.outcome {
        case "stopped", "exited": return .stopped
        case "still_working": return .stillWorking
        default: return .unconfirmed
        }
    }
}

// MARK: - What the server sends

struct Workspace: Decodable, Sendable, Equatable {
    struct Bridge: Decodable, Sendable, Equatable { let version: String }
    struct Template: Decodable, Sendable, Equatable {
        let name: String
        var error: String? = nil
        var modelAgent: String? = nil
        var models: [Model]? = nil
        struct Model: Decodable, Sendable, Equatable { let id: String }
    }
    let core: String
    var bridge: Bridge? = nil
    var agents: [Agent] = []
    var templates: [Template] = []
    var attachments: Bool? = nil
    var botMissions: Bool? = nil
    var botMessageQueue: Bool? = nil
    var codexTurnSteer: Bool? = nil
    var terminalTurnSteer: Bool? = nil
    var currentTurnSteer: Bool? = nil
    /// Code jobs on the server's hosts (`?codejobs=true`), as the Mac reads them for a bot's working state.
    var codejobActivity: CodejobActivity? = nil

    var codejobs: [CodejobActivity.Job] { codejobActivity?.hosts?.flatMap(\.jobs) ?? [] }

    struct CodejobActivity: Decodable, Sendable, Equatable {
        struct Host: Decodable, Sendable, Equatable { let host: String; var jobs: [Job] = [] }
        struct Job: Decodable, Sendable, Equatable {
            let owner: String
            let job: String
            let state: String
            var provider: String? = nil
            /// The Mac's `CodejobActivity.Job.isWorking`.
            var isWorking: Bool { state == "working" && provider != nil }
        }
        /// A feed this app can't read is no feed: the agents are still read.
        let hosts: [Host]?
        init(from decoder: Decoder) throws { hosts = try? decoder.singleValueContainer().decode([Host].self) }
    }
}

struct Agent: Decodable, Sendable, Equatable {
    struct Status: Decodable, Sendable, Equatable { let state: String }
    let address: String
    let name: String
    let state: String
    let createdMs: Int64
    var status: Status? = nil
    /// False while its program is not ready for a task yet.
    var ready: Bool? = nil
    var parent: Parent? = nil
    var activeHumanTask: Int? = nil
    var opencodeApi: Bool? = nil
    struct Parent: Decodable, Sendable, Equatable {}

    /// Live, non-OpenCode agent currently executing a turn (human, routine, outbox, or mission)
    /// that can receive a mid-turn `/steer`.
    var isSteerableWorking: Bool {
        state == "live"
            && opencodeApi != true
            && (status?.state == "working" || status?.state == "running")
    }
}

struct Bot: Decodable, Sendable, Identifiable, Equatable {
    let id: String
    let name: String
    let agentName: String
    let main: Bool
    let template: String
    let model: String
    let instructions: String
    var projects: [Int] = []
    var unread: Int = 0
    var readThrough: Int = 0
    /// The newest line of the bot's conversation, from a workspace that sends it.
    var last: Last? = nil
    /// The bot's newest non-helper session, from a workspace that sends it.
    var latestSession: SessionRef? = nil

    enum CodingKeys: String, CodingKey {
        case id, name, agentName, main, template, model, instructions, projects, unread, readThrough, last, latestSession
    }

    init(
        id: String,
        name: String,
        agentName: String,
        main: Bool,
        template: String,
        model: String,
        instructions: String,
        projects: [Int] = [],
        unread: Int = 0,
        readThrough: Int = 0,
        last: Last? = nil,
        latestSession: SessionRef? = nil
    ) {
        self.id = id
        self.name = name
        self.agentName = agentName
        self.main = main
        self.template = template
        self.model = model
        self.instructions = instructions
        self.projects = projects
        self.unread = unread
        self.readThrough = readThrough
        self.last = last
        self.latestSession = latestSession
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        agentName = try c.decode(String.self, forKey: .agentName)
        main = try c.decode(Bool.self, forKey: .main)
        template = try c.decode(String.self, forKey: .template)
        model = try c.decode(String.self, forKey: .model)
        instructions = try c.decode(String.self, forKey: .instructions)
        projects = try c.decodeIfPresent([Int].self, forKey: .projects) ?? []
        unread = try c.decodeIfPresent(Int.self, forKey: .unread) ?? 0
        readThrough = try c.decodeIfPresent(Int.self, forKey: .readThrough) ?? 0
        last = try c.decodeIfPresent(Last.self, forKey: .last)
        latestSession = try c.decodeIfPresent(SessionRef.self, forKey: .latestSession)
    }

    struct Last: Decodable, Sendable, Equatable {
        let kind: String
        var state: String = ""
        let text: String
        let atMs: Int64
    }
}

/// The one bot per server that holds the Browser Box (nil: no main bot).
struct BrowserHolder: Decodable, Sendable, Equatable {
    let bot: String?
}

struct Directory: Decodable, Sendable, Equatable {
    let bots: [Bot]
    let main: String?
}

struct SessionRef: Codable, Sendable, Hashable {
    let core: String
    let address: String
    let createdMs: Int64
}

/// A saved agent identity on the server; a bot's is the one whose `runtime_name` is the bot's agent name.
struct Profile: Decodable, Sendable {
    let id: Int
    var runtimeName: String? = nil
    var sessions: [SessionRef] = []
}

struct HistoryTaskFile: Codable, Sendable, Equatable, Identifiable {
    let id: Int
    let name: String
    let bytes: Int
}

struct HistoryPage: Codable, Sendable, Equatable {
    struct Item: Codable, Sendable, Equatable, Identifiable {
        let id: Int
        let kind: String
        let state: String
        let text: String
        let atMs: Int64
        var detail: String? = nil
        var replyToId: Int? = nil
        var replyToExcerpt: String? = nil
        var replyToIds: [Int]? = nil
        var answerId: Int? = nil
        var files: [HistoryTaskFile]? = nil
        var emailDraft: String? = nil
    }
    let items: [Item]
    let before: Int?
    var more: Bool? = nil
}

struct BotHistory: Decodable, Sendable {
    struct Party: Codable, Sendable, Equatable {
        var id: String? = nil
        let name: String
    }

    struct Exchange: Codable, Sendable, Equatable, Identifiable {
        let id: Int
        let from: Party
        let to: Party
        let kind: String
        var state: String = ""
        var text: String = ""
        var about: Int? = nil
        var wakes: Bool? = nil

        enum CodingKeys: String, CodingKey {
            case id, from, to, kind, state, text, about, wakes
        }

        init(
            id: Int,
            from: Party,
            to: Party,
            kind: String,
            state: String = "",
            text: String = "",
            about: Int? = nil,
            wakes: Bool? = nil
        ) {
            self.id = id
            self.from = from
            self.to = to
            self.kind = kind
            self.state = state
            self.text = text
            self.about = about
            self.wakes = wakes
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(Int.self, forKey: .id)
            from = try c.decode(Party.self, forKey: .from)
            to = try c.decode(Party.self, forKey: .to)
            kind = try c.decode(String.self, forKey: .kind)
            state = try c.decodeIfPresent(String.self, forKey: .state) ?? ""
            text = try c.decodeIfPresent(String.self, forKey: .text) ?? ""
            about = try c.decodeIfPresent(Int.self, forKey: .about)
            wakes = try c.decodeIfPresent(Bool.self, forKey: .wakes)
        }

        /// Whether this inter-bot message wakes the receiving bot vs is passive/informational.
        /// Mirrors macOS `HerdrClient.TeamPage.Exchange.resolvedWakes`.
        func resolvedWakes(notify: Bool = false) -> Bool {
            if let wakes { return wakes }
            return Self.inferredWakes(kind: kind, notify: notify)
        }

        static func inferredWakes(kind: String, notify: Bool = false) -> Bool {
            switch kind.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
            case "ask", "handoff", "hand-off", "reply", "decline": true
            case "tell": notify
            case "accept": false
            default: false
            }
        }
    }

    struct Entry: Codable, Sendable, Equatable, Identifiable {
        let id: Int
        var bot: String? = nil
        let kind: String
        let text: String
        let atMs: Int64
        let unread: Bool
        var notify: Bool = false
        var code: String? = nil
        var journal: Int? = nil
        var direction: String? = nil
        var message: Exchange? = nil

        enum CodingKeys: String, CodingKey {
            case id, bot, kind, text, atMs, unread, notify, code, journal, direction, message
        }

        init(
            id: Int,
            bot: String? = nil,
            kind: String,
            text: String,
            atMs: Int64,
            unread: Bool,
            code: String? = nil,
            journal: Int? = nil,
            notify: Bool = false,
            direction: String? = nil,
            message: Exchange? = nil
        ) {
            self.id = id
            self.bot = bot
            self.kind = kind
            self.text = text
            self.atMs = atMs
            self.unread = unread
            self.notify = notify
            self.code = code
            self.journal = journal
            self.direction = direction
            self.message = message
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(Int.self, forKey: .id)
            bot = try c.decodeIfPresent(String.self, forKey: .bot)
            kind = try c.decode(String.self, forKey: .kind)
            text = try c.decode(String.self, forKey: .text)
            atMs = try c.decode(Int64.self, forKey: .atMs)
            unread = try c.decodeIfPresent(Bool.self, forKey: .unread) ?? false
            notify = try c.decodeIfPresent(Bool.self, forKey: .notify) ?? false
            code = try c.decodeIfPresent(String.self, forKey: .code)
            journal = try c.decodeIfPresent(Int.self, forKey: .journal)
            direction = try c.decodeIfPresent(String.self, forKey: .direction)
            message = try c.decodeIfPresent(Exchange.self, forKey: .message)
        }
    }
    struct Card: Decodable, Sendable, Equatable {
        let id: Int
        let bot: String
        let journal: Int
        let card: Int
        let state: String
        let reason: String
        var note: String? = nil
        let askedMs: Int64
        var question: String? = nil
        var options: [String]? = nil
        var kind: String? = nil
    }
    let items: [Entry]
    let more: Bool
    var missions: [Mission]? = nil
    var cards: [Card]? = nil
}

struct Mission: Decodable, Sendable, Equatable, Identifiable {
    struct Metric: Decodable, Sendable, Equatable, Identifiable {
        let name: String
        let unit: String
        let first: Double
        let latest: Double
        var weekAgo: Double? = nil
        var id: String { name }
    }
    let id: Int
    let bot: String
    let objective: String
    let state: String
    var pause: String? = nil
    let intervalSeconds: Int
    let cycle: Int
    let nextMs: Int64
    let running: Bool
    let stalls: Int
    let detail: String
    let nextStep: String
    var metrics: [Metric]? = nil
    /// `main_directed` (woken by main bot) or `self_timer` (standalone periodic heartbeat).
    var wakeMode: String? = nil
    var lastValue: String? = nil
    /// Last cycle value reported for auto-backoff: `productive`, `blocked` or `no_op`.
    var lastCycleValue: String? = nil
    var consecutiveLowValue: Int? = nil
    var backoffUntilMs: Int64? = nil

    var effectiveWakeMode: String { wakeMode ?? "self_timer" }
    var isMainDirected: Bool { effectiveWakeMode == "main_directed" }
    func isBackedOff(now: Date) -> Bool {
        guard let backoffUntilMs else { return false }
        return Double(backoffUntilMs) / 1000 > now.timeIntervalSince1970
    }
}

struct MissionPage: Decodable, Sendable {
    struct Entry: Decodable, Sendable, Equatable, Identifiable {
        let id: Int
        let cycle: Int
        let kind: String
        let text: String
        let atMs: Int64
    }
    let mission: Mission?
    var journal: [Entry]? = nil
}

struct Approvals: Decodable, Sendable {
    struct Pending: Decodable, Sendable, Equatable, Identifiable {
        /// The server sends a number; it is kept as text for the decision path.
        let id: String
        let agent: String
        let tool: String
        var provider: String? = nil
        var cwd: String? = nil
        var arguments: String? = nil
        var expiresMs: Int64? = nil

        enum CodingKeys: String, CodingKey { case id, agent, tool, provider, cwd, arguments, expiresMs }

        init(id: String, agent: String, tool: String, provider: String? = nil, cwd: String? = nil, arguments: String? = nil, expiresMs: Int64? = nil) {
            self.id = id; self.agent = agent; self.tool = tool; self.provider = provider; self.cwd = cwd; self.arguments = arguments; self.expiresMs = expiresMs
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            if let number = try? c.decode(Int64.self, forKey: .id) { id = String(number) } else { id = try c.decode(String.self, forKey: .id) }
            agent = try c.decode(String.self, forKey: .agent)
            tool = try c.decode(String.self, forKey: .tool)
            provider = try c.decodeIfPresent(String.self, forKey: .provider)
            cwd = try c.decodeIfPresent(String.self, forKey: .cwd)
            arguments = try c.decodeIfPresent(String.self, forKey: .arguments)
            expiresMs = try c.decodeIfPresent(Int64.self, forKey: .expiresMs)
        }
    }
    let pending: [Pending]
}

struct SteerReceipt: Decodable, Sendable, Equatable {
    var delivered: Bool? = nil
    var queued: Bool? = nil
    var taskId: Int? = nil

    var delivery: MessageDelivery {
        if delivered == true { return .accepted }
        if queued == true {
            return taskId == nil
                ? .uncertain("The server queued this message without a tracking ID.")
                : .queued
        }
        return .uncertain("The server did not confirm delivery of this follow-up.")
    }
}

struct MessageReceipt: Decodable, Sendable {
    var taskId: Int?
    var queued: Bool?
    var started: Bool?
    var status: String?

    var delivery: MessageDelivery {
        if queued == true {
            return taskId == nil ? .uncertain("The server queued this message without a tracking ID.") : .queued
        }
        if started == false { return .uncertain("The server did not observe the turn starting.") }
        if started == true || status != nil || taskId != nil { return .accepted }
        return .uncertain("The server returned no delivery confirmation.")
    }
}

struct Launched: Decodable, Sendable {
    var core: String?
    var taskId: Int?
    var openCodeFirstTask: String?
    var delivery: MessageDelivery {
        switch openCodeFirstTask {
        case "uncertain": return .uncertain("The bot did not confirm its first message.")
        case "not_sent": return .failed(firstMessage?.reason ?? "The bot did not accept its first message.")
        case "submitted": return .accepted
        default:
            switch firstMessage?.sent {
            case true: return .accepted
            case false: return .failed(firstMessage?.reason ?? "The bot did not accept its first message.")
            default: return .uncertain("The bot started without confirming its first message.")
            }
        }
    }

    struct FirstMessage: Decodable, Sendable { let sent: Bool; var reason: String? = nil }
    let address: String
    let createdMs: Int64
    var firstMessage: FirstMessage? = nil
}

struct BotPlaybookTriggers: Codable, Sendable, Equatable {
    var keywords: [String] = []
    var regex: [String] = []
    var errorCodes: [String] = []
    var always: Bool = false

    init(keywords: [String] = [], regex: [String] = [], errorCodes: [String] = [], always: Bool = false) {
        self.keywords = keywords
        self.regex = regex
        self.errorCodes = errorCodes
        self.always = always
    }

    /// Note: decoded with `WorkspaceAPI.decoder` (`.convertFromSnakeCase`), so CodingKeys use camelCase on decode
    /// while `encode(to:)` writes exact snake_case keys expected by HerdrWorkspace.
    private enum DecodeKeys: String, CodingKey {
        case keywords, regex, errorCodes, always
    }

    private enum EncodeKeys: String, CodingKey {
        case keywords, regex, always
        case errorCodes = "error_codes"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: DecodeKeys.self)
        keywords = try c.decodeIfPresent([String].self, forKey: .keywords) ?? []
        regex = try c.decodeIfPresent([String].self, forKey: .regex) ?? []
        errorCodes = try c.decodeIfPresent([String].self, forKey: .errorCodes) ?? []
        always = try c.decodeIfPresent(Bool.self, forKey: .always) ?? false
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: EncodeKeys.self)
        try c.encode(keywords, forKey: .keywords)
        try c.encode(regex, forKey: .regex)
        try c.encode(errorCodes, forKey: .errorCodes)
        try c.encode(always, forKey: .always)
    }

    static func parseKeywords(_ text: String) -> [String] {
        text.components(separatedBy: CharacterSet.newlines.union(CharacterSet(charactersIn: ",")))
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }

    static func parseLines(_ text: String) -> [String] {
        text.components(separatedBy: .newlines)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }
}

struct BotPlaybook: Decodable, Sendable, Equatable, Identifiable {
    let slug: String
    let title: String
    let triggers: BotPlaybookTriggers
    let priority: Int
    let bodyMd: String
    let verifiedAtMs: Int64
    let staleAfterD: Int
    let stale: Bool
    let enabled: Bool
    let version: Int
    let botId: String
    let isFleet: Bool

    var id: String { "\(isFleet ? "fleet" : botId):\(slug)" }
    var isStandingRule: Bool { triggers.always }
    var bodyByteCount: Int { bodyMd.utf8.count }

    var triggerSummary: String {
        if triggers.always { return "Always included" }
        let terms = triggers.keywords + triggers.errorCodes + triggers.regex.map { "/\($0)/" }
        return terms.isEmpty ? "No triggers" : terms.joined(separator: ", ")
    }

    var statusLabel: String {
        if !enabled { return "Disabled" }
        if triggers.always { return "Always on" }
        if verifiedAtMs == 0 { return "Unverified" }
        return stale ? "Stale" : "Verified"
    }

    private enum CodingKeys: String, CodingKey {
        case slug, title, triggers, priority, bodyMd, verifiedAtMs, staleAfterD, stale, enabled, version, botId, isFleet
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        slug = try c.decode(String.self, forKey: .slug)
        title = try c.decode(String.self, forKey: .title)
        triggers = try c.decodeIfPresent(BotPlaybookTriggers.self, forKey: .triggers) ?? .init()
        priority = try c.decodeIfPresent(Int.self, forKey: .priority) ?? 50
        bodyMd = try c.decode(String.self, forKey: .bodyMd)
        verifiedAtMs = try c.decodeIfPresent(Int64.self, forKey: .verifiedAtMs) ?? 0
        staleAfterD = try c.decodeIfPresent(Int.self, forKey: .staleAfterD) ?? 14
        stale = try c.decodeIfPresent(Bool.self, forKey: .stale) ?? false
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        version = try c.decodeIfPresent(Int.self, forKey: .version) ?? 1
        botId = try c.decode(String.self, forKey: .botId)
        isFleet = try c.decodeIfPresent(Bool.self, forKey: .isFleet) ?? false
    }
}

struct BotPlaybookDraft: Encodable, Sendable, Equatable {
    var slug = ""
    var title = ""
    var triggers = BotPlaybookTriggers()
    var priority = 50
    var bodyMd = ""
    var staleAfterD = 14
    var fleet = false

    private enum CodingKeys: String, CodingKey {
        case slug, title, triggers, priority, fleet
        case bodyMd = "body_md"
        case staleAfterD = "stale_after_d"
    }

    static let standingRuleBudgetBytes = 3072
    static let standingRuleMaxCount = 3

    static func slugify(_ title: String) -> String {
        let locale = Locale(identifier: "en_US_POSIX")
        let latin = title.applyingTransform(StringTransform("Latin-ASCII"), reverse: false) ?? title
        let folded = latin.folding(options: [.diacriticInsensitive, .widthInsensitive], locale: locale)
            .lowercased(with: locale)
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789")
        let slug = folded.components(separatedBy: allowed.inverted)
            .filter { !$0.isEmpty }
            .joined(separator: "-")
        return String(slug.prefix(64)).trimmingCharacters(in: CharacterSet(charactersIn: "-"))
    }
}

// MARK: - Email Draft Cards

enum EmailDraftState: String, Codable, Sendable, Equatable, CaseIterable {
    case suggested
    case reviewed
    case sending
    case sent
    case uncertain
    case dismissed

    static func parse(_ raw: String) -> EmailDraftState? {
        EmailDraftState(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())
    }

    static func displayLabel(for raw: String) -> String {
        if let parsed = parse(raw) {
            return parsed.badgeLabel
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            return "Unknown"
        }
        return trimmed.replacingOccurrences(of: "_", with: " ").capitalized
    }

    var badgeLabel: String {
        switch self {
        case .suggested, .reviewed: "Suggested"
        case .sending: "Sending…"
        case .sent: "Sent"
        case .uncertain: "Check Gmail Sent"
        case .dismissed: "Dismissed"
        }
    }

    var isActionable: Bool {
        self == .suggested || self == .reviewed
    }
}

enum EmailDraftActionKind: Sendable, Equatable {
    case sending
    case dismissing
}

struct EmailDraftAccount: Codable, Sendable, Equatable, Identifiable, Hashable {
    let id: String
    let email: String
    let label: String

    var displayName: String {
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedLabel.isEmpty || trimmedLabel.caseInsensitiveCompare(email) == .orderedSame {
            return email
        }
        return "\(trimmedLabel) (\(email))"
    }
}

struct EmailDraftPayload: Codable, Sendable, Equatable {
    let to: String
    let subject: String
    let body: String

    /// Splits comma-, semicolon-, or newline-separated addresses into trimmed recipients.
    static func parseRecipients(_ text: String) -> [String] {
        text
            .components(separatedBy: CharacterSet(charactersIn: ",;\n\r"))
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }
}

struct EmailDraftStagedVersion: Decodable, Sendable, Equatable {
    var version: Int64? = nil
    var state: String? = nil

    static let unknownPlaceholder = EmailDraftStagedVersion(version: nil, state: nil)

    private enum CodingKeys: String, CodingKey {
        case version, state
    }

    init(version: Int64? = nil, state: String? = nil) {
        self.version = version
        self.state = state
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        version = try? c.decodeIfPresent(Int64.self, forKey: .version)
        state = try? c.decodeIfPresent(String.self, forKey: .state)
    }
}

struct EmailDraftSuggestion: Decodable, Sendable, Equatable {
    let state: String
    let revision: Int64
    var draft: EmailDraftPayload? = nil
    var canStage: Bool? = nil
    var staged: EmailDraftStagedVersion? = nil
    var comms: Bool? = nil
    var verifiedFrom: String? = nil
    var sentAccount: String? = nil
    var sentAtMs: Int64? = nil
    var sentMessageId: String? = nil
    var gmailAccounts: [EmailDraftAccount] = []

    var hasStaged: Bool {
        staged != nil
    }

    var draftState: EmailDraftState? {
        EmailDraftState.parse(state)
    }

    var isActionable: Bool {
        (draftState?.isActionable ?? false) && !hasStaged
    }

    var badgeLabel: String {
        EmailDraftState.displayLabel(for: state)
    }

    func withState(_ nextState: String) -> EmailDraftSuggestion {
        EmailDraftSuggestion(
            state: nextState,
            revision: revision,
            draft: draft,
            canStage: canStage,
            staged: staged,
            comms: comms,
            verifiedFrom: verifiedFrom,
            sentAccount: sentAccount,
            sentAtMs: sentAtMs,
            sentMessageId: sentMessageId,
            gmailAccounts: gmailAccounts
        )
    }

    private enum CodingKeys: String, CodingKey {
        case state, revision, draft, canStage, staged, comms, verifiedFrom, sentAccount, sentAtMs, sentMessageId, gmailAccounts
    }

    init(
        state: String,
        revision: Int64,
        draft: EmailDraftPayload? = nil,
        canStage: Bool? = nil,
        staged: EmailDraftStagedVersion? = nil,
        comms: Bool? = nil,
        verifiedFrom: String? = nil,
        sentAccount: String? = nil,
        sentAtMs: Int64? = nil,
        sentMessageId: String? = nil,
        gmailAccounts: [EmailDraftAccount] = []
    ) {
        self.state = state
        self.revision = revision
        self.draft = draft
        self.canStage = canStage
        self.staged = staged
        self.comms = comms
        self.verifiedFrom = verifiedFrom
        self.sentAccount = sentAccount
        self.sentAtMs = sentAtMs
        self.sentMessageId = sentMessageId
        self.gmailAccounts = gmailAccounts
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        state = try c.decode(String.self, forKey: .state)
        revision = try c.decode(Int64.self, forKey: .revision)
        draft = try c.decodeIfPresent(EmailDraftPayload.self, forKey: .draft)
        canStage = try c.decodeIfPresent(Bool.self, forKey: .canStage)
        if c.contains(.staged), (try? c.decodeNil(forKey: .staged)) != true {
            staged = (try? c.decode(EmailDraftStagedVersion.self, forKey: .staged)) ?? .unknownPlaceholder
        } else {
            staged = nil
        }
        comms = try c.decodeIfPresent(Bool.self, forKey: .comms)
        verifiedFrom = try c.decodeIfPresent(String.self, forKey: .verifiedFrom)
        sentAccount = try c.decodeIfPresent(String.self, forKey: .sentAccount)
        sentAtMs = try c.decodeIfPresent(Int64.self, forKey: .sentAtMs)
        sentMessageId = try c.decodeIfPresent(String.self, forKey: .sentMessageId)
        gmailAccounts = try c.decodeIfPresent([EmailDraftAccount].self, forKey: .gmailAccounts) ?? []
    }
}

struct PendingEmailDraft: Decodable, Sendable, Equatable, Identifiable {
    let message: Int64
    let botId: String
    let botName: String
    let session: SessionRef
    let state: String
    let revision: Int64
    let createdMs: Int64
    let to: [String]
    let subject: String
    let bodyPreview: String
    let body: String
    var gmailAccounts: [EmailDraftAccount] = []

    var id: String {
        "\(session.core):\(session.address):\(session.createdMs):\(message)"
    }

    var draftState: EmailDraftState? {
        EmailDraftState.parse(state)
    }

    var toDisplay: String {
        to.joined(separator: ", ")
    }

    func updating(from suggestion: EmailDraftSuggestion) -> PendingEmailDraft {
        let nextTo = suggestion.draft.map { EmailDraftPayload.parseRecipients($0.to) } ?? to
        let nextSubject = suggestion.draft?.subject ?? subject
        let nextBody = suggestion.draft?.body ?? body
        let nextAccounts = suggestion.gmailAccounts.isEmpty ? gmailAccounts : suggestion.gmailAccounts
        return PendingEmailDraft(
            message: message,
            botId: botId,
            botName: botName,
            session: session,
            state: suggestion.state,
            revision: suggestion.revision,
            createdMs: createdMs,
            to: nextTo,
            subject: nextSubject,
            bodyPreview: bodyPreview,
            body: nextBody,
            gmailAccounts: nextAccounts
        )
    }

    func withState(_ nextState: String) -> PendingEmailDraft {
        PendingEmailDraft(
            message: message,
            botId: botId,
            botName: botName,
            session: session,
            state: nextState,
            revision: revision,
            createdMs: createdMs,
            to: to,
            subject: subject,
            bodyPreview: bodyPreview,
            body: body,
            gmailAccounts: gmailAccounts
        )
    }

    private enum CodingKeys: String, CodingKey {
        case message, botId, botName, session, state, revision, createdMs, to, subject, bodyPreview, body, gmailAccounts
    }

    init(
        message: Int64,
        botId: String,
        botName: String,
        session: SessionRef,
        state: String,
        revision: Int64,
        createdMs: Int64,
        to: [String],
        subject: String,
        bodyPreview: String,
        body: String,
        gmailAccounts: [EmailDraftAccount] = []
    ) {
        self.message = message
        self.botId = botId
        self.botName = botName
        self.session = session
        self.state = state
        self.revision = revision
        self.createdMs = createdMs
        self.to = to
        self.subject = subject
        self.bodyPreview = bodyPreview
        self.body = body
        self.gmailAccounts = gmailAccounts
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        message = try c.decode(Int64.self, forKey: .message)
        botId = try c.decode(String.self, forKey: .botId)
        botName = try c.decode(String.self, forKey: .botName)
        session = try c.decode(SessionRef.self, forKey: .session)
        state = try c.decode(String.self, forKey: .state)
        revision = try c.decode(Int64.self, forKey: .revision)
        createdMs = try c.decode(Int64.self, forKey: .createdMs)
        to = try c.decodeIfPresent([String].self, forKey: .to) ?? []
        subject = try c.decodeIfPresent(String.self, forKey: .subject) ?? ""
        bodyPreview = try c.decodeIfPresent(String.self, forKey: .bodyPreview) ?? ""
        body = try c.decodeIfPresent(String.self, forKey: .body) ?? ""
        gmailAccounts = try c.decodeIfPresent([EmailDraftAccount].self, forKey: .gmailAccounts) ?? []
    }
}

struct EmailDraftSendRequest: Encodable, Sendable, Equatable {
    let revision: Int64
    var accountId: String? = nil
    var to: [String]? = nil
    var subject: String? = nil
    var body: String? = nil

    private enum CodingKeys: String, CodingKey {
        case revision
        case accountId = "account_id"
        case to
        case subject
        case body
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(revision, forKey: .revision)
        if let accountId { try c.encode(accountId, forKey: .accountId) }
        if let to { try c.encode(to, forKey: .to) }
        if let subject { try c.encode(subject, forKey: .subject) }
        if let body { try c.encode(body, forKey: .body) }
    }
}

struct EmailDraftDismissRequest: Encodable, Sendable, Equatable {
    let revision: Int64
}
