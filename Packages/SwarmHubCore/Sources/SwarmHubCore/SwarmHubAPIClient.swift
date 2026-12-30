import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Raw HTTP payload returned by a `SwarmHubHTTPTransport` after status validation.
public struct SwarmHubHTTPResponse: Sendable, Equatable {
    public let data: Data
    public let statusCode: Int

    public init(data: Data, statusCode: Int = 200) {
        self.data = data
        self.statusCode = statusCode
    }
}

/// Transport plug-in implemented by macOS (`HerdrClient`), iOS (`WorkspaceAPI`), and test doubles.
/// Platform transports keep their own auth, SSH/Tailscale routing, retry logic, and error mapping
/// while delegating canonical endpoints, request encoding, and response decoding to `SwarmHubAPIClient`.
public protocol SwarmHubHTTPTransport: Sendable {
    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse
    func mapEndpointError(_ error: SwarmHubEndpointError) -> Error
    func mapDecodingError(_ error: Error) -> Error
}

public extension SwarmHubHTTPTransport {
    func mapEndpointError(_ error: SwarmHubEndpointError) -> Error { error }
    func mapDecodingError(_ error: Error) -> Error { error }
}

/// Errors produced by `SwarmHubURLSessionTransport`.
public enum SwarmHubTransportError: Error, LocalizedError, Equatable, Sendable {
    case nonHTTPResponse
    case httpStatus(Int, String?)

    public var errorDescription: String? {
        switch self {
        case .nonHTTPResponse:
            SwarmHubL10n.tr("The server returned a non-HTTP response.")
        case .httpStatus(let code, let message):
            message ?? SwarmHubL10n.tr("HTTP %lld", code)
        }
    }
}

/// Pure-Swift `URLSession`-backed default implementation of `SwarmHubHTTPTransport`.
public struct SwarmHubURLSessionTransport: SwarmHubHTTPTransport, Sendable {
    public let baseURL: URL
    public let bearerToken: String?
    public let session: URLSession
    public let defaultTimeout: TimeInterval
    public let additionalHeaders: [String: String]

    public init(
        baseURL: URL,
        bearerToken: String? = nil,
        session: URLSession = .shared,
        defaultTimeout: TimeInterval = 20,
        additionalHeaders: [String: String] = [:]
    ) {
        self.baseURL = baseURL
        self.bearerToken = bearerToken
        self.session = session
        self.defaultTimeout = defaultTimeout
        self.additionalHeaders = additionalHeaders
    }

    public func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let request = try endpoint.urlRequest(
            baseURL: baseURL,
            bearerToken: bearerToken,
            defaultTimeout: defaultTimeout,
            additionalHeaders: additionalHeaders
        )
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw SwarmHubTransportError.nonHTTPResponse
        }
        guard (200..<300).contains(http.statusCode) else {
            let reason = (try? JSONDecoder().decode(ErrorEnvelope.self, from: data))?.error
            throw SwarmHubTransportError.httpStatus(http.statusCode, reason)
        }
        return SwarmHubHTTPResponse(data: data, statusCode: http.statusCode)
    }

    private struct ErrorEnvelope: Decodable {
        let error: String?
    }
}

/// Shared acknowledgement payload returned by older servers on `POST .../email-drafts/{message}/dismiss`.
public struct EmailDraftDismissAck: Decodable, Sendable, Equatable {
    public let dismissed: Bool

    public init(dismissed: Bool) {
        self.dismissed = dismissed
    }
}

/// Shared pure-Swift API client unifying HerdrWorkspace REST calls across macOS and iOS.
public struct SwarmHubAPIClient<Transport: SwarmHubHTTPTransport>: Sendable {
    public let transport: Transport
    /// When true, decodes using `SwarmHubWire.makeSnakeCaseDecoder()`; otherwise uses `SwarmHubWire.makeDecoder()`.
    public let convertFromSnakeCase: Bool

    public init(transport: Transport, convertFromSnakeCase: Bool = true) {
        self.transport = transport
        self.convertFromSnakeCase = convertFromSnakeCase
    }

    private func makeDecoder() -> JSONDecoder {
        convertFromSnakeCase ? SwarmHubWire.makeSnakeCaseDecoder() : SwarmHubWire.makeDecoder()
    }

