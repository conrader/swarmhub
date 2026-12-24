import Foundation

enum HerdrGmail {
    enum Access: String, CaseIterable, Codable, Identifiable, Sendable {
        case none
        case read
        case draftOnly = "draft_only"
        case sendOnly = "send_only"
        case readDraft = "read_draft"
        case readSend = "read_send"

        var id: String { rawValue }

        var label: String {
            switch self {
            case .none: "Off"
            case .read: "Read"
            case .draftOnly: "Draft only"
            case .sendOnly: "Send only"
            case .readDraft: "Read & Draft"
            case .readSend: "Read & Send"
            }
        }
    }

    /// Sets all bots currently at `.none` to `.draftOnly`, preserving existing higher grants.
    static func bulkDraftOnlyUpdates(
        bots: [String],
        currentAccess: (String) -> IntegrationAccess
    ) -> [(botName: String, access: Access)] {
        bots.compactMap { bot in
            currentAccess(bot) == .none ? (botName: bot, access: .draftOnly) : nil
        }
    }

    /// Sets all bots without inbox read access (`.none` or `.draftOnly`) to `.sendOnly`,
    /// preserving bots that already have `.read`, `.sendOnly`, `.readDraft`, or `.readSend`.
    static func bulkSendOnlyUpdates(
        bots: [String],
        currentAccess: (String) -> IntegrationAccess
    ) -> [(botName: String, access: Access)] {
        bots.compactMap { bot in
            let current = currentAccess(bot)
            return (current == .none || current == .draftOnly) ? (botName: bot, access: .sendOnly) : nil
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
            canSend ? "Read & Send" : "Read-only"
        }

        func access(for botName: String) -> Access {
            grants.first { $0.botName.caseInsensitiveCompare(botName) == .orderedSame }?.access ?? .none
        }
    }

    struct Listing: Decodable, Equatable, Sendable {
        let oauthConfigured: Bool
        let oauthMode: String?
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

    enum AuthorizationError: Error, Equatable {
        case invalidLink
        case callbackPort
    }

    // Match the workspace's authorization endpoint, loopback callback and requested
    // grant. URLComponents leaves form-encoded spaces as "+" in query values.
    static func authorizationURL(
        _ reply: OAuthStart, localPort: Int, send: Bool = true,
        brokerOrigin: String = ProcessInfo.processInfo.environment["SWARMHUB_GOOGLE_OAUTH_BROKER_URL"] ?? "https://oauth.swarmhub.org"
    ) throws -> URL {
        guard let parts = URLComponents(string: reply.url),
              parts.scheme == "https", parts.user == nil, parts.password == nil, parts.fragment == nil,
              let url = parts.url else { throw AuthorizationError.invalidLink }
        let direct = parts.percentEncodedHost == "accounts.google.com" && parts.port == nil
            && parts.percentEncodedPath == "/o/oauth2/v2/auth"
        if !direct {
            guard let broker = URLComponents(string: brokerOrigin.trimmingCharacters(in: .whitespacesAndNewlines)),
                  broker.scheme == "https", let host = broker.percentEncodedHost, !host.isEmpty,
                  broker.user == nil, broker.password == nil, broker.query == nil, broker.fragment == nil,
                  ["", "/"].contains(broker.percentEncodedPath),
                  parts.percentEncodedHost == host, parts.port == broker.port,
                  parts.percentEncodedPath == "/v1/google/oauth/start" else { throw AuthorizationError.invalidLink }
        }
        var values: [String: String] = [:]
        for item in parts.queryItems ?? [] {
            guard let value = item.value, values.updateValue(value, forKey: item.name) == nil else {
                throw AuthorizationError.invalidLink
            }
        }
        let prefix = "https://www.googleapis.com/auth/"
        let expectedSets: [Set<String>] = if send {
            [
                Set([prefix + "gmail.readonly", prefix + "userinfo.email", prefix + "gmail.send"]),
                Set([prefix + "gmail.readonly", prefix + "userinfo.email", prefix + "gmail.send", prefix + "gmail.compose"]),
            ]
        } else {
            [Set([prefix + "gmail.readonly", prefix + "userinfo.email"])]
        }
        guard let scope = values["scope"],
              expectedSets.contains(Set(scope.split(whereSeparator: { $0 == "+" || $0 == " " }).map(String.init))),
              values["response_type"] == "code", values["code_challenge_method"] == "S256",
              direct ? values["client_id"]?.isEmpty == false : values["client_id"] == nil,
              ["state", "code_challenge"].allSatisfy({ values[$0]?.isEmpty == false }),
              let redirect = values["redirect_uri"], redirect == reply.redirectUri else {
            throw AuthorizationError.invalidLink
        }
        try validateCallback(redirect, localPort: localPort)
        return url
    }

