import Foundation

/// Which repositories a bot may use through one GitHub account. An empty `selected` list means none.
public enum MobileIntegrationRepoScope: String, Codable, Sendable {
    case selected
    case all

    /// A scope this app does not know is treated as the narrow one.
    public init(wireValue: String?) {
        self = wireValue?.lowercased() == "all" ? .all : .selected
    }
}

/// One repository a bot is allowed to use. GitHub's number stays the same when the repository is renamed.
public struct AllowedRepo: Codable, Equatable, Hashable, Identifiable, Sendable {
    public let id: Int64
    public let fullName: String

    public init(id: Int64, fullName: String) {
        self.id = id
        self.fullName = fullName
    }

    enum CodingKeys: String, CodingKey {
        case id
        case fullName = "full_name"
    }
}

/// How a GitHub account signed in.
public enum GitHubAuthKind: String, Codable, Sendable {
    case app
    case pat

    public var labelKey: String {
        switch self {
        case .app: "GitHub App"
        case .pat: "Access token"
        }
    }

    /// Where the person can also revoke the sign-in at GitHub, which this server cannot do for them.
    public var revokeURL: URL {
        switch self {
        case .app: URL(string: "https://github.com/settings/apps/authorizations")!
        case .pat: URL(string: "https://github.com/settings/personal-access-tokens")!
        }
    }
}

/// Only GitHub's own secure pages may be opened from what a server sent.
public enum GitHubLink {
    public static func validated(_ text: String?) -> URL? {
        guard let text, let url = URL(string: text), url.scheme?.lowercased() == "https",
              url.host()?.lowercased() == "github.com", url.user() == nil, url.port == nil
        else { return nil }
        return url
    }
}

/// One sign-in with a code typed at GitHub.
public struct GitHubDeviceAttempt: Decodable, Equatable, Sendable {
    public enum State: String, Sendable {
        case pending
        case connected
        case needsInstall = "needs_install"
        case denied
        case expired
        case failed
    }

    public let attemptID: String
    public let state: State
    public let userCode: String
    public let verificationURI: String
    public let expiresAtMs: Int64
    public let intervalMs: Int64
    public let accountID: String?
    public let error: String?

    public init(
        attemptID: String,
        state: State,
        userCode: String,
        verificationURI: String = "https://github.com/login/device",
        expiresAtMs: Int64,
        intervalMs: Int64 = 5_000,
        accountID: String? = nil,
        error: String? = nil
    ) {
        self.attemptID = attemptID
        self.state = state
        self.userCode = userCode
        self.verificationURI = verificationURI
        self.expiresAtMs = expiresAtMs
        self.intervalMs = intervalMs
        self.accountID = accountID
        self.error = error
    }

    public init(from decoder: any Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        attemptID = try values.decode(String.self, forKey: .attemptID)
        state = try State(rawValue: values.decode(String.self, forKey: .state)) ?? .failed
        userCode = try values.decodeIfPresent(String.self, forKey: .userCode) ?? ""
        verificationURI = try values.decodeIfPresent(String.self, forKey: .verificationURI) ?? ""
        expiresAtMs = try values.decodeIfPresent(Int64.self, forKey: .expiresAtMs) ?? 0
        intervalMs = try values.decodeIfPresent(Int64.self, forKey: .intervalMs) ?? 5_000
        accountID = try values.decodeIfPresent(String.self, forKey: .accountID)
        error = try values.decodeIfPresent(String.self, forKey: .error)
    }

    public var verificationURL: URL? { GitHubLink.validated(verificationURI) }

    /// How long to wait before asking the server again.
    public var pollDelay: Duration { .milliseconds(min(max(intervalMs, 1_000), 60_000)) }

    enum CodingKeys: String, CodingKey {
        case state, error
        case attemptID = "attempt_id"
        case userCode = "user_code"
        case verificationURI = "verification_uri"
        case expiresAtMs = "expires_at_ms"
        case intervalMs = "interval_ms"
        case accountID = "account_id"
    }
}

public struct GitHubRepository: Decodable, Equatable, Hashable, Identifiable, Sendable {
    public let id: Int64
    public let fullName: String
    public let isPrivate: Bool

