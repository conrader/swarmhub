import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// HTTP methods used by HerdrWorkspace REST routes.
public enum SwarmHubHTTPMethod: String, Sendable, Equatable {
    case get = "GET"
    case post = "POST"
    case put = "PUT"
    case patch = "PATCH"
    case delete = "DELETE"
}

/// Errors raised while validating or constructing a `SwarmHubEndpoint` or `URLRequest`.
public enum SwarmHubEndpointError: Error, LocalizedError, Equatable, Sendable {
    case invalidPathComponent(String)
    case invalidURL(String)

    public var errorDescription: String? {
        switch self {
        case .invalidPathComponent(let component):
            SwarmHubL10n.tr("Invalid path component: '%@'.", component)
        case .invalidURL(let path):
            SwarmHubL10n.tr("Could not construct request URL for '%@'.", path)
        }
    }
}

public extension SwarmHubWire {
    /// Validates and percent-encodes a single URL path segment (rejecting empty, `.`, and `..`).
    static func validatedPathSegment(_ value: String) throws -> String {
        guard !value.isEmpty, value != ".", value != ".." else {
            throw SwarmHubEndpointError.invalidPathComponent(value)
        }
        let allowed = CharacterSet.urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))
        guard let encoded = value.addingPercentEncoding(withAllowedCharacters: allowed) else {
            throw SwarmHubEndpointError.invalidPathComponent(value)
        }
        return encoded
    }

    /// Validates a 32-character lowercase hexadecimal Vault identifier (entry, request, or grant ID).
    static func validatedVaultID(_ value: String) throws -> String {
        guard VaultValidation.isValidHexID(value) else {
            throw SwarmHubEndpointError.invalidPathComponent(value)
        }
        return value
    }

    static func validatedVaultName(_ value: String) throws -> String {
        guard VaultValidation.isValidName(value) else {
            throw SwarmHubEndpointError.invalidPathComponent(value)
        }
        return pathSegment(value)
    }
}

// MARK: - Canonical Wire Request Bodies

/// Request body for `POST /api/bots/{bot_id}/todos`.
public struct BotTodoCreateRequest: Codable, Sendable, Equatable {
    public let title: String
    public let status: String
    public var eta: String?
    public var parentID: Int?
    public var dependsOn: [Int]?
    public var detail: String?

    public enum CodingKeys: String, CodingKey {
        case title, status, eta, detail
        case parentID = "parent_id"
        case dependsOn = "depends_on"
    }

    public init(
        title: String,
        status: String = "queued",
        eta: String? = nil,
        parentID: Int? = nil,
        dependsOn: [Int]? = nil,
        detail: String? = nil
    ) {
        self.title = title
        self.status = status
        let trimmedETA = eta?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.eta = (trimmedETA?.isEmpty == false) ? trimmedETA : nil
        self.parentID = parentID
        self.dependsOn = dependsOn
        self.detail = detail
    }
}

/// Request body for `PATCH /api/bots/{bot_id}/todos/{todo_id}`.
public struct BotTodoUpdateRequest: Codable, Sendable, Equatable {
    public var status: String?
    public var title: String?
    public var detail: String?
    public var eta: String?
    public var force: Bool?

    public init(
        status: String? = nil,
        title: String? = nil,
        detail: String? = nil,
        eta: String? = nil,
        force: Bool? = nil
    ) {
        self.status = status
        self.title = title
        let trimmedDetail = detail?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.detail = (trimmedDetail?.isEmpty == false) ? trimmedDetail : nil
        let trimmedETA = eta?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.eta = (trimmedETA?.isEmpty == false) ? trimmedETA : nil
        self.force = force
    }
}

/// Request body for `POST /api/bots/{bot_id}/playbooks/{slug}/verify`.
public struct BotPlaybookVerifyRequest: Codable, Sendable, Equatable {
    public let fleet: Bool

    public init(fleet: Bool = false) {
        self.fleet = fleet
    }
}

/// Request body for `PATCH /api/bots/{bot_id}/playbooks/{slug}`.
public struct BotPlaybookEnableRequest: Codable, Sendable, Equatable {
    public let enabled: Bool
    public let fleet: Bool

    public init(enabled: Bool, fleet: Bool = false) {
        self.enabled = enabled
        self.fleet = fleet
    }
}

/// Actions accepted by `POST /api/bots/{bot_id}/mission/{action}`.
public enum MissionAction: String, Sendable, Equatable, CaseIterable {
    case run
    case stop
    case pause
    case resume
    case wake
}

