import Foundation

/// A configured Gmail account available for sending an email draft suggestion.
public struct EmailDraftAccount: Codable, Sendable, Equatable, Identifiable, Hashable {
    public let id: String
    public let email: String
    public let label: String

    public init(id: String, email: String, label: String) {
        self.id = id
        self.email = email
        self.label = label
    }

    public var displayName: String {
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedLabel.isEmpty || trimmedLabel.caseInsensitiveCompare(email) == .orderedSame {
            return email
        }
        return "\(trimmedLabel) (\(email))"
    }
}

public extension Collection where Element == EmailDraftAccount {
    /// Selects the default Gmail account ID to pre-select in the From picker:
    /// explicit `preferredAccountId` -> `preferredFrom` -> `draftFrom` -> `verifiedFrom` -> first account.
    func preferredAccountID(
        preferredAccountId: String? = nil,
        preferredFrom: String? = nil,
        draftFrom: String? = nil,
        verifiedFrom: String? = nil
    ) -> String? {
        if let id = preferredAccountId?.trimmingCharacters(in: .whitespacesAndNewlines),
           !id.isEmpty,
           let matched = first(where: { $0.id == id }) {
            return matched.id
        }
        for candidate in [preferredFrom, draftFrom, verifiedFrom] {
            if let raw = candidate?.trimmingCharacters(in: .whitespacesAndNewlines),
               !raw.isEmpty,
               let matched = first(where: {
                   $0.id == raw || $0.email.caseInsensitiveCompare(raw) == .orderedSame
               }) {
                return matched.id
            }
        }
        return first?.id
    }
}

/// Editable fields (`to`, `subject`, `body`, and optional `from`) of an email draft suggestion.
public struct EmailDraftPayload: Codable, Sendable, Equatable, Hashable {
    public let to: String
    public let subject: String
    public let body: String
    public let from: String?

    public init(to: String, subject: String, body: String, from: String? = nil) {
        self.to = to
        self.subject = subject
        self.body = body
        self.from = from
    }

    public var recipients: [String] {
        Self.parseRecipients(to)
    }

    /// Splits comma-, semicolon-, or newline-separated addresses into trimmed recipients.
    public static func parseRecipients(_ text: String) -> [String] {
        text
            .components(separatedBy: CharacterSet(charactersIn: ",;\n\r"))
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }
}

/// Request body for `POST .../email-drafts/{message}/send`.
public struct EmailDraftSendRequest: Codable, Sendable, Equatable {
    public let revision: Int64
    public var accountId: String?
    public var to: [String]?
    public var subject: String?
    public var body: String?

    public enum CodingKeys: String, CodingKey {
        case revision
        case accountId = "account_id"
        case to
        case subject
        case body
    }

    public init(
        revision: Int64,
        accountId: String? = nil,
        to: [String]? = nil,
        subject: String? = nil,
        body: String? = nil
    ) {
        self.revision = revision
        self.accountId = accountId
        self.to = to
        self.subject = subject
        self.body = body
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        revision = try c.decodeWire(Int64.self, "revision")
        accountId = try c.decodeWireIfPresent(String.self, "account_id")
        to = try c.decodeWireIfPresent([String].self, "to")
        subject = try c.decodeWireIfPresent(String.self, "subject")
        body = try c.decodeWireIfPresent(String.self, "body")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(revision, forKey: .revision)
        if let accountId { try c.encode(accountId, forKey: .accountId) }
        if let to { try c.encode(to, forKey: .to) }
        if let subject { try c.encode(subject, forKey: .subject) }
        if let body { try c.encode(body, forKey: .body) }
    }
}

/// Request body for `POST .../email-drafts/{message}/dismiss`.
public struct EmailDraftDismissRequest: Codable, Sendable, Equatable {
    public let revision: Int64

    public init(revision: Int64) {
        self.revision = revision
    }
}