    public init(id: Int64, fullName: String, isPrivate: Bool) {
        self.id = id
        self.fullName = fullName
        self.isPrivate = isPrivate
    }

    enum CodingKeys: String, CodingKey {
        case id
        case fullName = "full_name"
        case isPrivate = "private"
    }
}

public struct GitHubRepoListing: Decodable, Equatable, Sendable {
    public let repos: [GitHubRepository]
    public let truncated: Bool

    public init(repos: [GitHubRepository], truncated: Bool = false) {
        self.repos = repos
        self.truncated = truncated
    }

    public init(from decoder: any Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        repos = try values.decodeIfPresent([GitHubRepository].self, forKey: .repos) ?? []
        truncated = try values.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
    }

    enum CodingKeys: String, CodingKey { case repos, truncated }
}

/// What a person chose in the repository picker.
public enum GitHubRepoChoice: Equatable, Sendable {
    case all
    case selected([String])

    /// The names the server expects. `*` means every repository the account can use.
    public var wireValue: [String] {
        switch self {
        case .all: ["*"]
        case .selected(let names): names
        }
    }
}

public struct GitHubDisconnectReply: Decodable, Equatable, Sendable {
    public let deleted: Bool
    public let id: String?
    public let revokeURL: String?

    public init(deleted: Bool, id: String? = nil, revokeURL: String? = nil) {
        self.deleted = deleted
        self.id = id
        self.revokeURL = revokeURL
    }

    enum CodingKeys: String, CodingKey {
        case deleted, id
        case revokeURL = "revoke_url"
    }
}

public enum GitHubDraftAction: String, Sendable {
    case comment
    case reviewReply = "review_reply"
    case reviewComment = "review_comment"
    case issueCreate = "issue_create"
    case prCreate = "pr_create"
    /// Newer than this app. It is shown, and can only be rejected here.
    case unsupported

    public var labelKey: String {
        switch self {
        case .comment: "Comment"
        case .reviewReply: "Reply to a review comment"
        case .reviewComment: "Review comment"
        case .issueCreate: "New issue"
        case .prCreate: "New pull request"
        case .unsupported: "GitHub action"
        }
    }

    public var approveKey: String {
        switch self {
        case .comment, .reviewComment: "Post comment"
        case .reviewReply: "Post reply"
        case .issueCreate: "Create issue"
        case .prCreate: "Create pull request"
        case .unsupported: "Approve"
        }
    }
}

public enum GitHubDraftStatus: String, Sendable {
    case pending, approved, sending, sent, rejected, failed
    /// GitHub may or may not have accepted it. Also used for a state newer than this app.
    case unknown

    public var labelKey: String {
        switch self {
        case .pending: "Waiting for approval"
        case .approved: "Approved"
        case .sending: "Sending…"
        case .sent: "Posted on GitHub"
        case .rejected: "Rejected"
        case .failed: "Not posted"
        case .unknown: "Check on GitHub"
        }
    }

    /// The server is still working on it.
    public var isInFlight: Bool { self == .approved || self == .sending }

    /// Nothing changes this draft any more.
    public var isFinal: Bool { self == .sent || self == .rejected || self == .failed }
}

/// Something a bot wants to post on GitHub. Nothing is posted before a person approves it.
public struct GitHubDraft: Decodable, Equatable, Identifiable, Sendable {
    public let id: String
    public let accountID: String
    public let accountLogin: String
    public let botName: String
    public let repoID: Int64
    public let repoFullName: String
    public let repoPrivate: Bool
    public let action: GitHubDraftAction
    public let number: Int64?
    public let replyTo: Int64?
    public let title: String?
    public let body: String
    public let base: String?
    public let head: String?
    /// Ties an approval to the exact text the person saw.
    public let payloadDigest: String
    public let expectedHeadSHA: String?
    public let cardID: Int64?
    public let status: GitHubDraftStatus
    public let providerID: String?
    public let providerURL: String?
    public let decidedBy: String?
    public let error: String?
    public let createdMs: Int64
    public let updatedMs: Int64