    private func build(_ factory: () throws -> SwarmHubEndpoint) throws -> SwarmHubEndpoint {
        do {
            return try factory()
        } catch let error as SwarmHubEndpointError {
            throw transport.mapEndpointError(error)
        }
    }

    private func decode<T: Decodable>(_ data: Data, as type: T.Type, allowEmptyObject: Bool = true) throws -> T {
        let payload = (allowEmptyObject && data.isEmpty) ? Data("{}".utf8) : data
        do {
            return try makeDecoder().decode(type, from: payload)
        } catch {
            throw transport.mapDecodingError(error)
        }
    }

    public func send<T: Decodable>(
        _ endpoint: SwarmHubEndpoint,
        as type: T.Type = T.self,
        allowEmptyObject: Bool = true
    ) async throws -> T {
        let response = try await transport.execute(endpoint)
        return try decode(response.data, as: type, allowEmptyObject: allowEmptyObject)
    }

    // MARK: - Envelopes

    private struct PlaybooksEnvelope: Decodable { let playbooks: [BotPlaybook] }
    private struct PlaybookEnvelope: Decodable { let playbook: BotPlaybook }
    private struct MissionAnswerEnvelope: Decodable { let mission: WorkspaceMission? }
    private struct EmptyEnvelope: Decodable {}
    private struct PendingDraftsEnvelope<Draft: Decodable>: Decodable { let drafts: [Draft] }

    // MARK: - Fleet & Per-Bot Todos

    public func fleetTodos() async throws -> FleetTodosSnapshot {
        try await send(.fleetTodos(), as: FleetTodosSnapshot.self)
    }

    public func fleetTodos<Snapshot: Decodable>(as type: Snapshot.Type) async throws -> Snapshot {
        try await send(.fleetTodos(), as: type)
    }

    // MARK: - Fleet Message Board (Read-Only)

    public func fleetBoard(
        state: String? = nil,
        channel: String? = nil,
        bot: String? = nil,
        limit: Int? = nil
    ) async throws -> FleetBoardSnapshot {
        try await send(
            .fleetBoard(state: state, channel: channel, bot: bot, limit: limit),
            as: FleetBoardSnapshot.self
        )
    }

    public func fleetBoardEntry(id: Int64) async throws -> FleetBoardEntryDetail {
        let endpoint = try build { try .fleetBoardEntry(id: id) }
        return try await send(endpoint, as: FleetBoardEntryDetail.self, allowEmptyObject: false)
    }

    public func createTodo(
        botID: String,
        title: String,
        status: String = "queued",
        eta: String? = nil,
        parentID: Int? = nil,
        dependsOn: [Int]? = nil,
        detail: String? = nil
    ) async throws -> BotTodoEnvelope {
        let endpoint = try build {
            try .createTodo(
                botID: botID,
                request: BotTodoCreateRequest(
                    title: title,
                    status: status,
                    eta: eta,
                    parentID: parentID,
                    dependsOn: dependsOn,
                    detail: detail
                )
            )
        }
        return try await send(endpoint, as: BotTodoEnvelope.self, allowEmptyObject: false)
    }

    public func updateTodo(
        botID: String,
        todoID: Int,
        status: String,
        detail: String? = nil,
        eta: String? = nil,
        force: Bool? = nil
    ) async throws -> BotTodoEnvelope {
        let endpoint = try build {
            try .updateTodo(
                botID: botID,
                todoID: todoID,
                request: BotTodoUpdateRequest(status: status, detail: detail, eta: eta, force: force)
            )
        }
        return try await send(endpoint, as: BotTodoEnvelope.self, allowEmptyObject: false)
    }

    public func renameTodo(botID: String, todoID: Int, title: String) async throws -> BotTodoEnvelope {
        let endpoint = try build { try .renameTodo(botID: botID, todoID: todoID, title: title) }
        return try await send(endpoint, as: BotTodoEnvelope.self, allowEmptyObject: false)
    }

    public func dismissTodo(botID: String, todoID: Int, force: Bool? = nil) async throws -> BotTodoEnvelope {
        let endpoint = try build { try .dismissTodo(botID: botID, todoID: todoID, force: force) }
        return try await send(endpoint, as: BotTodoEnvelope.self, allowEmptyObject: false)
    }

