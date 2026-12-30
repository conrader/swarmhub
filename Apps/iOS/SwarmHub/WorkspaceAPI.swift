import Foundation
import SwarmHubCore

/// The workspace server's HTTP API, as much of it as the phone uses (`HerdrWorkspace/README.md`, "Bots on the
/// server"). Every request carries the access token; the server lets a native client in on an address listed in
/// `SWARMHUB_REMOTE_HOSTS`, such as a `tailscale serve` name.
struct WorkspaceAPI: Sendable {
    /// Dedicated `URLSession` for workspace HTTP calls so foreground connection resets and
    /// mobile timeouts stay isolated from `URLSession.shared` and SSE streams.
    static let defaultSession: URLSession = URLSession(configuration: makeSessionConfiguration())

    static func makeSessionConfiguration(protocolClasses: [AnyClass]? = nil) -> URLSessionConfiguration {
        let config = URLSessionConfiguration.default
        config.waitsForConnectivity = false
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 180
        config.httpMaximumConnectionsPerHost = 6
        if let protocolClasses {
            config.protocolClasses = protocolClasses
        }
        return config
    }

    let base: URL
    let token: String
    var session: URLSession = WorkspaceAPI.defaultSession
    /// Optional override for SSE streaming (tests inject a URLProtocol-backed session here).
    var sseSession: URLSession? = nil
    /// Delay before retrying an idempotent `GET` once after `URLError.networkConnectionLost`.
    var staleSocketRetryDelay: Duration = .milliseconds(200)

    enum Failure: LocalizedError, Equatable {
        case badAddress, unauthorized, forbidden, timedOut, connectionLost, unreachable(String), http(Int, String), notSent(String, Int?), unconfirmed(String, Int?), undecodable

        var errorDescription: String? {
            switch self {
            case .badAddress: "Enter the server address, for example https://workstation.tail1234.ts.net:8444."
            case .unauthorized: "The access key was not accepted. Copy it again from the server."
            case .forbidden: "The server refused this address. Add it to SWARMHUB_REMOTE_HOSTS on the server and restart the workspace."
            case .timedOut: "The server is taking too long to respond."
            case .connectionLost: "Connection was interrupted while waiting."
            case .unreachable(let why): "The server could not be reached. Check that Tailscale is on. (\(why))"
            case .http(_, let reason), .notSent(let reason, _), .unconfirmed(let reason, _): reason
            case .undecodable: "The server answered in a way this app does not understand. Update the app or the server."
            }
        }
    }

    /// Maps `URLSession` transport errors to accurate user-facing failures without blaming Tailscale
    /// for timeouts, dropped keep-alive sockets, or task cancellations.
    static func classifyTransportError(_ error: Error) -> Error {
        if error is CancellationError {
            return error
        }
        if let urlError = error as? URLError {
            switch urlError.code {
            case .cancelled:
                return CancellationError()
            case .timedOut:
                return Failure.timedOut
            case .networkConnectionLost:
                return Failure.connectionLost
            case .cannotFindHost,
                 .cannotConnectToHost,
                 .dnsLookupFailed,
                 .notConnectedToInternet,
                 .internationalRoamingOff,
                 .dataNotAllowed,
                 .secureConnectionFailed,
                 .serverCertificateHasBadDate,
                 .serverCertificateUntrusted,
                 .serverCertificateHasUnknownRoot,
                 .serverCertificateNotYetValid,
                 .clientCertificateRejected,
                 .clientCertificateRequired,
                 .cannotLoadFromNetwork:
                return Failure.unreachable(urlError.localizedDescription)
            default:
                return Failure.unreachable(urlError.localizedDescription)
            }
        }
        let nsError = error as NSError
        if nsError.domain == NSURLErrorDomain {
            switch nsError.code {
            case NSURLErrorCancelled:
                return CancellationError()
            case NSURLErrorTimedOut:
                return Failure.timedOut
            case NSURLErrorNetworkConnectionLost:
                return Failure.connectionLost
            default:
                return Failure.unreachable(error.localizedDescription)
            }
        }
        return Failure.unreachable(error.localizedDescription)
    }

    private static func isNetworkConnectionLost(_ error: Error) -> Bool {
        if let urlError = error as? URLError {
            return urlError.code == .networkConnectionLost
        }
        let nsError = error as NSError
        return nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorNetworkConnectionLost
    }

