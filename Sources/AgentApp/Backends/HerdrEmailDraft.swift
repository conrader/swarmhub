import Combine
import Foundation

enum HerdrEmailDraft {
    enum State: String, Codable, CaseIterable, Equatable, Hashable, Sendable {
        case suggested
        case reviewed
        case sending
        case sent
        case uncertain
        case saving
        case savedDraft = "saved_draft"
        case dismissed

        var isActionable: Bool {
            self == .suggested || self == .reviewed
        }

        /// Terminal states that resolve a pending draft out of Needs Attention and auto-dismiss the edit sheet.
        var isResolved: Bool {
            self == .sent || self == .savedDraft || self == .dismissed
        }

        var badgeLabel: String {
            switch self {
            case .suggested, .reviewed: "Suggested"
            case .sending: "Sending…"
            case .sent: "Sent"
            case .uncertain: "Unconfirmed — check Gmail Sent"
            case .saving: "Saving…"
            case .savedDraft: "Saved in Gmail"
            case .dismissed: "Dismissed"
            }
        }
    }

    struct Session: Codable, Equatable, Hashable, Sendable {
        let core: String
        let address: String
        let createdMs: UInt64

        init(core: String, address: String, createdMs: UInt64) {
            self.core = core
            self.address = address
            self.createdMs = createdMs
        }

        private enum CodingKeys: String, CodingKey {
            case core
            case address
            case createdMs
            case created_ms
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            core = try c.decode(String.self, forKey: .core)
            address = try c.decode(String.self, forKey: .address)
            if let value = try c.decodeIfPresent(UInt64.self, forKey: .createdMs) {
                createdMs = value
            } else {
                createdMs = try c.decode(UInt64.self, forKey: .created_ms)
            }
        }

        private static let keyAllowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-_."))

        var keyComponent: String {
            let encodedCore = core.addingPercentEncoding(withAllowedCharacters: Self.keyAllowed) ?? core
            let encodedAddress = address.addingPercentEncoding(withAllowedCharacters: Self.keyAllowed) ?? address
            return "\(encodedCore)/\(encodedAddress)/\(createdMs)"
        }

        var workspaceSessionRef: WorkspaceSessionRef {
            WorkspaceSessionRef(core: core, address: address, createdMs: Int64(clamping: createdMs))
        }

