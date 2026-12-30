import Foundation

/// Signing in to GitHub, its repositories, and what bots want to post there.
/// Separate from `IntegrationsBackendProtocol`, like WhatsApp: only GitHub has these.
public protocol GitHubIntegrationsBackend: Sendable {
    func startGitHubDevice(label: String) async throws -> GitHubDeviceAttempt
    func pollGitHubDevice(attemptID: String) async throws -> GitHubDeviceAttempt
    func cancelGitHubDevice(attemptID: String) async throws
    /// Returns the login of the connected account. The token itself is never sent back.
    func connectGitHubPAT(token: String, label: String?, accountID: String?) async throws -> String
    /// Asks GitHub again and saves the account's state. Returns whether the account may use any repository now.
    func checkGitHubRepositories(accountID: String) async throws -> Bool
    func listGitHubRepos(accountID: String) async throws -> GitHubRepoListing
    /// `repos` nil keeps the list that is saved.
    func setGitHubGrant(
        accountID: String, botName: String, access: MobileIntegrationAccess, repos: GitHubRepoChoice?
    ) async throws
    func disconnectGitHub(accountID: String) async throws -> GitHubDisconnectReply
    func listGitHubDrafts(accountID: String?, botName: String?, status: String?) async throws -> [GitHubDraft]
    func approveGitHubDraft(id: String, payloadDigest: String, body: String?) async throws -> GitHubDraft
    func rejectGitHubDraft(id: String, reason: String?) async throws -> GitHubDraft
}

/// The request bodies, shared by the clients on the phone and the Mac.
public enum GitHubRequestBody {
    public struct Device: Encodable, Sendable { let label: String }

    public struct Token: Encodable, Sendable {
        let label: String?
        let token: String
        let accountID: String?
        enum CodingKeys: String, CodingKey {
            case label, token
            case accountID = "account_id"
        }
    }

    /// `repos` is left out when nil, which keeps the saved list.
    public struct Grant: Encodable, Equatable, Sendable {
        public let access: String
        public let repos: [String]?

        public init(access: String, repos: [String]? = nil) {
            self.access = access
            self.repos = repos
        }
    }

    public struct Grants: Encodable, Sendable { let grants: [String: Grant] }

    public struct Approval: Encodable, Sendable {
        let payloadDigest: String
        let body: String?
        enum CodingKeys: String, CodingKey {
            case body
            case payloadDigest = "payload_digest"
        }
    }

    public struct Rejection: Encodable, Sendable { let reason: String? }

    public static func device(label: String) throws -> Data { try encode(Device(label: label)) }

    public static func token(_ token: String, label: String?, accountID: String?) throws -> Data {
        try encode(Token(label: trimmed(label), token: token, accountID: trimmed(accountID)))
    }

    public static func grants(_ grants: [String: Grant]) throws -> Data { try encode(Grants(grants: grants)) }

    public static func approval(payloadDigest: String, body: String?) throws -> Data {
        try encode(Approval(payloadDigest: payloadDigest, body: body))
    }

    public static func rejection(reason: String?) throws -> Data { try encode(Rejection(reason: trimmed(reason))) }

    private static func encode(_ value: some Encodable) throws -> Data { try JSONEncoder().encode(value) }

    private static func trimmed(_ text: String?) -> String? {
        guard let text = text?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty else { return nil }
        return text
    }
}

extension SwarmHubIntegrationsClient: GitHubIntegrationsBackend {
    private static var gitHubRoot: String { "/api/integrations/github" }

    private struct AccountReply: Decodable { let login: String }

    private struct CheckReply: Decodable {
        let ok: Bool?
        let status: String?
        let lastError: String?
        enum CodingKeys: String, CodingKey {
            case ok, status
            case lastError = "last_error"
        }
    }

    private func gitHubPath(account id: String, _ suffix: String = "") throws -> String {
        let id = try Self.validatedAccountID(id)
        return "\(Self.gitHubRoot)/accounts/\(id)\(suffix)"
    }

    private func gitHubPath(device id: String) throws -> String {
        let id = try Self.validatedAccountID(id)
        return "\(Self.gitHubRoot)/device/\(id)"
    }

    private func gitHubPath(draft id: String, _ suffix: String) throws -> String {
        let id = try Self.validatedAccountID(id)
        return "\(Self.gitHubRoot)/drafts/\(id)\(suffix)"
    }

