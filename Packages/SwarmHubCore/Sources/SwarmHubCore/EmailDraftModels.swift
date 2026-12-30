import Foundation

/// The two Gmail actions of an email card.
public enum EmailDraftGmailAction: String, Codable, Sendable, Equatable, CaseIterable {
    case send
    case saveDraft

    /// The end of the card's path on the workspace server.
    public var pathSuffix: String {
        switch self {
        case .send: "/send"
        case .saveDraft: "/save-draft"
        }
    }
}

/// A configured Gmail account available for an email draft suggestion, with what it may do.
public struct EmailDraftAccount: Codable, Sendable, Equatable, Identifiable, Hashable {
    public let id: String
    public let email: String
    public let label: String
    /// `nil` from a server that lists only accounts that can send.
    public let canSend: Bool?
    /// `nil` from a server that cannot save drafts in Gmail.
    public let canDraft: Bool?

    public init(id: String, email: String, label: String, canSend: Bool? = nil, canDraft: Bool? = nil) {
        self.id = id
        self.email = email
        self.label = label
        self.canSend = canSend
        self.canDraft = canDraft
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(String.self, "id")
        email = try c.decodeWire(String.self, "email")
        label = try c.decodeWire(String.self, "label")
        canSend = try c.decodeWireIfPresent(Bool.self, "can_send")
        canDraft = try c.decodeWireIfPresent(Bool.self, "can_draft")
    }

    /// Why the account cannot do this, or `nil` when it can.
    public func blockedReason(for action: EmailDraftGmailAction) -> String? {
        switch action {
        case .send:
            canSend ?? true ? nil : "This Gmail account can only save drafts. Reconnect it to allow Send."
        case .saveDraft:
            switch canDraft {
            case true?: nil
            case false?: "Reconnect this Gmail account to allow saving drafts."
            case nil: "Update this workspace server to save drafts in Gmail."
            }
        }
    }

    public func allows(_ action: EmailDraftGmailAction) -> Bool {
        blockedReason(for: action) == nil
    }

    /// The first reason that one of the two buttons is off.
    public var blockedReason: String? {
        blockedReason(for: .send) ?? blockedReason(for: .saveDraft)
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
    /// Set by the bot and shown on the card. Both Gmail actions keep them.
    public let cc: String?
    public let bcc: String?
    public let inReplyTo: String?
    public let threadId: String?

    public init(
        to: String,
        subject: String,
        body: String,
        from: String? = nil,
        cc: String? = nil,
        bcc: String? = nil,
        inReplyTo: String? = nil,
        threadId: String? = nil
    ) {
        self.to = to
        self.subject = subject
        self.body = body
        self.from = from
        self.cc = cc
        self.bcc = bcc
        self.inReplyTo = inReplyTo
        self.threadId = threadId
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        to = try c.decodeWire(String.self, "to")
        subject = try c.decodeWire(String.self, "subject")
        body = try c.decodeWire(String.self, "body")
        from = try c.decodeWireIfPresent(String.self, "from")
        cc = try c.decodeWireIfPresent(String.self, "cc")
        bcc = try c.decodeWireIfPresent(String.self, "bcc")
        inReplyTo = try c.decodeWireIfPresent(String.self, "in_reply_to")
        threadId = try c.decodeWireIfPresent(String.self, "thread_id")
    }

    public var isReply: Bool { inReplyTo != nil || threadId != nil }

    /// The Cc and Bcc the card shows, to confirm to the server. `nil` when there are none, which an older server needs.
    public var shownCopies: (cc: [String], bcc: [String])? {
        let copies = (cc: Self.parseRecipients(cc ?? ""), bcc: Self.parseRecipients(bcc ?? ""))
        return copies.cc.isEmpty && copies.bcc.isEmpty ? nil : copies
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

/// Request body for `POST .../email-drafts/{message}/send` and `.../save-draft`.
public struct EmailDraftSendRequest: Codable, Sendable, Equatable {
    public let revision: Int64
    public var accountId: String?
    public var to: [String]?
    public var subject: String?
    public var body: String?
    public var cc: [String]?
    public var bcc: [String]?

    public enum CodingKeys: String, CodingKey {
        case revision
        case accountId = "account_id"
        case to
        case cc
        case bcc
        case subject
        case body
    }

    public init(
        revision: Int64,
        accountId: String? = nil,
        to: [String]? = nil,
        subject: String? = nil,
        body: String? = nil,
        cc: [String]? = nil,
        bcc: [String]? = nil
    ) {
        self.cc = cc
        self.bcc = bcc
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
        cc = try c.decodeWireIfPresent([String].self, "cc")
        bcc = try c.decodeWireIfPresent([String].self, "bcc")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(revision, forKey: .revision)
        if let accountId { try c.encode(accountId, forKey: .accountId) }
        if let to { try c.encode(to, forKey: .to) }
        if let subject { try c.encode(subject, forKey: .subject) }
        if let body { try c.encode(body, forKey: .body) }
        if let cc { try c.encode(cc, forKey: .cc) }
        if let bcc { try c.encode(bcc, forKey: .bcc) }
    }
}

/// Request body for `POST .../email-drafts/{message}/dismiss`.
public struct EmailDraftDismissRequest: Codable, Sendable, Equatable {
    public let revision: Int64

    public init(revision: Int64) {
        self.revision = revision
    }
}