    // MARK: - Bot Playbooks & Standing Rules

    public func listPlaybooks(botID: String) async throws -> [BotPlaybook] {
        let endpoint = try build { try .listPlaybooks(botID: botID) }
        let envelope: PlaybooksEnvelope = try await send(endpoint, allowEmptyObject: false)
        return envelope.playbooks
    }

    public func upsertPlaybook(botID: String, draft: BotPlaybookDraft) async throws -> BotPlaybook {
        let endpoint = try build { try .upsertPlaybook(botID: botID, draft: draft) }
        let envelope: PlaybookEnvelope = try await send(endpoint, allowEmptyObject: false)
        return envelope.playbook
    }

    public func verifyPlaybook(botID: String, slug: String, isFleet: Bool = false) async throws -> BotPlaybook {
        let endpoint = try build { try .verifyPlaybook(botID: botID, slug: slug, isFleet: isFleet) }
        let envelope: PlaybookEnvelope = try await send(endpoint, allowEmptyObject: false)
        return envelope.playbook
    }

    public func setPlaybookEnabled(botID: String, slug: String, enabled: Bool, isFleet: Bool = false) async throws -> BotPlaybook {
        let endpoint = try build { try .setPlaybookEnabled(botID: botID, slug: slug, enabled: enabled, isFleet: isFleet) }
        let envelope: PlaybookEnvelope = try await send(endpoint, allowEmptyObject: false)
        return envelope.playbook
    }

    // MARK: - Missions & Mission Journal

    public func mission(botID: String, limit: Int? = nil) async throws -> WorkspaceMissionPage {
        let endpoint = try build { try .mission(botID: botID, limit: limit) }
        return try await send(endpoint, as: WorkspaceMissionPage.self)
    }

    /// `objective: nil` changes only the settings and keeps the mission's direction.
    public func setMission(
        botID: String,
        objective: String?,
        intervalSeconds: Int? = nil,
        dailyBudgetUSD: Double? = nil,
        noBudget: Bool = false,
        wakeMode: String? = nil
    ) async throws -> WorkspaceMission? {
        let endpoint = try build {
            try .setMission(
                botID: botID,
                request: MissionSetRequest(
                    objective: objective,
                    intervalSeconds: intervalSeconds,
                    dailyBudgetUSD: dailyBudgetUSD,
                    noBudget: noBudget,
                    wakeMode: wakeMode
                )
            )
        }
        let envelope: MissionAnswerEnvelope = try await send(endpoint)
        return envelope.mission
    }

    public func plantMission(
        botID: String,
        objective: String,
        chiefID: String,
        reason: String
    ) async throws -> WorkspaceMission? {
        let endpoint = try build {
            try .plantMission(
                botID: botID,
                request: MissionPlantRequest(objective: objective, chief: chiefID, reason: reason)
            )
        }
        let envelope: MissionAnswerEnvelope = try await send(endpoint)
        return envelope.mission
    }

    @discardableResult
    public func changeMission(botID: String, action: MissionAction) async throws -> WorkspaceMission? {
        try await changeMission(botID: botID, rawAction: action.rawValue)
    }

    @discardableResult
    public func changeMission(botID: String, rawAction: String) async throws -> WorkspaceMission? {
        let endpoint = try build { try .missionAction(botID: botID, rawAction: rawAction) }
        let envelope: MissionAnswerEnvelope = try await send(endpoint)
        return envelope.mission
    }

    public func noteMission(botID: String, text: String) async throws {
        let endpoint = try build { try .noteMission(botID: botID, text: text) }
        let _: EmptyEnvelope = try await send(endpoint)
    }

    @discardableResult
    public func rateMission(botID: String, value: String, note: String? = nil) async throws -> WorkspaceMission? {
        let endpoint = try build { try .rateMission(botID: botID, value: value, note: note) }
        let envelope: MissionAnswerEnvelope = try await send(endpoint)
        return envelope.mission
    }

    // MARK: - Email Drafts

    public func emailDraft<Suggestion: Decodable>(
        session: WorkspaceSessionRef,
        message: Int64,
        timeout: TimeInterval? = nil,
        as type: Suggestion.Type = Suggestion.self
    ) async throws -> Suggestion {
        let endpoint = try build { try .emailDraft(session: session, message: message, timeout: timeout) }
        return try await send(endpoint, as: type, allowEmptyObject: false)
    }

