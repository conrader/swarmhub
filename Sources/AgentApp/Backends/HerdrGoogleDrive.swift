import Foundation

// MARK: - Google Drive Integration Models

enum GDriveAccess: String, CaseIterable, Codable, Identifiable, Sendable {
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

struct GDriveBotSummary: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let name: String
}

struct GDriveAccount: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let email: String
    let label: String
    let scopes: String
    let rootFolderId: String?
    let enabled: Bool
    let lastSyncMs: Int64?
    let lastError: String?
    let createdMs: Int64
    let updatedMs: Int64
    let grants: [String: GDriveAccess]

    enum CodingKeys: String, CodingKey {
        case id, email, label, scopes, enabled, grants
        case rootFolderId = "root_folder_id"
        case lastSyncMs = "last_sync_ms"
        case lastError = "last_error"
        case createdMs = "created_ms"
        case updatedMs = "updated_ms"
    }

    var isReadWriteScope: Bool { scopes == "read_write" }

    var scopeBadgeLabel: String {
        isReadWriteScope ? "Read & Write" : "Read-only"
    }

    var displayTitle: String {
        label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? email : label
    }

    var lastSyncDate: Date? {
        guard let lastSyncMs, lastSyncMs > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(lastSyncMs) / 1000.0)
    }

    func access(for botName: String) -> GDriveAccess {
        if let exact = grants[botName] { return exact }
        if let matched = grants.first(where: { $0.key.caseInsensitiveCompare(botName) == .orderedSame })?.value {
            return matched
        }
        return .none
    }
}

struct GDriveAccountsResponse: Codable, Equatable, Sendable {
    let oauthConfigured: Bool
    let oauthMode: String?
    let vaultConfigured: Bool
    let redirectUri: String
    let bots: [GDriveBotSummary]
    let accounts: [GDriveAccount]

    enum CodingKeys: String, CodingKey {
        case bots, accounts
        case oauthMode = "oauth_mode"
        case oauthConfigured = "oauth_configured"
        case vaultConfigured = "vault_configured"
        case redirectUri = "redirect_uri"
    }
}

struct GDriveOAuthStartResponse: Codable, Equatable, Sendable {
    let url: String
    let redirectUri: String
    let scopes: String

    enum CodingKeys: String, CodingKey {
        case url, scopes
        case redirectUri = "redirect_uri"
    }
}

struct GDriveTestResponse: Codable, Equatable, Sendable {
    let ok: Bool
    let email: String?
    let displayName: String?
    let error: String?
    let lastSyncMs: Int64?

    enum CodingKeys: String, CodingKey {
        case ok, email, error
        case displayName = "display_name"
        case lastSyncMs = "last_sync_ms"
    }
}

struct GDriveDeleteResponse: Codable, Equatable, Sendable {
    let deleted: Bool
    let id: String
}

// MARK: - HerdrClient Google Drive Integration API

extension HerdrClient {
    func gdriveAccounts() async throws -> GDriveAccountsResponse {
        try await gdriveSend(request("/api/integrations/gdrive/accounts", method: "GET", body: nil, timeout: 15))
    }

    func gdriveOAuthStart(
        label: String,
        write: Bool,
        rootFolderId: String?,
        accountID: String? = nil,
        loginHint: String? = nil
    ) async throws -> GDriveOAuthStartResponse {
        let client = try sshTunnelClient?(session) ?? self
        let callback = try await GoogleOAuthCallback(base: client.connectedBaseURL())
        var components = URLComponents()
        components.path = "/api/integrations/gdrive/oauth/start"
        var items = [URLQueryItem(name: "write", value: write ? "1" : "0")]
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedLabel.isEmpty {
            items.append(URLQueryItem(name: "label", value: trimmedLabel))
        }
        if let trimmedRoot = rootFolderId?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmedRoot.isEmpty {
            items.append(URLQueryItem(name: "root_folder_id", value: trimmedRoot))
        }
        if let accountID = accountID?.trimmingCharacters(in: .whitespacesAndNewlines), !accountID.isEmpty {
            items.append(URLQueryItem(name: "account_id", value: accountID))
        }
        if let loginHint = loginHint?.trimmingCharacters(in: .whitespacesAndNewlines), !loginHint.isEmpty {
            items.append(URLQueryItem(name: "login_hint", value: loginHint))
        }
        components.queryItems = items + callback.queryItems
        guard let path = components.string else { throw Failure.invalidURL }
        let reply: GDriveOAuthStartResponse = try await client.gdriveSend(client.request(path, method: "GET", body: nil, timeout: 15))
        try await callback.validate(url: reply.url, redirectUri: reply.redirectUri, on: client)
        return reply
    }

    func gdriveToggle(id: String, enabled: Bool? = nil) async throws -> GDriveAccount {
        let path = try Self.gdriveAccountPath(id, suffix: "/toggle")
        let body: Data? = try enabled.map { try JSONSerialization.data(withJSONObject: ["enabled": $0]) }
        return try await gdriveSend(request(path, method: "POST", body: body, timeout: 15))
    }

    func gdriveUpdate(id: String, label: String?, rootFolderId: String??) async throws -> GDriveAccount {
        let path = try Self.gdriveAccountPath(id)
        var payload: [String: Any] = [:]
        if let label { payload["label"] = label }
        if let rootFolderId {
            payload["root_folder_id"] = rootFolderId ?? NSNull()
        }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await gdriveSend(request(path, method: "PATCH", body: body, timeout: 15))
    }

    func gdriveDelete(id: String) async throws -> GDriveDeleteResponse {
        let path = try Self.gdriveAccountPath(id)
        return try await gdriveSend(request(path, method: "DELETE", body: nil, timeout: 15))
    }

    func gdriveUpdateGrants(id: String, grants: [String: GDriveAccess]) async throws -> GDriveAccount {
        let path = try Self.gdriveAccountPath(id, suffix: "/grants")
        let encoded = grants.mapValues(\.rawValue)
        let body = try JSONSerialization.data(withJSONObject: ["grants": encoded])
        return try await gdriveSend(request(path, method: "PUT", body: body, timeout: 15))
    }

    func gdriveTest(id: String) async throws -> GDriveTestResponse {
        let path = try Self.gdriveAccountPath(id, suffix: "/test")
        return try await gdriveSend(request(path, method: "POST", body: nil, timeout: 25))
    }

    /// Uses explicit `CodingKeys` (without `.convertFromSnakeCase`) so bot names containing
    /// underscores in `grants` dictionaries are preserved verbatim.
    private func gdriveSend<T: Decodable>(_ request: URLRequest) async throws -> T {
        let (data, status) = try await raw(request)
        guard (200..<300).contains(status) else {
            throw Self.failure(status: status, body: data)
        }
        let decoder = JSONDecoder()
        return try decoder.decode(T.self, from: data.isEmpty ? Data("{}".utf8) : data)
    }

    static func gdriveAccountPath(_ id: String, suffix: String = "") throws -> String {
        guard !id.isEmpty, id.utf8.count <= 64,
              id.utf8.allSatisfy({
                  (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 95 || $0 == 45
              }) else {
            throw Failure.invalidURL
        }
        return "/api/integrations/gdrive/accounts/\(id)\(suffix)"
    }
}