    /// Flushes idle pooled sockets on foreground resume so stale keep-alive connections
    /// behind `tailscale serve` / DERP are replaced cleanly without touching active SSE streams.
    func resetConnections() async {
        await session.flush()
        if session === Self.defaultSession {
            await Self.mediaSession.flush()
        }
    }

    /// `https://host:port` from what the person typed; plain `http` only for a loopback address.
    static func address(_ typed: String) -> URL? {
        SwarmHubWire.address(typed)
    }

    static let decoder: JSONDecoder = SwarmHubWire.makeSnakeCaseDecoder()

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

    private func data(for request: URLRequest, noRedirect: Bool = false) async throws -> (Data, URLResponse) {
        let isIdempotentGet = (request.httpMethod ?? "GET").uppercased() == "GET"
        let delegate: URLSessionTaskDelegate? = noRedirect ? VaultNoRedirectDelegate.shared : nil
        do {
            return try await session.data(for: request, delegate: delegate)
        } catch {
            if isIdempotentGet && Self.isNetworkConnectionLost(error) {
                if staleSocketRetryDelay > .zero {
                    try await Task.sleep(for: staleSocketRetryDelay)
                }
                do {
                    return try await session.data(for: request, delegate: delegate)
                } catch {
                    throw Self.classifyTransportError(error)
                }
            }
            throw Self.classifyTransportError(error)
        }
    }

    private func response(for request: URLRequest, sendingTask: Bool = false, noRedirect: Bool = false) async throws -> (Data, Int) {
        let (data, response) = try await data(for: request, noRedirect: noRedirect)
        guard let http = response as? HTTPURLResponse else { throw Failure.undecodable }
        return (try accepted(data, status: http.statusCode, sendingTask: sendingTask), http.statusCode)
    }

    /// The body of an answer the server accepted; what it refused is thrown with the server's reason.
    func accepted(_ data: Data, status: Int, sendingTask: Bool = false) throws -> Data {
        switch status {
        case 200..<300: return data
        case 401: throw Failure.unauthorized
        case 403: throw Failure.forbidden
        default:
            let refusal = try? JSONDecoder().decode(ErrorBody.self, from: data)
            let reason = refusal?.error
            if let reason, refusal?.outcome == "not_sent" { throw Failure.notSent(reason, refusal?.taskID) }
            if let reason, refusal?.outcome == "unconfirmed" { throw Failure.unconfirmed(reason, refusal?.taskID) }
            // These task routes return StoreError before delivery. A failure to
            // record the outcome after delivery is reported separately as uncertain.
            if sendingTask, status == 500, let reason,
               reason == "The workspace could not access its saved history. Check the workspace server." {
                throw Failure.notSent(reason, nil)
            }
            if status == 409, let reason,
               refusal?.kind == "not_ready" || reason == "Herdr Core changed. The task was not sent." {
                throw Failure.notSent(reason, nil)
            }
            throw Failure.http(status, reason ?? "The server answered with status \(status).")
        }
    }

    private func decode<T: Decodable>(_ data: Data, as type: T.Type) throws -> T {
        do { return try Self.decoder.decode(type, from: data.isEmpty ? Data("{}".utf8) : data) }
        catch { throw Failure.undecodable }
    }

    func rawData(for request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        let (body, response) = try await data(for: request)
        guard let http = response as? HTTPURLResponse else { throw Failure.undecodable }
        return (body, http)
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
        SwarmHubWire.pathSegment(text)
    }

    static func queryValue(_ text: String) -> String {
        SwarmHubWire.queryValue(text)
    }

    // MARK: Reading