    private func gitHubReply<Reply: Decodable>(
        _ method: SwarmHubHTTPMethod, _ path: String, body: Data? = nil, timeout: TimeInterval = 15
    ) async throws -> Reply {
        let response = try await transport.execute(
            SwarmHubEndpoint(method: method, path: path, body: body, timeout: timeout)
        )
        return try JSONDecoder().decode(Reply.self, from: response.data)
    }

    public func startGitHubDevice(label: String) async throws -> GitHubDeviceAttempt {
        try await gitHubReply(
            .post, "\(Self.gitHubRoot)/device/start", body: GitHubRequestBody.device(label: label), timeout: 30
        )
    }

    public func pollGitHubDevice(attemptID: String) async throws -> GitHubDeviceAttempt {
        try await gitHubReply(.get, gitHubPath(device: attemptID), timeout: 30)
    }

    public func cancelGitHubDevice(attemptID: String) async throws {
        let path = try gitHubPath(device: attemptID)
        _ = try await transport.execute(SwarmHubEndpoint(method: .delete, path: path, timeout: 15))
    }

    public func connectGitHubPAT(token: String, label: String?, accountID: String?) async throws -> String {
        let reply: AccountReply = try await gitHubReply(
            .post, "\(Self.gitHubRoot)/accounts/pat",
            body: GitHubRequestBody.token(token, label: label, accountID: accountID), timeout: 30
        )
        return reply.login
    }

    public func checkGitHubRepositories(accountID: String) async throws -> Bool {
        let reply: CheckReply = try await gitHubReply(.post, gitHubPath(account: accountID, "/test"), timeout: 30)
        guard reply.ok == true else {
            let reason = reply.lastError.flatMap { $0.isEmpty ? nil : $0 }
            throw IntegrationsAPIError.serverError(reason ?? SwarmHubL10n.tr("Connection test failed"))
        }
        return reply.status == "connected"
    }

    public func listGitHubRepos(accountID: String) async throws -> GitHubRepoListing {
        try await gitHubReply(.get, gitHubPath(account: accountID, "/repos"), timeout: 45)
    }

    public func setGitHubGrant(
        accountID: String, botName: String, access: MobileIntegrationAccess, repos: GitHubRepoChoice?
    ) async throws {
        try await putGitHubGrants(
            accountID: accountID,
            [botName: GitHubRequestBody.Grant(access: access.rawValue, repos: repos?.wireValue)]
        )
    }

    /// Changes several bots at once. A bot whose `repos` is nil keeps its list.
    func putGitHubGrants(accountID: String, _ grants: [String: GitHubRequestBody.Grant]) async throws {
        let path = try gitHubPath(account: accountID, "/grants")
        let body = try GitHubRequestBody.grants(grants)
        _ = try await transport.execute(SwarmHubEndpoint(method: .put, path: path, body: body, timeout: 30))
    }

    public func disconnectGitHub(accountID: String) async throws -> GitHubDisconnectReply {
        try await gitHubReply(.delete, gitHubPath(account: accountID), timeout: 30)
    }

    public func listGitHubDrafts(accountID: String?, botName: String?, status: String?) async throws -> [GitHubDraft] {
        var components = URLComponents()
        components.path = "\(Self.gitHubRoot)/drafts"
        let items = [("account_id", accountID), ("bot_name", botName), ("status", status)]
            .compactMap { name, value in value.map { URLQueryItem(name: name, value: $0) } }
        if !items.isEmpty { components.queryItems = items }
        guard let path = components.string else { throw IntegrationsAPIError.invalidAccountID }
        let listing: GitHubDraftListing = try await gitHubReply(.get, path)
        return listing.drafts
    }

    public func approveGitHubDraft(id: String, payloadDigest: String, body: String?) async throws -> GitHubDraft {
        try await gitHubReply(
            .post, gitHubPath(draft: id, "/approve"),
            body: GitHubRequestBody.approval(payloadDigest: payloadDigest, body: body), timeout: 60
        )
    }

    public func rejectGitHubDraft(id: String, reason: String?) async throws -> GitHubDraft {
        try await gitHubReply(
            .post, gitHubPath(draft: id, "/reject"),
            body: GitHubRequestBody.rejection(reason: reason)
        )
    }
}