    static func validateCallback(_ redirect: String, localPort: Int) throws {
        guard let port = URLComponents(string: redirect)?.port, (1...65535).contains(port),
              redirect == "http://127.0.0.1:\(port)/api/integrations/google/oauth/callback" else {
            throw AuthorizationError.invalidLink
        }
        if localPort != port { throw AuthorizationError.callbackPort }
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

// SSH may forward the workspace to a different port on this Mac.
struct GoogleOAuthCallback {
    let localPort: Int
    let queryItems: [URLQueryItem]

    init(base: URL) throws {
        if let port = base.port {
            localPort = port
        } else {
            switch base.scheme?.lowercased() {
            case "http": localPort = 80
            case "https": localPort = 443
            default: throw HerdrGmail.AuthorizationError.callbackPort
            }
        }
        switch base.host?.lowercased() {
        case "127.0.0.1", "localhost":
            queryItems = [URLQueryItem(name: "callback_port", value: String(localPort))]
        default:
            queryItems = []
        }
    }

    // A GET may have been retried after SSH replaced the original listener.
    func confirmedPort(on client: HerdrClient) async throws -> Int {
        if let prepare = client.prepare, try await prepare() != localPort {
            throw HerdrGmail.AuthorizationError.callbackPort
        }
        return localPort
    }

    func validate(url: String, redirectUri: String, on client: HerdrClient, allowCustomRedirect: Bool = false) async throws {
        guard !queryItems.isEmpty else { return }
        let redirects = URLComponents(string: url)?.queryItems?.filter { $0.name == "redirect_uri" }
        guard redirects?.count == 1, redirects?.first?.value == redirectUri else {
            throw HerdrGmail.AuthorizationError.invalidLink
        }
        let port = try await confirmedPort(on: client)
        if allowCustomRedirect {
            // Validate the shared loopback port when used, while still allowing an
            // explicitly configured SWARMHUB_GCAL_REDIRECT_URI (http/https).
            if let callbackPort = URLComponents(string: redirectUri)?.port,
               redirectUri == "http://127.0.0.1:\(callbackPort)/api/integrations/google/oauth/callback" {
                if port != callbackPort { throw HerdrGmail.AuthorizationError.callbackPort }
                return
            }
            guard let parsed = URLComponents(string: redirectUri),
                  let scheme = parsed.scheme?.lowercased(),
                  scheme == "http" || scheme == "https",
                  let host = parsed.host, !host.isEmpty else {
                throw HerdrGmail.AuthorizationError.invalidLink
            }
            return
        }
        try HerdrGmail.validateCallback(redirectUri, localPort: port)
    }
}

extension HerdrClient {
    func gmailAccounts() async throws -> HerdrGmail.Listing {
        try await get("/api/integrations/gmail/accounts", timeout: 10)
    }

    func gmailOAuthStart(label: String, send: Bool = true, accountID: String? = nil, loginHint: String? = nil) async throws -> URL {
        let client = try sshTunnelClient?(session) ?? self
        let callback = try await GoogleOAuthCallback(base: client.connectedBaseURL())
        var components = URLComponents()
        components.path = "/api/integrations/gmail/oauth/start"
        var items = [
            URLQueryItem(name: "label", value: label.trimmingCharacters(in: .whitespacesAndNewlines)),
            URLQueryItem(name: "send", value: send ? "1" : "0"),
        ]
        if let accountID = accountID?.trimmingCharacters(in: .whitespacesAndNewlines), !accountID.isEmpty {
            items.append(URLQueryItem(name: "account_id", value: accountID))
        }
        if let loginHint = loginHint?.trimmingCharacters(in: .whitespacesAndNewlines), !loginHint.isEmpty {
            items.append(URLQueryItem(name: "login_hint", value: loginHint))
        }
        components.queryItems = items + callback.queryItems
        guard let path = components.string else { throw Failure.invalidURL }
        let reply: HerdrGmail.OAuthStart = try await client.get(path, timeout: 10)
        return try await HerdrGmail.authorizationURL(reply, localPort: callback.confirmedPort(on: client), send: send)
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
