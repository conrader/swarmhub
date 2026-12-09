import Foundation

enum HerdrGmail {
    enum Access: String, CaseIterable, Codable, Identifiable, Sendable {
        case none
        case read
        case readDraft = "read_draft"

        var id: String { rawValue }

        var label: String {
            switch self {
            case .none: "Off"
            case .read: "Read & Search"
            case .readDraft: "Read & Draft"
            }
        }
    }

    struct BotGrant: Decodable, Equatable, Identifiable, Sendable {
        let botName: String
        let access: Access

        var id: String { botName }
    }

    struct Account: Decodable, Equatable, Identifiable, Sendable {
        let id: String
        let email: String
        let label: String
        let scopes: String
        let canSend: Bool
        let enabled: Bool
        let lastHistoryId: String?
        let lastSyncMs: Int64?
        let lastError: String?
        let createdMs: Int64
        let updatedMs: Int64
        let grants: [BotGrant]

        var scopeBadge: String {
            canSend ? "Read + Send" : "Read-only"
        }

        func access(for botName: String) -> Access {
            grants.first { $0.botName.caseInsensitiveCompare(botName) == .orderedSame }?.access ?? .none
        }
    }

    struct Listing: Decodable, Equatable, Sendable {
        let oauthConfigured: Bool
        let vaultConfigured: Bool
        let oauthVaultKey: String
        let redirectUri: String?
        let accounts: [Account]
    }

    struct OAuthStart: Decodable, Sendable {
        let url: String
        let redirectUri: String?
        let scopes: String?
    }

    struct TestResult: Decodable, Equatable, Sendable {
        let ok: Bool
        let email: String?
        let messagesTotal: UInt64?
        let threadsTotal: UInt64?
        let historyId: String?
        let error: String?
    }

    struct DeleteResult: Decodable, Sendable {
        let deleted: Bool
        let id: String
    }

    struct GrantsResult: Decodable, Sendable {
        let accountId: String
        let grants: [BotGrant]
    }

    static func validatedAccountId(_ id: String) throws -> String {
        guard !id.isEmpty, id.utf8.count <= 128,
              id.utf8.allSatisfy({
                  (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95
              }) else {
            throw HerdrClient.Failure.invalidURL
        }
        return id
    }
}

extension HerdrClient {
    func gmailAccounts() async throws -> HerdrGmail.Listing {
        try await get("/api/integrations/gmail/accounts", timeout: 10)
    }

    func gmailOAuthStart(label: String, send: Bool) async throws -> URL {
        var components = URLComponents()
        components.path = "/api/integrations/gmail/oauth/start"
        components.queryItems = [
            URLQueryItem(name: "label", value: label.trimmingCharacters(in: .whitespacesAndNewlines)),
            URLQueryItem(name: "send", value: send ? "1" : "0"),
        ]
        guard let path = components.string else { throw Failure.invalidURL }
        let reply: HerdrGmail.OAuthStart = try await get(path, timeout: 10)
        guard let url = URL(string: reply.url) else { throw Failure.invalidURL }
        return url
    }

    @discardableResult
    func gmailToggleAccount(id: String, enabled: Bool) async throws -> HerdrGmail.Account {
        let safeId = try HerdrGmail.validatedAccountId(id)
        return try await post("/api/integrations/gmail/accounts/\(safeId)/toggle", ["enabled": enabled], timeout: 10)
    }

    func gmailDeleteAccount(id: String) async throws {
        let safeId = try HerdrGmail.validatedAccountId(id)
        let req = try request("/api/integrations/gmail/accounts/\(safeId)", method: "DELETE", body: nil, timeout: 15)
        let _: HerdrGmail.DeleteResult = try await send(req)
    }

    @discardableResult
    func gmailUpdateGrants(accountId: String, grants: [(botName: String, access: HerdrGmail.Access)]) async throws -> HerdrGmail.GrantsResult {
        let safeId = try HerdrGmail.validatedAccountId(accountId)
        let payload: [String: Any] = [
            "grants": grants.map { ["bot_name": $0.botName, "access": $0.access.rawValue] }
        ]
        let body = try JSONSerialization.data(withJSONObject: payload)
        let req = try request("/api/integrations/gmail/accounts/\(safeId)/grants", method: "PUT", body: body, timeout: 10)
        return try await send(req)
    }

    func gmailTestAccount(id: String) async throws -> HerdrGmail.TestResult {
        let safeId = try HerdrGmail.validatedAccountId(id)
        return try await post("/api/integrations/gmail/accounts/\(safeId)/test", [:], timeout: 25)
    }
}
