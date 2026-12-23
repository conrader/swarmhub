import Foundation

// MARK: - Models

enum GcalAccess: String, Codable, Sendable, CaseIterable, Identifiable {
    case none = "none"
    case read = "read"
    case readWrite = "read_write"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .none: "Off"
        case .read: "Read"
        case .readWrite: "Read & Write"
        }
    }
}

enum GcalScope: String, Codable, Sendable, CaseIterable, Identifiable {
    case readonly = "readonly"
    case readWrite = "read_write"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .readonly: "Read-only"
        case .readWrite: "Read & Write"
        }
    }

    var allowsWrite: Bool { self == .readWrite }
}

struct GcalBotSummary: Codable, Sendable, Equatable, Identifiable {
    let id: String
    let name: String
}

struct GcalAccount: Codable, Sendable, Equatable, Identifiable {
    let id: String
    let email: String
    let label: String
    let scopes: String
    let defaultCalendarId: String
    let timezone: String
    let enabled: Bool
    let lastSyncMs: Int64?
    let lastError: String?
    let createdMs: Int64
    let updatedMs: Int64
    let grants: [String: String]

    var scopeKind: GcalScope {
        GcalScope(rawValue: scopes) ?? .readonly
    }

    var lastSyncDate: Date? {
        lastSyncMs.map { Date(timeIntervalSince1970: Double($0) / 1_000) }
    }

    func grant(for botName: String) -> GcalAccess {
        if let exact = grants[botName], let level = GcalAccess(rawValue: exact) {
            return level
        }
        if let match = grants.first(where: { $0.key.caseInsensitiveCompare(botName) == .orderedSame }),
           let level = GcalAccess(rawValue: match.value) {
            return level
        }
        return .none
    }
}

struct GcalAccountsResponse: Codable, Sendable, Equatable {
    let oauthConfigured: Bool
    let oauthMode: String?
    let oauthSource: String?
    let vaultConfigured: Bool
    let redirectUri: String
    let bots: [GcalBotSummary]
    let accounts: [GcalAccount]
}

struct GcalOAuthStartResponse: Codable, Sendable, Equatable {
    let url: String
    let scopes: String
    let redirectUri: String
}

struct GcalTestResponse: Codable, Sendable, Equatable {
    let ok: Bool
    let calendarId: String?
    let summary: String?
    let timezone: String?
    let error: String?
    let account: GcalAccount
}

struct GcalDeleteResponse: Codable, Sendable, Equatable {
    let deleted: Bool
    let id: String
}

// MARK: - HerdrClient API Methods

extension HerdrClient {
    nonisolated static func gcalAccountPath(_ id: String, suffix: String = "") throws -> String {
        let valid = !id.isEmpty && id.utf8.count <= 64 && id.utf8.allSatisfy {
            (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95
        }
        guard valid else { throw Failure.invalidURL }
        return "/api/integrations/gcal/accounts/\(id)\(suffix)"
    }

    nonisolated static func gcalOAuthStartPath(
        label: String,
        write: Bool,
        callback: [URLQueryItem] = [],
        accountID: String? = nil,
        loginHint: String? = nil
    ) -> String {
        var components = URLComponents()
        components.path = "/api/integrations/gcal/oauth/start"
        var items = [URLQueryItem(name: "write", value: write ? "1" : "0")]
        let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            items.insert(URLQueryItem(name: "label", value: trimmed), at: 0)
        }
        if let accountID = accountID?.trimmingCharacters(in: .whitespacesAndNewlines), !accountID.isEmpty {
            items.append(URLQueryItem(name: "account_id", value: accountID))
        }
        if let loginHint = loginHint?.trimmingCharacters(in: .whitespacesAndNewlines), !loginHint.isEmpty {
            items.append(URLQueryItem(name: "login_hint", value: loginHint))
        }
        components.queryItems = items + callback
        return components.string ?? "/api/integrations/gcal/oauth/start?write=\(write ? "1" : "0")"
    }

    nonisolated static func gcalGrantsBody(_ grants: [String: GcalAccess]) -> [String: Any] {
        ["grants": grants.mapValues(\.rawValue)]
    }

    nonisolated static func gcalPatchBody(
        label: String? = nil,
        defaultCalendarId: String? = nil,
        timezone: String? = nil
    ) -> [String: Any] {
        var body: [String: Any] = [:]
        if let label { body["label"] = label }
        if let defaultCalendarId { body["default_calendar_id"] = defaultCalendarId }
        if let timezone { body["timezone"] = timezone }
        return body
    }

    func gcalAccounts() async throws -> GcalAccountsResponse {
        try await get("/api/integrations/gcal/accounts", timeout: 15)
    }

    func gcalStartOAuth(
        label: String,
        write: Bool,
        accountID: String? = nil,
        loginHint: String? = nil
    ) async throws -> GcalOAuthStartResponse {
        let client = try sshTunnelClient?(session) ?? self
        let callback = try await GoogleOAuthCallback(base: client.connectedBaseURL())
        let path = Self.gcalOAuthStartPath(
            label: label,
            write: write,
            callback: callback.queryItems,
            accountID: accountID,
            loginHint: loginHint
        )
        let reply: GcalOAuthStartResponse = try await client.get(path, timeout: 15)
        try await callback.validate(url: reply.url, redirectUri: reply.redirectUri, on: client, allowCustomRedirect: true)
        return reply
    }

    func gcalToggleAccount(id: String, enabled: Bool) async throws -> GcalAccount {
        let path = try Self.gcalAccountPath(id, suffix: "/toggle")
        return try await post(path, ["enabled": enabled], timeout: 15)
    }

    func gcalUpdateAccount(
        id: String,
        label: String? = nil,
        defaultCalendarId: String? = nil,
        timezone: String? = nil
    ) async throws -> GcalAccount {
        let path = try Self.gcalAccountPath(id)
        let body = try JSONSerialization.data(withJSONObject: Self.gcalPatchBody(
            label: label,
            defaultCalendarId: defaultCalendarId,
            timezone: timezone
        ))
        return try await send(request(path, method: "PATCH", body: body, timeout: 15))
    }

    func gcalDeleteAccount(id: String) async throws -> GcalDeleteResponse {
        let path = try Self.gcalAccountPath(id)
        return try await send(request(path, method: "DELETE", body: nil, timeout: 15))
    }

    func gcalUpdateGrants(id: String, grants: [String: GcalAccess]) async throws -> GcalAccount {
        let path = try Self.gcalAccountPath(id, suffix: "/grants")
        let body = try JSONSerialization.data(withJSONObject: Self.gcalGrantsBody(grants))
        return try await send(request(path, method: "PUT", body: body, timeout: 15))
    }

    func gcalTestAccount(id: String) async throws -> GcalTestResponse {
        let path = try Self.gcalAccountPath(id, suffix: "/test")
        return try await send(request(path, method: "POST", body: nil, timeout: 30))
    }
}