    public init(from decoder: any Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        id = try values.decode(String.self, forKey: .id)
        accountID = try values.decode(String.self, forKey: .accountID)
        accountLogin = try values.decodeIfPresent(String.self, forKey: .accountLogin) ?? ""
        botName = try values.decodeIfPresent(String.self, forKey: .botName) ?? ""
        repoID = try values.decodeIfPresent(Int64.self, forKey: .repoID) ?? 0
        repoFullName = try values.decode(String.self, forKey: .repoFullName)
        // Never call a repository private without knowing it: the person decides by who can read the post.
        repoPrivate = try values.decodeIfPresent(Bool.self, forKey: .repoPrivate) ?? false
        action = try GitHubDraftAction(rawValue: values.decode(String.self, forKey: .action)) ?? .unsupported
        number = try values.decodeIfPresent(Int64.self, forKey: .number)
        replyTo = try values.decodeIfPresent(Int64.self, forKey: .replyTo)
        title = try values.decodeIfPresent(String.self, forKey: .title)
        body = try values.decodeIfPresent(String.self, forKey: .body) ?? ""
        base = try values.decodeIfPresent(String.self, forKey: .base)
        head = try values.decodeIfPresent(String.self, forKey: .head)
        payloadDigest = try values.decode(String.self, forKey: .payloadDigest)
        expectedHeadSHA = try values.decodeIfPresent(String.self, forKey: .expectedHeadSHA)
        cardID = try values.decodeIfPresent(Int64.self, forKey: .cardID)
        status = try GitHubDraftStatus(rawValue: values.decode(String.self, forKey: .status)) ?? .unknown
        providerID = try values.decodeIfPresent(String.self, forKey: .providerID)
        providerURL = try values.decodeIfPresent(String.self, forKey: .providerURL)
        decidedBy = try values.decodeIfPresent(String.self, forKey: .decidedBy)
        error = try values.decodeIfPresent(String.self, forKey: .error)
        createdMs = try values.decodeIfPresent(Int64.self, forKey: .createdMs) ?? 0
        updatedMs = try values.decodeIfPresent(Int64.self, forKey: .updatedMs) ?? 0
    }

    enum CodingKeys: String, CodingKey {
        case id, action, number, title, body, base, head, status, error
        case accountID = "account_id"
        case accountLogin = "account_login"
        case botName = "bot_name"
        case repoID = "repo_id"
        case repoFullName = "repo_full_name"
        case repoPrivate = "repo_private"
        case replyTo = "reply_to"
        case payloadDigest = "payload_digest"
        case expectedHeadSHA = "expected_head_sha"
        case cardID = "card_id"
        case providerID = "provider_id"
        case providerURL = "provider_url"
        case decidedBy = "decided_by"
        case createdMs = "created_ms"
        case updatedMs = "updated_ms"
    }

    public var canApprove: Bool { status == .pending && action != .unsupported }
    /// The server also takes this for an unknown outcome, once the person looked on GitHub.
    public var canReject: Bool { status == .pending || status == .unknown }
    public var postedURL: URL? { GitHubLink.validated(providerURL) }
    public var shortHeadSHA: String? { expectedHeadSHA.map { String($0.prefix(7)) } }

    /// `owner/repo#12`, or the repository alone for something new.
    public var target: String { number.map { "\(repoFullName)#\($0)" } ?? repoFullName }

    /// The body to send with an approval: nil when the person left the text alone.
    public func editedBody(_ text: String) -> String? { text == body ? nil : text }
}

public struct GitHubDraftListing: Decodable, Sendable {
    public let drafts: [GitHubDraft]
}

/// What a GitHub draft card in a chat says, to find the server's draft behind it. The server writes
/// `from: Posts as @login` and `to: owner/repo (private), comment on #12 "Title"`.
/// A part that is missing or worded differently excludes nothing.
public struct GitHubDraftCardText: Equatable, Sendable {
    let botName: String?
    let login: String?
    let repoFullName: String?
    /// What follows the repository, only in the server's wording: `comment on #12 "Title"`.
    let target: String?
    let body: String