        func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: CodingKeys.self)
            try c.encode(core, forKey: .core)
            try c.encode(address, forKey: .address)
            try c.encode(createdMs, forKey: .createdMs)
        }
    }

    typealias Draft = EmailDraftPayload
    typealias Account = EmailDraftAccount

    struct Staged: Decodable, Equatable, Hashable, Sendable {
        let draftId: String?
        let version: Int64?
        let state: String?

        init(draftId: String? = nil, version: Int64? = nil, state: String? = nil) {
            self.draftId = draftId
            self.version = version
            self.state = state
        }

        private enum CodingKeys: String, CodingKey {
            case draftId
            case draft_id
            case version
            case state
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            draftId = (try? c.decodeIfPresent(String.self, forKey: .draftId))
                ?? (try? c.decodeIfPresent(String.self, forKey: .draft_id))
            version = try? c.decodeIfPresent(Int64.self, forKey: .version)
            state = try? c.decodeIfPresent(String.self, forKey: .state)
        }
    }

    struct Suggestion: Decodable, Equatable, Hashable, Sendable {
        let state: State
        let revision: Int64
        let draft: Draft?
        let canStage: Bool?
        let staged: Staged?
        let comms: Bool?
        let verifiedFrom: String?
        let preferredFrom: String?
        let preferredAccountId: String?
        let sentAccount: String?
        let sentAtMs: Int64?
        let sentMessageId: String?
        let gmailAccounts: [Account]
        let savedAccount: String?
        let savedAtMs: Int64?

        init(
            state: State,
            revision: Int64,
            draft: Draft? = nil,
            canStage: Bool? = nil,
            staged: Staged? = nil,
            comms: Bool? = nil,
            verifiedFrom: String? = nil,
            preferredFrom: String? = nil,
            preferredAccountId: String? = nil,
            sentAccount: String? = nil,
            sentAtMs: Int64? = nil,
            sentMessageId: String? = nil,
            gmailAccounts: [Account] = [],
            savedAccount: String? = nil,
            savedAtMs: Int64? = nil
        ) {
            self.savedAccount = savedAccount
            self.savedAtMs = savedAtMs
            self.state = state
            self.revision = revision
            self.draft = draft
            self.canStage = canStage
            self.staged = staged
            self.comms = comms
            self.verifiedFrom = verifiedFrom
            self.preferredFrom = preferredFrom
            self.preferredAccountId = preferredAccountId
            self.sentAccount = sentAccount
            self.sentAtMs = sentAtMs
            self.sentMessageId = sentMessageId
            self.gmailAccounts = gmailAccounts
        }

        private enum CodingKeys: String, CodingKey {
            case state
            case revision
            case draft
            case canStage
            case can_stage
            case staged
            case comms
            case verifiedFrom
            case verified_from
            case preferredFrom
            case preferred_from
            case preferredAccountId
            case preferred_account_id
            case sentAccount
            case sent_account
            case sentAtMs
            case sent_at_ms
            case sentMessageId
            case sent_message_id
            case savedAccount
            case saved_account
            case savedAtMs
            case saved_at_ms
            case gmailAccounts
            case gmail_accounts
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            state = try c.decode(State.self, forKey: .state)
            revision = try c.decode(Int64.self, forKey: .revision)
            draft = try c.decodeIfPresent(Draft.self, forKey: .draft)
            canStage = try c.decodeIfPresent(Bool.self, forKey: .canStage)
                ?? (try c.decodeIfPresent(Bool.self, forKey: .can_stage))
            staged = try? c.decodeIfPresent(Staged.self, forKey: .staged)
            comms = try c.decodeIfPresent(Bool.self, forKey: .comms)
            verifiedFrom = try c.decodeIfPresent(String.self, forKey: .verifiedFrom)
                ?? (try c.decodeIfPresent(String.self, forKey: .verified_from))
            preferredFrom = try c.decodeIfPresent(String.self, forKey: .preferredFrom)
                ?? (try c.decodeIfPresent(String.self, forKey: .preferred_from))
            preferredAccountId = try c.decodeIfPresent(String.self, forKey: .preferredAccountId)
                ?? (try c.decodeIfPresent(String.self, forKey: .preferred_account_id))
            sentAccount = try c.decodeIfPresent(String.self, forKey: .sentAccount)
                ?? (try c.decodeIfPresent(String.self, forKey: .sent_account))
            sentAtMs = try c.decodeIfPresent(Int64.self, forKey: .sentAtMs)
                ?? (try c.decodeIfPresent(Int64.self, forKey: .sent_at_ms))
            sentMessageId = try c.decodeIfPresent(String.self, forKey: .sentMessageId)
                ?? (try c.decodeIfPresent(String.self, forKey: .sent_message_id))
            savedAccount = try c.decodeIfPresent(String.self, forKey: .savedAccount)
                ?? (try c.decodeIfPresent(String.self, forKey: .saved_account))
            savedAtMs = try c.decodeIfPresent(Int64.self, forKey: .savedAtMs)
                ?? (try c.decodeIfPresent(Int64.self, forKey: .saved_at_ms))
            gmailAccounts = try c.decodeIfPresent([Account].self, forKey: .gmailAccounts)
                ?? (try c.decodeIfPresent([Account].self, forKey: .gmail_accounts))
                ?? []
        }

        var statusBadgeText: String {
            if state == .sent, let account = sentAccount, !account.isEmpty {
                return "Sent via \(account)"
            }
            if state == .savedDraft, let account = savedAccount, !account.isEmpty {
                return "Saved in Gmail · \(account)"
            }
            return state.badgeLabel
        }

        var preferredAccountID: String? {
            gmailAccounts.preferredAccountID(
                preferredAccountId: preferredAccountId,
                preferredFrom: preferredFrom,
                draftFrom: draft?.from,
                verifiedFrom: verifiedFrom
            )
        }

        func validatedAccountID(_ candidate: String?) -> String? {
            if let candidate, !candidate.isEmpty, gmailAccounts.contains(where: { $0.id == candidate }) {
                return candidate
            }
            return preferredAccountID
        }
    }

    typealias SendRequest = EmailDraftSendRequest
    typealias DismissRequest = EmailDraftDismissRequest

    struct Pending: Decodable, Equatable, Hashable, Identifiable, Sendable {
        let message: Int64
        let botId: String
        let botName: String
        let session: Session
        let state: State
        let revision: Int64
        let createdMs: Int64
        let from: String?
        let preferredFrom: String?
        let preferredAccountId: String?
        let to: [String]
        let subject: String
        let bodyPreview: String
        let body: String
        let gmailAccounts: [Account]

        var id: String { "\(session.core)/\(session.address)/\(session.createdMs)/\(message)" }

        var toCSV: String { to.joined(separator: ", ") }

        var preferredAccountID: String? {
            gmailAccounts.preferredAccountID(
                preferredAccountId: preferredAccountId,
                preferredFrom: preferredFrom,
                draftFrom: from
            )
        }

        /// Set after `init` only by decoding; empty from a server that does not know them.
        private(set) var cc: [String] = []
        private(set) var bcc: [String] = []
        private(set) var inReplyTo: String?
        private(set) var threadId: String?

        var asSuggestion: Suggestion {
            Suggestion(
                state: state,
                revision: revision,
                draft: Draft(
                    to: toCSV,
                    subject: subject,
                    body: body,
                    from: from,
                    cc: cc.isEmpty ? nil : cc.joined(separator: ", "),
                    bcc: bcc.isEmpty ? nil : bcc.joined(separator: ", "),
                    inReplyTo: inReplyTo,
                    threadId: threadId
                ),
                preferredFrom: preferredFrom,
                preferredAccountId: preferredAccountId,
                gmailAccounts: gmailAccounts
            )
        }

        init(
            message: Int64,
            botId: String,
            botName: String,
            session: Session,
            state: State,
            revision: Int64,
            createdMs: Int64,
            from: String? = nil,
            preferredFrom: String? = nil,
            preferredAccountId: String? = nil,
            to: [String],
            subject: String,
            bodyPreview: String,
            body: String,
            gmailAccounts: [Account]
        ) {
            self.message = message
            self.botId = botId
            self.botName = botName
            self.session = session
            self.state = state
            self.revision = revision
            self.createdMs = createdMs
            self.from = from
            self.preferredFrom = preferredFrom
            self.preferredAccountId = preferredAccountId
            self.to = to
            self.subject = subject
            self.bodyPreview = bodyPreview
            self.body = body
            self.gmailAccounts = gmailAccounts
        }

        private enum CodingKeys: String, CodingKey {
            case message
            case botId
            case bot_id
            case botName
            case bot_name
            case session
            case state
            case revision
            case createdMs
            case created_ms
            case from
            case preferredFrom
            case preferred_from
            case preferredAccountId
            case preferred_account_id
            case to
            case cc
            case bcc
            case inReplyTo
            case in_reply_to
            case threadId
            case thread_id
            case subject
            case bodyPreview
            case body_preview
            case body
            case gmailAccounts
            case gmail_accounts
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            message = try c.decode(Int64.self, forKey: .message)
            if let value = try c.decodeIfPresent(String.self, forKey: .botId) {
                botId = value
            } else {
                botId = try c.decode(String.self, forKey: .bot_id)
            }
            if let value = try c.decodeIfPresent(String.self, forKey: .botName) {
                botName = value
            } else {
                botName = try c.decode(String.self, forKey: .bot_name)
            }
            session = try c.decode(Session.self, forKey: .session)
            state = try c.decode(State.self, forKey: .state)
            revision = try c.decode(Int64.self, forKey: .revision)
            if let value = try c.decodeIfPresent(Int64.self, forKey: .createdMs) {
                createdMs = value
            } else {
                createdMs = try c.decode(Int64.self, forKey: .created_ms)
            }
            from = try c.decodeIfPresent(String.self, forKey: .from)
            preferredFrom = try c.decodeIfPresent(String.self, forKey: .preferredFrom)
                ?? (try c.decodeIfPresent(String.self, forKey: .preferred_from))
            preferredAccountId = try c.decodeIfPresent(String.self, forKey: .preferredAccountId)
                ?? (try c.decodeIfPresent(String.self, forKey: .preferred_account_id))
            to = try c.decodeIfPresent([String].self, forKey: .to) ?? []
            cc = try c.decodeIfPresent([String].self, forKey: .cc) ?? []
            bcc = try c.decodeIfPresent([String].self, forKey: .bcc) ?? []
            inReplyTo = try c.decodeIfPresent(String.self, forKey: .inReplyTo)
                ?? (try c.decodeIfPresent(String.self, forKey: .in_reply_to))
            threadId = try c.decodeIfPresent(String.self, forKey: .threadId)
                ?? (try c.decodeIfPresent(String.self, forKey: .thread_id))
            subject = try c.decodeIfPresent(String.self, forKey: .subject) ?? ""
            bodyPreview = try c.decodeIfPresent(String.self, forKey: .bodyPreview)
                ?? (try c.decodeIfPresent(String.self, forKey: .body_preview))
                ?? ""
            body = try c.decodeIfPresent(String.self, forKey: .body) ?? ""
            gmailAccounts = try c.decodeIfPresent([Account].self, forKey: .gmailAccounts)
                ?? (try c.decodeIfPresent([Account].self, forKey: .gmail_accounts))
                ?? []
        }
    }

    struct PendingResponse: Decodable, Equatable, Sendable {
        let drafts: [Pending]
    }

    static func parseRecipients(_ raw: String) -> [String] {
        EmailDraftPayload.parseRecipients(raw)
    }

    static func pathComponent(_ value: String) throws -> String {
        do {
            return try SwarmHubWire.validatedPathSegment(value)
        } catch {
            throw HerdrClient.Failure.invalidURL
        }
    }

    static func draftPath(session: Session, message: Int64, suffix: String = "") throws -> String {
        do {
            return try SwarmHubEndpoint.emailDraftPath(
                session: session.workspaceSessionRef,
                message: message,
                suffix: suffix
            )
        } catch {
            throw HerdrClient.Failure.invalidURL
        }
    }
}