    public func sendEmailDraft<Suggestion: Decodable>(
        session: WorkspaceSessionRef,
        message: Int64,
        request payload: EmailDraftSendRequest,
        action: EmailDraftGmailAction = .send,
        timeout: TimeInterval? = nil,
        as type: Suggestion.Type = Suggestion.self
    ) async throws -> Suggestion {
        let endpoint = try build { try .sendEmailDraft(session: session, message: message, request: payload, action: action, timeout: timeout) }
        return try await send(endpoint, as: type, allowEmptyObject: false)
    }

    public func dismissEmailDraftResponse(
        session: WorkspaceSessionRef,
        message: Int64,
        revision: Int64,
        timeout: TimeInterval? = nil
    ) async throws -> SwarmHubHTTPResponse {
        let endpoint = try build { try .dismissEmailDraft(session: session, message: message, revision: revision, timeout: timeout) }
        return try await transport.execute(endpoint)
    }

    public func pendingEmailDrafts<Draft: Decodable>(
        bot: String? = nil,
        timeout: TimeInterval? = nil,
        as type: Draft.Type = Draft.self
    ) async throws -> [Draft] {
        let endpoint = SwarmHubEndpoint.pendingEmailDrafts(bot: bot, timeout: timeout)
        let envelope: PendingDraftsEnvelope<Draft> = try await send(endpoint, allowEmptyObject: false)
        return envelope.drafts
    }

    // MARK: - Bot Directory, Exchanges & History

    public func botDirectory(timeout: TimeInterval? = nil) async throws -> BotDirectory {
        try await send(.botDirectory(timeout: timeout), as: BotDirectory.self)
    }

    public func botDirectory<Directory: Decodable>(timeout: TimeInterval? = nil, as type: Directory.Type) async throws -> Directory {
        try await send(.botDirectory(timeout: timeout), as: type)
    }

    public func botHistory<Page: Decodable>(
        bot: String? = nil,
        after: Int64? = nil,
        limit: Int = 200,
        compact: Bool = false,
        includePerson: Bool = false,
        as type: Page.Type = Page.self
    ) async throws -> Page {
        let endpoint = try build {
            try .botHistory(bot: bot, after: after, limit: limit, compact: compact, includePerson: includePerson)
        }
        return try await send(endpoint, as: type)
    }

    public func markBotRead(botID: String, through: Int) async throws {
        let endpoint = try build { try .markBotRead(botID: botID, through: through) }
        let _: EmptyEnvelope = try await send(endpoint)
    }

    public func browserBoxBot() async throws -> BrowserBoxHolder {
        try await send(.browserBoxBot(), as: BrowserBoxHolder.self)
    }

    // MARK: - Browser Box

    public func browserBoxStatus(botID: String) async throws -> BrowserBoxStatus {
        let endpoint = try build { try .browserBoxStatus(botID: botID) }
        return try await send(endpoint, as: BrowserBoxStatus.self)
    }

    public func browserBoxTicket(
        botID: String,
        control: Bool,
        existingOnly: Bool = false,
        protocol streamProtocol: String? = nil
    ) async throws -> BrowserBoxTicketResponse {
        let endpoint = try build {
            try .browserBoxTicket(
                botID: botID,
                control: control,
                existingOnly: existingOnly,
                protocol: streamProtocol
            )
        }
        return try await send(endpoint, as: BrowserBoxTicketResponse.self)
    }

    public func stopBrowserBox(botID: String) async throws -> BrowserBoxStopResponse {
        let endpoint = try build { try .stopBrowserBox(botID: botID) }
        return try await send(endpoint, as: BrowserBoxStopResponse.self)
    }

    public func browserBoxServerStatus() async throws -> BrowserBoxServerStatus {
        try await send(.browserBoxServerStatus(), as: BrowserBoxServerStatus.self)
    }

    // MARK: - Vault

    public func vaultListing(timeout: TimeInterval? = 10) async throws -> VaultListing {
        try await send(.vaultListing(timeout: timeout), as: VaultListing.self, allowEmptyObject: false)
    }