/// Request body for `POST /api/bots/{bot_id}/mission`. Without an `objective` only the settings change; an empty one
/// clears the mission.
public struct MissionSetRequest: Codable, Sendable, Equatable {
    public let objective: String?
    public var intervalSeconds: Int?
    public var dailyBudgetUSD: Double?
    public var noBudget: Bool?
    public var wakeMode: String?

    public enum CodingKeys: String, CodingKey {
        case objective
        case intervalSeconds = "interval_seconds"
        case dailyBudgetUSD = "daily_budget_usd"
        case noBudget = "no_budget"
        case wakeMode = "wake_mode"
    }

    public init(
        objective: String? = nil,
        intervalSeconds: Int? = nil,
        dailyBudgetUSD: Double? = nil,
        noBudget: Bool = false,
        wakeMode: String? = nil
    ) {
        self.objective = objective
        self.intervalSeconds = intervalSeconds
        self.dailyBudgetUSD = dailyBudgetUSD
        self.noBudget = noBudget ? true : nil
        self.wakeMode = wakeMode
    }
}

/// Request body for `POST /api/bots/{bot_id}/mission/plant`.
public struct MissionPlantRequest: Codable, Sendable, Equatable {
    public let objective: String
    public let chief: String
    public let reason: String

    public init(objective: String, chief: String, reason: String) {
        self.objective = objective
        self.chief = chief
        self.reason = reason
    }
}

/// Request body for `POST /api/bots/{bot_id}/mission/note`.
public struct MissionNoteRequest: Codable, Sendable, Equatable {
    public let text: String

    public init(text: String) {
        self.text = text
    }
}

/// Request body for `POST /api/bots/{bot_id}/mission/rate`.
public struct MissionRateRequest: Codable, Sendable, Equatable {
    public let value: String
    public var note: String?

    public init(value: String, note: String? = nil) {
        self.value = value
        let trimmed = note?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.note = (trimmed?.isEmpty == false) ? trimmed : nil
    }
}

/// Request body for `POST /api/bots/{bot_id}/read`.
public struct BotReadRequest: Codable, Sendable, Equatable {
    public let through: Int

    public init(through: Int) {
        self.through = through
    }
}

// MARK: - Canonical REST Endpoint Builders

/// Transport-agnostic HerdrWorkspace REST endpoint specification shared across macOS and iOS.
public struct SwarmHubEndpoint: Sendable, Equatable {
    public let method: SwarmHubHTTPMethod
    /// Percent-encoded path and optional query string starting with `/` (e.g. `/api/fleet/todos`).
    public let path: String
    public let body: Data?
    /// Optional per-endpoint timeout override in seconds; nil lets the transport use its default.
    public let timeout: TimeInterval?

    public init(
        method: SwarmHubHTTPMethod = .get,
        path: String,
        body: Data? = nil,
        timeout: TimeInterval? = nil
    ) {
        self.method = method
        self.path = path
        self.body = body
        self.timeout = timeout
    }

    /// Builds a `URLRequest` relative to `baseURL` with standard JSON/Bearer headers.
    public func urlRequest(
        baseURL: URL,
        bearerToken: String? = nil,
        defaultTimeout: TimeInterval = 20,
        additionalHeaders: [String: String] = [:]
    ) throws -> URLRequest {
        guard path.hasPrefix("/"), !path.hasPrefix("//") else {
            throw SwarmHubEndpointError.invalidURL(path)
        }
        let baseString = baseURL.absoluteString.hasSuffix("/")
            ? String(baseURL.absoluteString.dropLast())
            : baseURL.absoluteString
        guard let url = URL(string: baseString + path),
              let baseScheme = baseURL.scheme?.lowercased(), !baseScheme.isEmpty,
              let baseHost = baseURL.host?.lowercased(), !baseHost.isEmpty,
              url.scheme?.lowercased() == baseScheme,
              url.host?.lowercased() == baseHost,
              url.port == baseURL.port else {
            throw SwarmHubEndpointError.invalidURL(path)
        }
        var req = URLRequest(url: url, timeoutInterval: timeout ?? defaultTimeout)
        req.httpMethod = method.rawValue
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        if let bearerToken, !bearerToken.isEmpty {
            req.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        }
        for (header, value) in additionalHeaders {
            req.setValue(value, forHTTPHeaderField: header)
        }
        if let body {
            req.httpBody = body
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        return req
    }

    // MARK: Fleet & Per-Bot Todos

    public static func fleetTodos() -> SwarmHubEndpoint {
        SwarmHubEndpoint(method: .get, path: "/api/fleet/todos")
    }

    // MARK: Fleet Message Board (Read-Only)

    public static func fleetBoard(
        state: String? = nil,
        channel: String? = nil,
        bot: String? = nil,
        limit: Int? = nil
    ) -> SwarmHubEndpoint {
        var queryItems: [String] = []
        if let state = state?.trimmingCharacters(in: .whitespacesAndNewlines), !state.isEmpty {
            queryItems.append("state=\(SwarmHubWire.queryValue(state))")
        }
        if let channel = channel?.trimmingCharacters(in: .whitespacesAndNewlines), !channel.isEmpty {
            queryItems.append("channel=\(SwarmHubWire.queryValue(channel))")
        }
        if let bot = bot?.trimmingCharacters(in: .whitespacesAndNewlines), !bot.isEmpty {
            queryItems.append("bot=\(SwarmHubWire.queryValue(bot))")
        }
        if let limit {
            queryItems.append("limit=\(limit)")
        }
        let path = queryItems.isEmpty
            ? "/api/fleet/board"
            : "/api/fleet/board?" + queryItems.joined(separator: "&")
        return SwarmHubEndpoint(method: .get, path: path)
    }

    public static func fleetBoardEntry(id: Int64) throws -> SwarmHubEndpoint {
        guard id > 0 else {
            throw SwarmHubEndpointError.invalidPathComponent("\(id)")
        }
        return SwarmHubEndpoint(method: .get, path: "/api/fleet/board/\(id)")
    }

    public static func createTodo(botID: String, request payload: BotTodoCreateRequest) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(payload)
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/todos", body: data)
    }