/// Caches loaded email draft suggestions per workspace server and journal message so chat cards
/// render without flicker across scrolls and stay in sync with actions taken in Needs Attention.
@MainActor final class HerdrEmailDraftCache: ObservableObject {
    struct Key: Hashable, Sendable {
        let serverID: String
        let session: HerdrEmailDraft.Session
        let message: Int64
    }

    struct Entry: Equatable, Sendable {
        let session: HerdrEmailDraft.Session
        let suggestion: HerdrEmailDraft.Suggestion
        let isFullSuggestion: Bool
    }

    @Published private(set) var entries: [Key: Entry] = [:]

    func entry(serverID: String, session: HerdrEmailDraft.Session, message: Int64) -> Entry? {
        entries[Key(serverID: serverID, session: session, message: message)]
    }

    func store(
        serverID: String,
        message: Int64,
        session: HerdrEmailDraft.Session,
        suggestion: HerdrEmailDraft.Suggestion,
        isFullSuggestion: Bool = true
    ) {
        let key = Key(serverID: serverID, session: session, message: message)
        let next = Entry(session: session, suggestion: suggestion, isFullSuggestion: isFullSuggestion)
        if let existing = entries[key] {
            if existing.suggestion.revision > suggestion.revision {
                return
            }
            if existing.isFullSuggestion && !isFullSuggestion && existing.suggestion.revision >= suggestion.revision {
                return
            }
            if existing == next {
                return
            }
        }
        entries[key] = next
    }