    /// `codejobs`: with the code jobs on the server's hosts, which the list counts as work like the Mac.
    func workspace(codejobs: Bool = false) async throws -> Workspace { try await get(codejobs ? "/api/workspace?codejobs=true" : "/api/workspace") }
    func bots() async throws -> Directory { try await coreAPI.botDirectory() }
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
        try await coreAPI.botHistory(
            bot: bot.isEmpty ? nil : bot,
            after: after,
            limit: limit,
            compact: compact,
            as: BotHistory.self
        )
    }

    /// The Mac's sidebar arrangement, or nil from a workspace that keeps none (an older one answers 404).
    func layout() async throws -> PhoneLayout? {
        let (data, response) = try await data(for: request("/api/app/layout"))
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

    func mission(bot: String) async throws -> MissionPage { try await coreAPI.mission(botID: bot, limit: 60) }
    /// Which bot holds the server's Browser Box (`GET /api/browser-box/bot`); a server without the route has none.
    func browserBot() async throws -> BrowserHolder { try await coreAPI.browserBoxBot() }

    /// Status of a bot's Browser Box (`GET /api/browser-boxes/{bot}`).
    /// Maps an empty 404 to `.unavailable` and a JSON-error 404 to `.unknownBot`.
    func browserBoxStatus(botID: String) async throws -> BrowserBoxStatus {
        let endpoint: SwarmHubEndpoint
        do { endpoint = try .browserBoxStatus(botID: botID) } catch { throw Failure.badAddress }
        let req = request(endpoint.path, method: endpoint.method.rawValue, body: endpoint.body, timeout: endpoint.timeout ?? 20)
        let (data, response) = try await data(for: req)
        guard let http = response as? HTTPURLResponse else { throw Failure.undecodable }
        switch http.statusCode {
        case 200..<300:
            return try decode(data, as: BrowserBoxStatus.self)
        case 401:
            throw Failure.unauthorized
        case 403:
            throw Failure.forbidden
        case 404:
            if (try? JSONDecoder().decode(ErrorBody.self, from: data)) != nil {
                return BrowserBoxStatus(state: .unknownBot)
            }
            return BrowserBoxStatus(state: .unavailable)
        default:
            let reason = (try? JSONDecoder().decode(ErrorBody.self, from: data))?.error
            throw Failure.http(http.statusCode, reason ?? "The server answered with status \(http.statusCode).")
        }
    }

    /// Single-use screen WebSocket ticket (`POST /api/browser-boxes/{bot}`). Starts a stopped box if needed.
    func browserBoxTicket(
        botID: String,
        control: Bool,
        existingOnly: Bool = false,
        protocol streamProtocol: String? = nil
    ) async throws -> String {
        let answer = try await coreAPI.browserBoxTicket(
            botID: botID,
            control: control,
            existingOnly: existingOnly,
            protocol: streamProtocol
        )
        guard let path = answer.path, BrowserBoxURL.validTicketPath(path) else {
            throw Failure.undecodable
        }
        return path
    }

    /// Stops a running Browser Box container (`POST /api/browser-boxes/{bot}/stop`).
    func stopBrowserBox(botID: String) async throws -> BrowserBoxState {
        try await coreAPI.stopBrowserBox(botID: botID).resolvedState
    }

    /// Server-level Browser Box status (`GET /api/browser-box`, includes `waiting_for_person`); nil on older servers (404).
    func browserBoxServerStatus() async throws -> BrowserBoxServerStatus? {
        do {
            return try await coreAPI.browserBoxServerStatus()
        } catch Failure.http(404, _) {
            return nil
        }
    }

    /// Checks whether the holder bot is currently in Mac Chrome mode (`GET /api/browser-box/chrome`); nil on older servers.
    func browserBoxChromeMode() async throws -> Bool {
        struct ChromeStatus: Decodable { let mode: String? }
        do {
            let status: ChromeStatus = try await get("/api/browser-box/chrome", timeout: 10)
            return status.mode == "chrome"
        } catch Failure.http(404, _) {
            return false
        }
    }
    func approvals() async throws -> Approvals { try await get("/api/approvals?pending_only=true") }
    func fleetTodos() async throws -> FleetTodosSnapshot { try await coreAPI.fleetTodos() }
    func fleetBoard(state: String? = nil, channel: String? = nil, bot: String? = nil, limit: Int? = nil) async throws -> FleetBoardSnapshot {
        try await coreAPI.fleetBoard(state: state, channel: channel, bot: bot, limit: limit)
    }
    func fleetBoardEntry(id: Int64) async throws -> FleetBoardEntryDetail {
        try await coreAPI.fleetBoardEntry(id: id)
    }

    // MARK: Vault

    var supportsVaultTransport: Bool {
        let scheme = base.scheme?.lowercased()
        let host = base.host?.lowercased() ?? ""
        return scheme == "https" || host == "127.0.0.1" || host == "localhost"
    }

    func vaultListing() async throws -> VaultListing {
        try await coreAPI.vaultListing()
    }

    @discardableResult
    func vaultCreate(name: String, value: String) async throws -> VaultEntry {
        try await coreAPI.vaultCreate(name: name, value: value)
    }

    @discardableResult
    func vaultReplace(id: String, revision: Int64, value: String) async throws -> VaultEntry {
        try await coreAPI.vaultReplace(id: id, revision: revision, value: value)
    }

    @discardableResult
    func vaultRename(id: String, revision: Int64, name: String) async throws -> VaultEntry {
        try await coreAPI.vaultRename(id: id, revision: revision, name: name)
    }

    func vaultRemove(id: String, revision: Int64) async throws {
        _ = try await coreAPI.vaultRemove(id: id, revision: revision)
    }

    func revealVaultSecret(name: String) async throws -> VaultSecretRevealResponse {
        try await coreAPI.revealVaultSecret(name: name)
    }

    func vaultCreateCard(name: String, card: VaultCardInput) async throws {
        try await coreAPI.vaultCreateCard(name: name, card: card)
    }

    func vaultReplaceCard(id: String, revision: Int64, card: VaultCardInput) async throws {
        try await coreAPI.vaultReplaceCard(id: id, revision: revision, card: card)
    }

    func vaultSetCardGrant(id: String, revision: Int64, botID: String, allowed: Bool) async throws {
        try await coreAPI.vaultSetCardGrant(id: id, revision: revision, botID: botID, allowed: allowed)
    }

    func vaultRequests() async throws -> [VaultRequest] {
        do {
            return try await coreAPI.vaultRequests()
        } catch Failure.http(404, _) {
            return []
        }
    }

    @discardableResult
    func vaultDecide(_ pending: VaultRequest, _ decision: VaultDecision) async throws -> VaultDecisionResponse {
        if case .allowPermanently = decision, !pending.accessOptions.contains(.permanent) {
            throw Failure.http(0, "Permanent access is unavailable for this request.")
        }
        return try await coreAPI.vaultDecide(id: pending.id, decision: decision)
    }

    func vaultRevokeGrant(id: String) async throws {
        try await coreAPI.vaultRevokeGrant(id: id)
    }

    func vaultRecoverSession(core: String, botID: String, address: String, createdMs: Int64) async throws {
        _ = try await coreAPI.vaultRecoverSession(core: core, botID: botID, address: address, createdMs: createdMs)
    }

    // MARK: Email Drafts

    func emailDraft(session: SessionRef, message: Int64) async throws -> EmailDraftSuggestion {
        try await coreAPI.emailDraft(session: session, message: message, as: EmailDraftSuggestion.self)
    }

    func sendEmailDraft(
        session: SessionRef,
        message: Int64,
        revision: Int64,
        accountID: String? = nil,
        to: [String]? = nil,
        subject: String? = nil,
        body: String? = nil,
        copies: (cc: [String], bcc: [String])? = nil,
        action: EmailDraftGmailAction = .send
    ) async throws -> EmailDraftSuggestion {
        let payload = EmailDraftSendRequest(
            revision: revision,
            accountId: accountID,
            to: to,
            subject: subject,
            body: body,
            cc: copies?.cc,
            bcc: copies?.bcc
        )
        return try await coreAPI.sendEmailDraft(
            session: session,
            message: message,
            request: payload,
            action: action,
            timeout: 60,
            as: EmailDraftSuggestion.self
        )
    }

    func dismissEmailDraft(
        session: SessionRef,
        message: Int64,
        revision: Int64
    ) async throws -> EmailDraftSuggestion {
        let response = try await coreAPI.dismissEmailDraftResponse(
            session: session,
            message: message,
            revision: revision,
            timeout: 20
        )
        if let suggestion = try? Self.decoder.decode(EmailDraftSuggestion.self, from: response.data) {
            return suggestion
        }
        if let ack = try? Self.decoder.decode(EmailDraftDismissAck.self, from: response.data), ack.dismissed {
            return EmailDraftSuggestion(state: EmailDraftState.dismissed.rawValue, revision: revision + 1)
        }
        throw Failure.undecodable
    }

    func pendingEmailDrafts(bot: String? = nil) async throws -> [PendingEmailDraft] {
        do {
            return try await coreAPI.pendingEmailDrafts(bot: bot, as: PendingEmailDraft.self)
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

    func listPlaybooks(botID: String) async throws -> [BotPlaybook] {
        try await coreAPI.listPlaybooks(botID: botID)
    }

    func upsertPlaybook(botID: String, draft: BotPlaybookDraft) async throws -> BotPlaybook {
        try await coreAPI.upsertPlaybook(botID: botID, draft: draft)
    }

    func verifyPlaybook(botID: String, slug: String, isFleet: Bool = false) async throws -> BotPlaybook {
        try await coreAPI.verifyPlaybook(botID: botID, slug: slug, isFleet: isFleet)
    }

    func setPlaybookEnabled(botID: String, slug: String, enabled: Bool, isFleet: Bool = false) async throws -> BotPlaybook {
        try await coreAPI.setPlaybookEnabled(botID: botID, slug: slug, enabled: enabled, isFleet: isFleet)
    }

    // MARK: Acting

    func markRead(bot: String, through: Int) async throws {
        try await coreAPI.markBotRead(botID: bot, through: through)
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
        _ = try await coreAPI.changeMission(botID: bot, rawAction: action)
    }

    /// Creates a user-added todo for a bot (`POST /api/bots/{id}/todos`).
    func createTodo(
        botID: String,
        title: String,
        status: String = "queued",
        eta: String? = nil,
        parentID: Int? = nil,
        dependsOn: [Int]? = nil,
        detail: String? = nil
    ) async throws -> BotTodoEnvelope {
        try await coreAPI.createTodo(
            botID: botID,
            title: title,
            status: status,
            eta: eta,
            parentID: parentID,
            dependsOn: dependsOn,
            detail: detail
        )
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
        try await coreAPI.updateTodo(
            botID: botID,
            todoID: todoID,
            status: status,
            detail: detail,
            eta: eta,
            force: force
        )
    }

    func dismissTodo(botID: String, todoID: Int, force: Bool? = nil) async throws -> BotTodoEnvelope {
        try await coreAPI.dismissTodo(botID: botID, todoID: todoID, force: force)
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

extension WorkspaceAPI: SwarmHubHTTPTransport {
    var coreAPI: SwarmHubAPIClient<WorkspaceAPI> {
        SwarmHubAPIClient(transport: self, convertFromSnakeCase: true)
    }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let isVault = endpoint.path.hasPrefix("/api/vault")
        if isVault && endpoint.method != .get && !supportsVaultTransport {
            throw Failure.http(0, "Open this workspace over HTTPS or a local connection to use the Vault.")
        }
        var req = request(
            endpoint.path,
            method: endpoint.method.rawValue,
            body: endpoint.body,
            timeout: endpoint.timeout ?? 20
        )
        if isVault {
            req.cachePolicy = .reloadIgnoringLocalCacheData
        }
        let (data, status) = try await response(for: req, noRedirect: isVault)
        return SwarmHubHTTPResponse(data: data, statusCode: status)
    }

    func mapEndpointError(_ error: SwarmHubEndpointError) -> Error {
        Failure.badAddress
    }

    func mapDecodingError(_ error: Error) -> Error {
        Failure.undecodable
    }
}

// MARK: - What the server sends

struct Workspace: Decodable, Sendable, Equatable {
    struct Bridge: Decodable, Sendable, Equatable { let version: String }
    struct Template: Decodable, Sendable, Equatable {
        struct Runtime: Decodable, Sendable, Equatable {
            var harness: String? = nil
            var provider: String? = nil
            var model: String? = nil
            var modelId: String? = nil
            var displayName: String? = nil
            var managedAccountId: String? = nil
        }
        struct Model: Decodable, Sendable, Equatable {
            let id: String
            var label: String? = nil
            var supportedEfforts: [String]? = nil
            var defaultEffort: String? = nil

            var displayLabel: String {
                if let label, !label.isEmpty { return label }
                return id
            }
        }

        let name: String
        var description: String? = nil
        var error: String? = nil
        var runtime: Runtime? = nil
        var modelAgent: String? = nil
        var models: [Model]? = nil
        var discoverModels: Bool? = nil
        var beta: Bool? = nil
        var note: String? = nil

        var takesModel: Bool { modelAgent != nil }

        var displayLabel: String {
            if let display = runtime?.displayName, !display.isEmpty { return display }
            if let harness = runtime?.harness, !harness.isEmpty { return harness }
            return name
        }

        var pickerLabel: String {
            if runtime?.managedAccountId == nil,
               let harness = runtime?.harness,
               !harness.isEmpty,
               harness.caseInsensitiveCompare(displayLabel) != .orderedSame {
                return "\(displayLabel) · \(harness)"
            }
            return displayLabel
        }
    }
    let core: String
    var workspaceRoot: String? = nil
    var bridge: Bridge? = nil
    var agents: [Agent] = []
    var templates: [Template] = []
    var botReasoningEfforts: [String: String]? = nil
    var attachments: Bool? = nil
    var botMissions: Bool? = nil
    var botMessageQueue: Bool? = nil
    var codexTurnSteer: Bool? = nil
    var terminalTurnSteer: Bool? = nil
    var currentTurnSteer: Bool? = nil
    /// A steer and a queued message with the same client ID are one message on this server.
    var steerQueueFallback: Bool? = nil
    /// Code jobs on the server's hosts (`?codejobs=true`), as the Mac reads them for a bot's working state.
    var codejobActivity: CodejobActivity? = nil
    /// The AI accounts' usage limits and the server's load, from a workspace that sends them.
    var aiQuota: [AIQuota]? = nil
    var serverLoad: ServerLoadSnapshot? = nil
    /// Active non-final task receipts from the server (optional for older servers).
    var taskStatuses: [TaskStatus]? = nil

    struct TaskStatus: Decodable, Sendable, Equatable {
        let bot: String
        let clientId: String
        let taskId: Int
        let revision: String
        let state: String
        let text: String
        let final: Bool
        var delivery: String? = nil
        var cancellable: Bool? = nil
        var waking: Bool? = nil
        var deliveredMs: Int64? = nil

        /// True when the server reports this task as delivered (non-cancellable) and awaiting turn start.
        func isWaking(at now: Date, timeout: TimeInterval = ChatStandLine.wakingTimeout) -> Bool {
            guard !final, state == "received" else { return false }
            let active: Bool
            if let waking {
                active = waking
            } else {
                active = delivery == "sent" && cancellable != true
            }
            guard active else { return false }
            if let deliveredMs, deliveredMs > 0 {
                return now.timeIntervalSince1970 * 1000 - Double(deliveredMs) < timeout * 1000
            }
            return true
        }
    }

    /// Without the readings that change at every poll (`ServerStatus` keeps those): two polls of an idle server are equal.
    var withoutReadings: Workspace {
        var copy = self
        copy.aiQuota = nil; copy.serverLoad = nil
        return copy
    }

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

private final class VaultNoRedirectDelegate: NSObject, URLSessionTaskDelegate, Sendable {
    static let shared = VaultNoRedirectDelegate()

    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

struct Agent: Decodable, Sendable, Equatable {
    struct Status: Decodable, Sendable, Equatable { let state: String }
    struct FirstMessage: Decodable, Sendable, Equatable { let sent: Bool }
    let address: String
    let name: String
    let state: String
    let createdMs: Int64
    var status: Status? = nil
    /// False while its program is not ready for a task yet.
    var ready: Bool? = nil
    var parent: Parent? = nil
    var template: String? = nil
    var codexSessionModel: String? = nil
    var activeHumanTask: Int? = nil
    var opencodeApi: Bool? = nil
    var bot: String? = nil
    var vaultSessionStale: Bool? = nil
    var firstMessage: FirstMessage? = nil
    /// Core says `working` only for a command that a finished turn left in the background; the turn has replied.
    var backgroundOnly: Bool? = nil
    /// The shell commands a bot's agent has running in the background: no helpers, and no work of the bot.
    var backgroundCommands: [BackgroundCommand]? = nil
    /// How messages reach a session that is not typed into ("claude_stream", "agy_acp", "codex_rpc").
    var turnTransport: String? = nil
    /// False for a session that runs without a terminal. Older servers send nothing, and theirs all have one.
    var interactive: Bool? = nil
    var hasTerminal: Bool { interactive != false }
    struct BackgroundCommand: Decodable, Sendable, Equatable, Identifiable {
        let id: String
        /// The shell command itself. Empty when the bot's program says only that something runs.
        let command: String
        /// Nil when nobody saw it start.
        var startedMs: Int64? = nil
        /// What it does, in the bot's words or the server's (#todo-7026). An older server sends none.
        var summary: String? = nil

        /// What a person reads.
        var label: String { CommandSummary.label(summary, command: command) ?? "Background command" }
    }
    struct Parent: Decodable, Sendable, Equatable {
        var address: String? = nil
        var createdMs: Int64? = nil
    }

    /// It is at a turn, not only kept `working` by a command that outlives one (the Mac's `isInTurn`).
    var isInTurn: Bool { ["working", "running"].contains(status?.state ?? "") && backgroundOnly != true }

    /// Live, non-OpenCode agent currently executing a turn (human, routine, outbox, or mission)
    /// that can receive a mid-turn `/steer`.
    var isSteerableWorking: Bool {
        state == "live"
            && opencodeApi != true
            && isInTurn
    }

    /// Whether this live top-level agent is idle enough for `POST /api/vault/recover-session`.
    var isIdleForVaultRecovery: Bool {
        state == "live"
            && parent == nil
            && vaultSessionStale == true
            && ["idle", "done"].contains(status?.state ?? "")
            && firstMessage?.sent != false
    }
}

typealias Bot = BotSummary
typealias BrowserHolder = BrowserBoxHolder
typealias Directory = BotDirectory
typealias SessionRef = WorkspaceSessionRef

/// A saved agent identity on the server; a bot's is the one whose `runtime_name` is the bot's agent name.
struct Profile: Decodable, Sendable {
    let id: Int
    var runtimeName: String? = nil
    var sessions: [SessionRef] = []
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
        /// The finished plan that belongs to this answer, or to this task when no answer came.
        var plan: TurnPlan? = nil

        /// Why a Claude turn failed, saved by the server as a reply row (`history::CLAUDE_ERROR_DETAIL`). It is no
        /// answer of the bot.
        static let claudeErrorDetail = "Claude Code error"
        var isClaudeError: Bool { kind == "reply" && detail == Self.claudeErrorDetail }
    }
    let items: [Item]
    let before: Int?
    var more: Bool? = nil
}

struct BotHistory: Decodable, Sendable {
    typealias Party = BotExchangeParty
    typealias Exchange = BotExchange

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

typealias Mission = WorkspaceMission
typealias MissionPage = WorkspaceMissionPage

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

// MARK: - Email Draft Cards
// (`BotPlaybookTriggers`, `BotPlaybook`, `BotPlaybookDraft`, `EmailDraftAccount`,
// `EmailDraftPayload`, `EmailDraftSendRequest`, `EmailDraftDismissRequest` are provided by `SwarmHubCore`.)

enum EmailDraftState: String, Codable, Sendable, Equatable, CaseIterable {
    case suggested
    case reviewed
    case sending
    case sent
    case uncertain
    case saving
    case savedDraft = "saved_draft"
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
        case .saving: "Saving…"
        case .savedDraft: "Saved in Gmail"
        case .dismissed: "Dismissed"
        }
    }

    var isActionable: Bool {
        self == .suggested || self == .reviewed
    }
}

enum EmailDraftActionKind: Sendable, Equatable {
    case sending
    case saving
    case dismissing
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
    var preferredFrom: String? = nil
    var preferredAccountId: String? = nil
    var sentAccount: String? = nil
    var sentAtMs: Int64? = nil
    var sentMessageId: String? = nil
    var gmailAccounts: [EmailDraftAccount] = []
    var savedAccount: String? = nil
    var savedAtMs: Int64? = nil

    var preferredAccountID: String? {
        gmailAccounts.preferredAccountID(
            preferredAccountId: preferredAccountId,
            preferredFrom: preferredFrom,
            draftFrom: draft?.from,
            verifiedFrom: verifiedFrom
        )
    }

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
            preferredFrom: preferredFrom,
            preferredAccountId: preferredAccountId,
            sentAccount: sentAccount,
            sentAtMs: sentAtMs,
            sentMessageId: sentMessageId,
            gmailAccounts: gmailAccounts
        )
    }

    private enum CodingKeys: String, CodingKey {
        case state, revision, draft, canStage, staged, comms, verifiedFrom, preferredFrom, preferredAccountId, sentAccount, sentAtMs, sentMessageId, gmailAccounts, savedAccount, savedAtMs
    }

    init(
        state: String,
        revision: Int64,
        draft: EmailDraftPayload? = nil,
        canStage: Bool? = nil,
        staged: EmailDraftStagedVersion? = nil,
        comms: Bool? = nil,
        verifiedFrom: String? = nil,
        preferredFrom: String? = nil,
        preferredAccountId: String? = nil,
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
        self.preferredFrom = preferredFrom
        self.preferredAccountId = preferredAccountId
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
        preferredFrom = try c.decodeIfPresent(String.self, forKey: .preferredFrom)
        preferredAccountId = try c.decodeIfPresent(String.self, forKey: .preferredAccountId)
        sentAccount = try c.decodeIfPresent(String.self, forKey: .sentAccount)
        sentAtMs = try c.decodeIfPresent(Int64.self, forKey: .sentAtMs)
        sentMessageId = try c.decodeIfPresent(String.self, forKey: .sentMessageId)
        savedAccount = try c.decodeIfPresent(String.self, forKey: .savedAccount)
        savedAtMs = try c.decodeIfPresent(Int64.self, forKey: .savedAtMs)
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
    var from: String? = nil
    var preferredFrom: String? = nil
    var preferredAccountId: String? = nil
    let to: [String]
    let subject: String
    let bodyPreview: String
    let body: String
    var gmailAccounts: [EmailDraftAccount] = []
    /// Cc, Bcc and the thread as the server listed them. Empty from an older server.
    var cc: [String] = []
    var bcc: [String] = []
    var inReplyTo: String? = nil
    var threadId: String? = nil

    /// The listed email in the shape of the full card.
    var payload: EmailDraftPayload {
        EmailDraftPayload(
            to: toDisplay,
            subject: subject,
            body: body,
            from: from,
            cc: cc.isEmpty ? nil : cc.joined(separator: ", "),
            bcc: bcc.isEmpty ? nil : bcc.joined(separator: ", "),
            inReplyTo: inReplyTo,
            threadId: threadId
        )
    }

    private func keepingReply(of other: PendingEmailDraft) -> PendingEmailDraft {
        var next = self
        next.cc = other.cc
        next.bcc = other.bcc
        next.inReplyTo = other.inReplyTo
        next.threadId = other.threadId
        return next
    }

    var preferredAccountID: String? {
        gmailAccounts.preferredAccountID(
            preferredAccountId: preferredAccountId,
            preferredFrom: preferredFrom,
            draftFrom: from
        )
    }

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
            from: suggestion.draft?.from ?? from,
            preferredFrom: suggestion.preferredFrom ?? preferredFrom,
            preferredAccountId: suggestion.preferredAccountId ?? preferredAccountId,
            to: nextTo,
            subject: nextSubject,
            bodyPreview: bodyPreview,
            body: nextBody,
            gmailAccounts: nextAccounts
        )
        .keepingReply(of: self)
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
            from: from,
            preferredFrom: preferredFrom,
            preferredAccountId: preferredAccountId,
            to: to,
            subject: subject,
            bodyPreview: bodyPreview,
            body: body,
            gmailAccounts: gmailAccounts
        )
        .keepingReply(of: self)
    }

    private enum CodingKeys: String, CodingKey {
        case message, botId, botName, session, state, revision, createdMs, from, preferredFrom, preferredAccountId, to, subject, bodyPreview, body, gmailAccounts, cc, bcc, inReplyTo, threadId
    }

    init(
        message: Int64,
        botId: String,
        botName: String,
        session: SessionRef,
        state: String,
        revision: Int64,
        createdMs: Int64,
        from: String? = nil,
        preferredFrom: String? = nil,
        preferredAccountId: String? = nil,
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
        self.from = from
        self.preferredFrom = preferredFrom
        self.preferredAccountId = preferredAccountId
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
        from = try c.decodeIfPresent(String.self, forKey: .from)
        preferredFrom = try c.decodeIfPresent(String.self, forKey: .preferredFrom)
        preferredAccountId = try c.decodeIfPresent(String.self, forKey: .preferredAccountId)
        to = try c.decodeIfPresent([String].self, forKey: .to) ?? []
        cc = try c.decodeIfPresent([String].self, forKey: .cc) ?? []
        bcc = try c.decodeIfPresent([String].self, forKey: .bcc) ?? []
        inReplyTo = try c.decodeIfPresent(String.self, forKey: .inReplyTo)
        threadId = try c.decodeIfPresent(String.self, forKey: .threadId)
        subject = try c.decodeIfPresent(String.self, forKey: .subject) ?? ""
        bodyPreview = try c.decodeIfPresent(String.self, forKey: .bodyPreview) ?? ""
        body = try c.decodeIfPresent(String.self, forKey: .body) ?? ""
        gmailAccounts = try c.decodeIfPresent([EmailDraftAccount].self, forKey: .gmailAccounts) ?? []
    }
}