    public init(botName: String?, from: String?, to: String?, body: String) {
        self.botName = botName.flatMap { $0.isEmpty ? nil : $0 }
        self.body = body.trimmingCharacters(in: .whitespacesAndNewlines)
        let sender = "Posts as @"
        login = from.flatMap { $0.hasPrefix(sender) && $0.count > sender.count ? String($0.dropFirst(sender.count)) : nil }
        let to = to ?? ""
        let repo = to.prefix { !$0.isWhitespace && $0 != "," && $0 != "#" }
        let parts = repo.split(separator: "/", omittingEmptySubsequences: false)
        repoFullName = parts.count == 2 && parts.allSatisfy { !$0.isEmpty } ? String(repo) : nil
        let rest = to.range(of: "), ").map { String(to[$0.upperBound...]) }
        target = rest.flatMap { rest in Self.openings.contains { rest.hasPrefix($0) } ? rest : nil }
    }

    private static let openings = [
        "comment on #", "reply to review comment ", "review comment on PR #", "new issue \"", "new pull request \"",
    ]

    /// How the server starts the target of this draft. Nil for an action newer than this app.
    private static func opening(of draft: GitHubDraft) -> String? {
        let number = draft.number ?? 0
        let title = draft.title ?? ""
        return switch draft.action {
        case .comment: "comment on #\(number) \""
        case .reviewReply: "reply to review comment \(draft.replyTo ?? 0) on PR #\(number) \""
        case .reviewComment: "review comment on PR #\(number) \""
        case .issueCreate: "new issue \"\(title)\""
        case .prCreate: "new pull request \"\(title)\""
        case .unsupported: nil
        }
    }

    private func describes(_ draft: GitHubDraft) -> Bool {
        func same(_ said: String?, _ actual: String) -> Bool {
            said.map { $0.caseInsensitiveCompare(actual) == .orderedSame } ?? true
        }
        guard draft.body.trimmingCharacters(in: .whitespacesAndNewlines) == body,
              same(botName, draft.botName), same(repoFullName, draft.repoFullName), same(login, draft.accountLogin)
        else { return false }
        guard let target, let opening = Self.opening(of: draft) else { return true }
        return target.hasPrefix(opening)
    }

    /// The draft this card is about. One that is still open comes before a finished one with the same text,
    /// and then the newest.
    public func match(in drafts: [GitHubDraft]) -> GitHubDraft? {
        drafts.filter(describes).max { lhs, rhs in
            if lhs.status.isFinal != rhs.status.isFinal { return lhs.status.isFinal }
            return lhs.createdMs < rhs.createdMs
        }
    }
}

/// What is ticked in the repository picker. Saved repositories stay ticked and visible even when GitHub
/// does not list them now, so opening and saving the picker never drops one silently.
public struct GitHubRepoSelection: Equatable, Sendable {
    public struct Row: Equatable, Identifiable, Sendable {
        public let id: Int64
        public let fullName: String
        /// Nil when GitHub does not list this saved repository now.
        public let isPrivate: Bool?
    }

    public var scope: MobileIntegrationRepoScope
    public private(set) var selectedIDs: Set<Int64>
    private let saved: [AllowedRepo]

    public init(grant: MobileIntegrationBotGrant) {
        scope = grant.repoScope
        saved = grant.repos
        selectedIDs = Set(grant.repos.map(\.id))
    }

    public func contains(_ id: Int64) -> Bool { selectedIDs.contains(id) }

    public mutating func toggle(_ id: Int64) {
        if selectedIDs.remove(id) == nil { selectedIDs.insert(id) }
    }

    /// Every repository to show: the listed ones and the saved ones GitHub left out, by name.
    public func rows(in repos: [GitHubRepository], query: String = "") -> [Row] {
        let listed = Set(repos.map(\.id))
        let all = repos.map { Row(id: $0.id, fullName: $0.fullName, isPrivate: $0.isPrivate) }
            + saved.filter { !listed.contains($0.id) }.map { Row(id: $0.id, fullName: $0.fullName, isPrivate: nil) }
        let query = query.trimmingCharacters(in: .whitespacesAndNewlines)
        return all
            .filter { query.isEmpty || $0.fullName.localizedCaseInsensitiveContains(query) }
            .sorted { $0.fullName.localizedCaseInsensitiveCompare($1.fullName) == .orderedAscending }
    }

    /// What to save, or nil while nothing is chosen.
    public func choice(in repos: [GitHubRepository]) -> GitHubRepoChoice? {
        if scope == .all { return .all }
        let names = rows(in: repos).filter { selectedIDs.contains($0.id) }.map(\.fullName)
        return names.isEmpty ? nil : .selected(names)
    }
}