    func seed(pending drafts: [HerdrEmailDraft.Pending], serverID: String) {
        for draft in drafts {
            store(
                serverID: serverID,
                message: draft.message,
                session: draft.session,
                suggestion: draft.asSuggestion,
                isFullSuggestion: false
            )
        }
    }

    func remove(serverID: String, session: HerdrEmailDraft.Session, message: Int64) {
        entries[Key(serverID: serverID, session: session, message: message)] = nil
    }
}

extension HerdrClient {
    func emailDraft(session: HerdrEmailDraft.Session, message: Int64) async throws -> HerdrEmailDraft.Suggestion {
        try await snakeCaseCoreAPI.emailDraft(
            session: session.workspaceSessionRef,
            message: message,
            timeout: 15,
            as: HerdrEmailDraft.Suggestion.self
        )
    }

    func sendEmailDraft(
        session: HerdrEmailDraft.Session,
        message: Int64,
        request payload: HerdrEmailDraft.SendRequest,
        action: EmailDraftGmailAction = .send
    ) async throws -> HerdrEmailDraft.Suggestion {
        try await snakeCaseCoreAPI.sendEmailDraft(
            session: session.workspaceSessionRef,
            message: message,
            request: payload,
            action: action,
            timeout: 35,
            as: HerdrEmailDraft.Suggestion.self
        )
    }

    func sendEmailDraft(
        session: HerdrEmailDraft.Session,
        message: Int64,
        revision: Int64,
        accountId: String? = nil,
        to: [String]? = nil,
        subject: String? = nil,
        body: String? = nil,
        copies: (cc: [String], bcc: [String])? = nil,
        action: EmailDraftGmailAction = .send
    ) async throws -> HerdrEmailDraft.Suggestion {
        try await sendEmailDraft(
            session: session,
            message: message,
            request: HerdrEmailDraft.SendRequest(
                revision: revision,
                accountId: accountId,
                to: to,
                subject: subject,
                body: body,
                cc: copies?.cc,
                bcc: copies?.bcc
            ),
            action: action
        )
    }

    func dismissEmailDraft(
        session: HerdrEmailDraft.Session,
        message: Int64,
        revision: Int64
    ) async throws -> HerdrEmailDraft.Suggestion {
        let response = try await snakeCaseCoreAPI.dismissEmailDraftResponse(
            session: session.workspaceSessionRef,
            message: message,
            revision: revision,
            timeout: 15
        )
        let decoder = SwarmHubWire.makeSnakeCaseDecoder()
        if let suggestion = try? decoder.decode(HerdrEmailDraft.Suggestion.self, from: response.data) {
            return suggestion
        }
        if let refreshed = try? await emailDraft(session: session, message: message) {
            return refreshed
        }
        return HerdrEmailDraft.Suggestion(state: .dismissed, revision: revision + 1)
    }

    func pendingEmailDrafts(bot: String? = nil) async throws -> [HerdrEmailDraft.Pending] {
        try await snakeCaseCoreAPI.pendingEmailDrafts(
            bot: bot,
            timeout: 15,
            as: HerdrEmailDraft.Pending.self
        )
    }
}