    public static func updateTodo(botID: String, todoID: Int, request payload: BotTodoUpdateRequest) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(payload)
        return SwarmHubEndpoint(method: .patch, path: "/api/bots/\(bot)/todos/\(todoID)", body: data)
    }

    public static func renameTodo(botID: String, todoID: Int, title: String) throws -> SwarmHubEndpoint {
        try updateTodo(botID: botID, todoID: todoID, request: BotTodoUpdateRequest(title: title))
    }

    public static func dismissTodo(botID: String, todoID: Int, force: Bool? = nil) throws -> SwarmHubEndpoint {
        try updateTodo(botID: botID, todoID: todoID, request: BotTodoUpdateRequest(status: "dismissed", force: force))
    }

    // MARK: Bot Playbooks & Standing Rules

    public static func listPlaybooks(botID: String) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        return SwarmHubEndpoint(method: .get, path: "/api/bots/\(bot)/playbooks")
    }

    public static func upsertPlaybook(botID: String, draft: BotPlaybookDraft) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(draft)
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/playbooks", body: data)
    }

    public static func verifyPlaybook(botID: String, slug: String, isFleet: Bool = false) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let key = try SwarmHubWire.validatedPathSegment(slug)
        let data = try SwarmHubWire.makeEncoder().encode(BotPlaybookVerifyRequest(fleet: isFleet))
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/playbooks/\(key)/verify", body: data)
    }

    public static func setPlaybookEnabled(botID: String, slug: String, enabled: Bool, isFleet: Bool = false) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let key = try SwarmHubWire.validatedPathSegment(slug)
        let data = try SwarmHubWire.makeEncoder().encode(BotPlaybookEnableRequest(enabled: enabled, fleet: isFleet))
        return SwarmHubEndpoint(method: .patch, path: "/api/bots/\(bot)/playbooks/\(key)", body: data)
    }

    // MARK: Missions & Mission Journal

    public static func mission(botID: String, limit: Int? = nil) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        var path = "/api/bots/\(bot)/mission"
        if let limit { path += "?limit=\(limit)" }
        return SwarmHubEndpoint(method: .get, path: path)
    }

    public static func setMission(botID: String, request payload: MissionSetRequest) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(payload)
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/mission", body: data)
    }

    public static func plantMission(botID: String, request payload: MissionPlantRequest) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(payload)
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/mission/plant", body: data)
    }

    public static func missionAction(botID: String, action: MissionAction) throws -> SwarmHubEndpoint {
        try missionAction(botID: botID, rawAction: action.rawValue)
    }

    public static func missionAction(botID: String, rawAction: String) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let action = try SwarmHubWire.validatedPathSegment(rawAction)
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/mission/\(action)", body: Data("{}".utf8))
    }

    public static func noteMission(botID: String, text: String) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(MissionNoteRequest(text: text))
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/mission/note", body: data)
    }

    public static func rateMission(botID: String, value: String, note: String? = nil) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(MissionRateRequest(value: value, note: note))
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/mission/rate", body: data)
    }

    // MARK: Email Drafts

    public static func emailDraftPath(session: WorkspaceSessionRef, message: Int64, suffix: String = "") throws -> String {
        let core = try SwarmHubWire.validatedPathSegment(session.core)
        let address = try SwarmHubWire.validatedPathSegment(session.address)
        return "/api/history/\(core)/\(address)/\(session.createdMs)/email-drafts/\(message)\(suffix)"
    }

    public static func emailDraft(session: WorkspaceSessionRef, message: Int64, timeout: TimeInterval? = nil) throws -> SwarmHubEndpoint {
        let path = try emailDraftPath(session: session, message: message)
        return SwarmHubEndpoint(method: .get, path: path, timeout: timeout)
    }

    public static func sendEmailDraft(
        session: WorkspaceSessionRef,
        message: Int64,
        request payload: EmailDraftSendRequest,
        action: EmailDraftGmailAction = .send,
        timeout: TimeInterval? = nil
    ) throws -> SwarmHubEndpoint {
        let path = try emailDraftPath(session: session, message: message, suffix: action.pathSuffix)
        let data = try SwarmHubWire.makeEncoder().encode(payload)
        return SwarmHubEndpoint(method: .post, path: path, body: data, timeout: timeout)
    }

    public static func dismissEmailDraft(
        session: WorkspaceSessionRef,
        message: Int64,
        revision: Int64,
        timeout: TimeInterval? = nil
    ) throws -> SwarmHubEndpoint {
        let path = try emailDraftPath(session: session, message: message, suffix: "/dismiss")
        let data = try SwarmHubWire.makeEncoder().encode(EmailDraftDismissRequest(revision: revision))
        return SwarmHubEndpoint(method: .post, path: path, body: data, timeout: timeout)
    }

    public static func pendingEmailDrafts(bot: String? = nil, timeout: TimeInterval? = nil) -> SwarmHubEndpoint {
        var path = "/api/email-drafts/pending"
        if let bot = bot?.trimmingCharacters(in: .whitespacesAndNewlines), !bot.isEmpty {
            path += "?bot=\(SwarmHubWire.queryValue(bot))"
        }
        return SwarmHubEndpoint(method: .get, path: path, timeout: timeout)
    }

    // MARK: Bot Directory, Exchanges & History

    public static func botDirectory(timeout: TimeInterval? = nil) -> SwarmHubEndpoint {
        SwarmHubEndpoint(method: .get, path: "/api/bots", timeout: timeout)
    }

    public static func botHistory(
        bot: String? = nil,
        after: Int64? = nil,
        limit: Int = 200,
        compact: Bool = false,
        includePerson: Bool = false
    ) throws -> SwarmHubEndpoint {
        var queryItems = ["limit=\(limit)"]
        if let bot, !bot.isEmpty {
            let encoded = SwarmHubWire.queryValue(bot)
            queryItems.append("bot=\(encoded)")
            if compact { queryItems.append("compact=1") }
        }
        if let after { queryItems.append("after=\(after)") }
        if includePerson { queryItems.append("include_person=1") }
        return SwarmHubEndpoint(method: .get, path: "/api/bots/history?" + queryItems.joined(separator: "&"))
    }

    public static func markBotRead(botID: String, through: Int) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let data = try SwarmHubWire.makeEncoder().encode(BotReadRequest(through: through))
        return SwarmHubEndpoint(method: .post, path: "/api/bots/\(bot)/read", body: data)
    }

    public static func browserBoxBot() -> SwarmHubEndpoint {
        SwarmHubEndpoint(method: .get, path: "/api/browser-box/bot")
    }

    // MARK: Browser Box

    public static func browserBoxStatus(botID: String) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        return SwarmHubEndpoint(method: .get, path: "/api/browser-boxes/\(bot)")
    }

    public static func browserBoxTicket(
        botID: String,
        control: Bool,
        existingOnly: Bool = false,
        protocol streamProtocol: String? = nil
    ) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        let body = try SwarmHubWire.makeEncoder().encode(
            BrowserBoxTicketRequest(control: control, existingOnly: existingOnly, protocol: streamProtocol)
        )
        return SwarmHubEndpoint(
            method: .post,
            path: "/api/browser-boxes/\(bot)",
            body: body,
            timeout: existingOnly ? BrowserBoxURL.resumeSeconds : BrowserBoxURL.startSeconds
        )
    }

    public static func stopBrowserBox(botID: String) throws -> SwarmHubEndpoint {
        let bot = try SwarmHubWire.validatedPathSegment(botID)
        return SwarmHubEndpoint(
            method: .post,
            path: "/api/browser-boxes/\(bot)/stop",
            body: Data("{}".utf8),
            timeout: BrowserBoxURL.stopSeconds
        )
    }

    public static func browserBoxServerStatus() -> SwarmHubEndpoint {
        SwarmHubEndpoint(method: .get, path: "/api/browser-box")
    }

    // MARK: Vault

    public static func vaultListing(timeout: TimeInterval? = 10) -> SwarmHubEndpoint {
        SwarmHubEndpoint(method: .get, path: "/api/vault", timeout: timeout)
    }

    public static func vaultCreate(name: String, value: String, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let data = try SwarmHubWire.makeEncoder().encode(VaultCreateRequest(name: name, value: value))
        return SwarmHubEndpoint(method: .post, path: "/api/vault", body: data, timeout: timeout)
    }

    public static func vaultReplace(id: String, revision: Int64, value: String, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        let data = try SwarmHubWire.makeEncoder().encode(VaultReplaceRequest(value: value, revision: revision))
        return SwarmHubEndpoint(method: .post, path: "/api/vault/\(validID)/replace", body: data, timeout: timeout)
    }

    public static func vaultRename(id: String, revision: Int64, name: String, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        let data = try SwarmHubWire.makeEncoder().encode(VaultRenameRequest(name: name, revision: revision))
        return SwarmHubEndpoint(method: .post, path: "/api/vault/\(validID)/rename", body: data, timeout: timeout)
    }

    public static func vaultRemove(id: String, revision: Int64, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        let data = try SwarmHubWire.makeEncoder().encode(VaultRemoveRequest(revision: revision))
        return SwarmHubEndpoint(method: .post, path: "/api/vault/\(validID)/remove", body: data, timeout: timeout)
    }

    public static func vaultRevealSecret(name: String, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let encodedName = try SwarmHubWire.validatedVaultName(name)
        return SwarmHubEndpoint(method: .post, path: "/api/vault/secrets/\(encodedName)/reveal", body: Data("{}".utf8), timeout: timeout)
    }

    public static func vaultCreateCard(name: String, card: VaultCardInput, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let data = try SwarmHubWire.makeEncoder().encode(VaultCardCreateRequest(name: name, card: card))
        return SwarmHubEndpoint(method: .post, path: "/api/vault/cards", body: data, timeout: timeout)
    }

    public static func vaultReplaceCard(id: String, revision: Int64, card: VaultCardInput, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        let data = try SwarmHubWire.makeEncoder().encode(VaultCardReplaceRequest(revision: revision, card: card))
        return SwarmHubEndpoint(method: .post, path: "/api/vault/cards/\(validID)/replace", body: data, timeout: timeout)
    }

    public static func vaultSetCardGrant(id: String, revision: Int64, botID: String, allowed: Bool, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        let data = try SwarmHubWire.makeEncoder().encode(
            VaultCardGrantRequest(revision: revision, bot: botID.lowercased(), allowed: allowed)
        )
        return SwarmHubEndpoint(method: .post, path: "/api/vault/cards/\(validID)/grant", body: data, timeout: timeout)
    }

    public static func vaultRequests(timeout: TimeInterval? = 8) -> SwarmHubEndpoint {
        SwarmHubEndpoint(method: .get, path: "/api/vault/requests", timeout: timeout)
    }

    public static func vaultDecide(id: String, decision: VaultDecision, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        let data = try SwarmHubWire.makeEncoder().encode(VaultDecisionPayload(decision))
        return SwarmHubEndpoint(method: .post, path: "/api/vault/requests/\(validID)", body: data, timeout: timeout)
    }

    public static func vaultRevokeGrant(id: String, timeout: TimeInterval? = 15) throws -> SwarmHubEndpoint {
        let validID = try SwarmHubWire.validatedVaultID(id)
        return SwarmHubEndpoint(method: .post, path: "/api/vault/grants/\(validID)/revoke", body: Data("{}".utf8), timeout: timeout)
    }

    public static func vaultRecoverSession(
        core: String,
        botID: String,
        address: String,
        createdMs: Int64,
        timeout: TimeInterval? = 15
    ) throws -> SwarmHubEndpoint {
        let data = try SwarmHubWire.makeEncoder().encode(
            VaultRecoverSessionRequest(core: core, bot: botID, address: address, createdMs: createdMs)
        )
        return SwarmHubEndpoint(method: .post, path: "/api/vault/recover-session", body: data, timeout: timeout)
    }
}