    @discardableResult
    public func vaultCreate(name: String, value: String, timeout: TimeInterval? = 15) async throws -> VaultEntry {
        let endpoint = try build { try .vaultCreate(name: name, value: value, timeout: timeout) }
        return try await send(endpoint, as: VaultEntry.self, allowEmptyObject: false)
    }

    @discardableResult
    public func vaultReplace(id: String, revision: Int64, value: String, timeout: TimeInterval? = 15) async throws -> VaultEntry {
        let endpoint = try build { try .vaultReplace(id: id, revision: revision, value: value, timeout: timeout) }
        return try await send(endpoint, as: VaultEntry.self, allowEmptyObject: false)
    }

    @discardableResult
    public func vaultRename(id: String, revision: Int64, name: String, timeout: TimeInterval? = 15) async throws -> VaultEntry {
        let endpoint = try build { try .vaultRename(id: id, revision: revision, name: name, timeout: timeout) }
        return try await send(endpoint, as: VaultEntry.self, allowEmptyObject: false)
    }

    @discardableResult
    public func vaultRemove(id: String, revision: Int64, timeout: TimeInterval? = 15) async throws -> VaultRemoveResponse {
        let endpoint = try build { try .vaultRemove(id: id, revision: revision, timeout: timeout) }
        return try await send(endpoint, as: VaultRemoveResponse.self, allowEmptyObject: false)
    }

    public func revealVaultSecret(name: String, timeout: TimeInterval? = 15) async throws -> VaultSecretRevealResponse {
        let endpoint = try build { try .vaultRevealSecret(name: name, timeout: timeout) }
        return try await send(endpoint, as: VaultSecretRevealResponse.self, allowEmptyObject: false)
    }

    @discardableResult
    public func vaultCreateCard(name: String, card: VaultCardInput, timeout: TimeInterval? = 15) async throws -> VaultEntry {
        let endpoint = try build { try .vaultCreateCard(name: name, card: card, timeout: timeout) }
        return try await send(endpoint, as: VaultEntry.self, allowEmptyObject: false)
    }

    /// Saves another card under the same entry, which turns off every bot's permission to ask for it.
    @discardableResult
    public func vaultReplaceCard(id: String, revision: Int64, card: VaultCardInput, timeout: TimeInterval? = 15) async throws -> VaultEntry {
        let endpoint = try build { try .vaultReplaceCard(id: id, revision: revision, card: card, timeout: timeout) }
        return try await send(endpoint, as: VaultEntry.self, allowEmptyObject: false)
    }

    /// Whether a bot may ask the person to use this card. It never lets the bot read the card.
    @discardableResult
    public func vaultSetCardGrant(id: String, revision: Int64, botID: String, allowed: Bool, timeout: TimeInterval? = 15) async throws -> VaultCardGrantResponse {
        let endpoint = try build {
            try .vaultSetCardGrant(id: id, revision: revision, botID: botID, allowed: allowed, timeout: timeout)
        }
        return try await send(endpoint, as: VaultCardGrantResponse.self, allowEmptyObject: false)
    }

    public func vaultRequests(timeout: TimeInterval? = 8) async throws -> [VaultRequest] {
        try await send(.vaultRequests(timeout: timeout), as: [VaultRequest].self, allowEmptyObject: false)
    }

    @discardableResult
    public func vaultDecide(id: String, decision: VaultDecision, timeout: TimeInterval? = 15) async throws -> VaultDecisionResponse {
        let endpoint = try build { try .vaultDecide(id: id, decision: decision, timeout: timeout) }
        return try await send(endpoint, as: VaultDecisionResponse.self, allowEmptyObject: false)
    }

    public func vaultRevokeGrant(id: String, timeout: TimeInterval? = 15) async throws {
        let endpoint = try build { try .vaultRevokeGrant(id: id, timeout: timeout) }
        _ = try await transport.execute(endpoint)
    }

    @discardableResult
    public func vaultRecoverSession(
        core: String,
        botID: String,
        address: String,
        createdMs: Int64,
        timeout: TimeInterval? = 15
    ) async throws -> VaultRecoverSessionResponse {
        let endpoint = try build {
            try .vaultRecoverSession(
                core: core,
                botID: botID,
                address: address,
                createdMs: createdMs,
                timeout: timeout
            )
        }
        return try await send(endpoint, as: VaultRecoverSessionResponse.self, allowEmptyObject: false)
    }
}
