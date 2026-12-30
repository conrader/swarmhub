import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

typealias HerdrMessengerAccount = HerdrMessenger.Account
typealias HerdrMessengerAccountsResponse = HerdrMessenger.AccountsResponse
typealias HerdrMessengerGrant = HerdrMessenger.BotGrant
typealias HerdrMessengerDraft = HerdrMessenger.OutboundDraft
typealias HerdrMessengerConnectResponse = HerdrMessenger.ConnectResponse
typealias HerdrMessengerSyncResponse = HerdrMessenger.SyncResponse

/// Models and helpers for SwarmHub's native Facebook Messenger integration
/// (Personal Messenger via Browser Box CDP bridge, plus optional Page API).
enum HerdrMessenger {
    enum Mode: String, Codable, CaseIterable, Identifiable, Sendable {
        case browserBridge = "browser_bridge"
        case pageApi = "page_api"

        var id: String { rawValue }

        var badgeTitle: String {
            switch self {
            case .browserBridge: "Personal"
            case .pageApi: "Page API"
            }
        }

        var displayName: String {
            switch self {
            case .browserBridge: "Personal (Browser Box)"
            case .pageApi: "Facebook Page API"
            }
        }
    }

    enum AccessLevel: String, Codable, CaseIterable, Identifiable, Sendable {
        case none = "none"
        case read = "read"
        case readDraft = "read_draft"
        case readSend = "read_send"
        case sendOnly = "send_only"

        static let defaultSafe: AccessLevel = .readDraft

        var id: String { rawValue }

        var title: String {
            switch self {
            case .none: "Off"
            case .read: "Read only"
            case .readDraft: "Read & Draft"
            case .readSend: "Read & Send"
            case .sendOnly: "Send only"
            }
        }

        var integrationAccess: IntegrationAccess {
            switch self {
            case .none: .none
            case .read: .read
            case .readDraft: .readDraft
            case .readSend: .readSend
            case .sendOnly: .sendOnly
            }
        }

        init?(integrationAccess: IntegrationAccess) {
            switch integrationAccess {
            case .none: self = .none
            case .read: self = .read
            case .readDraft: self = .readDraft
            case .readSend: self = .readSend
            case .sendOnly: self = .sendOnly
            case .draftOnly, .readWrite, .comment, .write: return nil
            }
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.singleValueContainer()
            let raw = try container.decode(String.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .lowercased()
            if raw == "read_only" {
                self = .read
                return
            }
            guard let value = AccessLevel(rawValue: raw) else {
                throw DecodingError.dataCorruptedError(
                    in: container,
                    debugDescription: "Invalid Messenger access level: \(raw)"
                )
            }
            self = value
        }
    }

    struct BotGrant: Codable, Equatable, Identifiable, Sendable {
        let botName: String
        let access: AccessLevel
        let allowGroups: Bool
        let chatAllowlist: [String]
        let updatedMs: Int64

        var id: String { botName.lowercased() }

        init(
            botName: String,
            access: AccessLevel = .readDraft,
            allowGroups: Bool = false,
            chatAllowlist: [String] = [],
            updatedMs: Int64 = 0
        ) {
            self.botName = botName
            self.access = access
            self.allowGroups = allowGroups
            self.chatAllowlist = chatAllowlist
            self.updatedMs = updatedMs
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            botName = try c.decode(String.self, forKey: .botName)
            access = try c.decode(AccessLevel.self, forKey: .access)
            allowGroups = try c.decodeIfPresent(Bool.self, forKey: .allowGroups) ?? false
            chatAllowlist = try c.decodeIfPresent([String].self, forKey: .chatAllowlist) ?? []
            updatedMs = try c.decodeIfPresent(Int64.self, forKey: .updatedMs) ?? 0
        }
    }

    enum DraftAction: CaseIterable, Sendable { case approve, reject, dismiss }

    struct OutboundDraft: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let accountId: String
        let botName: String
        let chatId: String
        let recipientName: String
        let body: String
        let replyTo: String?
        let status: String
        let cardId: String?
        let providerMsgId: String?
        let decidedBy: String?
        let sentMs: Int64?
        let error: String?
        let createdMs: Int64
        let updatedMs: Int64

        static let inFlightErrorPrefix = "Delivery in flight"

        var recipientLabel: String { chatId }
        var canApprove: Bool { status == "pending" }
        var isInFlight: Bool {
            guard status == "approved" else { return false }
            guard let trimmed = error?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !trimmed.isEmpty else {
                return true
            }
            return trimmed.hasPrefix(Self.inFlightErrorPrefix)
        }
        var canDismiss: Bool {
            status == "approved" && !isInFlight
        }
        var createdAt: Date { Date(timeIntervalSince1970: Double(createdMs) / 1_000) }
    }

    struct ChatSummary: Codable, Equatable, Identifiable, Sendable {
        let chatId: String
        let chatType: String
        let title: String
        let isGroup: Bool
        let lastMessageMs: Int64?
        let lastInboundMs: Int64?
        let unreadCount: Int64

        var id: String { chatId }
    }

    struct ChatsResponse: Codable, Equatable, Sendable {
        let chats: [ChatSummary]
    }

    struct MessageItem: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let chatId: String
        let senderId: String
        let senderName: String
        let fromMe: Bool
        let body: String
        let mediaType: String?
        let replyToMessageId: String?
        let timestampMs: Int64
    }

    struct MessagesResponse: Codable, Equatable, Sendable {
        let messages: [MessageItem]
    }

    struct Account: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let mode: String
        let label: String
        let accountHandle: String?
        let displayName: String?
        let pageId: String?
        let browserBotId: String?
        let bridgeUrl: String?
        let cdpUrl: String?
        let pollIntervalSecs: UInt64
        let status: String
        let needsTakeControl: Bool
        let statusMessage: String?
        let enabled: Bool
        let ingestGroups: Bool
        let hasCredentials: Bool
        let bridgeReady: Bool
        let lastConnectedMs: Int64?
        let lastSyncMs: Int64?
        let lastError: String?
        let createdMs: Int64
        let updatedMs: Int64
        let chatCount: Int64
        let messageCount: Int64
        let grants: [BotGrant]
        let pendingDrafts: [OutboundDraft]

        var accountMode: Mode {
            Mode(rawValue: mode.lowercased()) ?? .browserBridge
        }

        var isBrowserBridge: Bool { accountMode == .browserBridge }
        var isPageApi: Bool { accountMode == .pageApi }
        var canSync: Bool { isBrowserBridge }
        var modeBadge: String { accountMode.badgeTitle }

        var handle: String? {
            if let accountHandle {
                let clean = accountHandle.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { return clean }
            }
            if let pageId {
                let clean = pageId.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { return "Page \(clean)" }
            }
            return nil
        }

        var resolvedName: String {
            let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedLabel.isEmpty { return trimmedLabel }
            if let displayName {
                let trimmedDisplay = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmedDisplay.isEmpty { return trimmedDisplay }
            }
            if let handle { return handle }
            return isBrowserBridge ? "Messenger Personal" : "Messenger Page"
        }

        var isConnected: Bool { status == "connected" }
        var isNeedsLogin: Bool { status == "needs_login" }
        var isNeedsPin: Bool { status == "needs_pin" }
        var isError: Bool { status == "error" }
        var isDisconnected: Bool { status == "disconnected" }
        var requiresTakeControl: Bool { needsTakeControl || isNeedsLogin || isNeedsPin }

        var statusLabel: String {
            switch status {
            case "connected": "Connected"
            case "needs_login": "Sign in required"
            case "needs_pin": "E2EE PIN required"
            case "error": "Error"
            default: "Disconnected"
            }
        }

        var takeControlHint: String {
            if let statusMessage {
                let clean = statusMessage.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { return clean }
            }
            if isNeedsPin {
                return "Open Browser Box and click Take Control to enter your Messenger E2EE PIN once."
            }
            if isNeedsLogin {
                return "Open Browser Box and click Take Control to sign in at facebook.com/messages."
            }
            return "Open Browser Box and click Take Control to finish connecting Facebook Messenger."
        }

        var statusSummaryMessage: String {
            if isConnected {
                if let displayName {
                    let clean = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !clean.isEmpty { return "Connected as \(clean)" }
                }
                return "Messenger is connected"
            }
            if requiresTakeControl {
                return takeControlHint
            }
            if let lastError, !lastError.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return lastError
            }
            return "Messenger is \(statusLabel.lowercased())"
        }

        var statsSummary: String {
            let chats = "\(chatCount) \(chatCount == 1 ? "chat" : "chats")"
            let messages = "\(messageCount) \(messageCount == 1 ? "message" : "messages")"
            return "\(chats) · \(messages)"
        }

        func grant(for botName: String) -> BotGrant {
            if let existing = grants.first(where: { $0.botName.caseInsensitiveCompare(botName) == .orderedSame }) {
                return existing
            }
            return BotGrant(botName: botName, access: .none, allowGroups: false, chatAllowlist: [], updatedMs: 0)
        }
    }

    struct AccountsResponse: Codable, Equatable, Sendable {
        let accounts: [Account]
        let bots: [String]
        let bridgeReady: Bool
        let bridgeHint: String?
    }

    struct AccountEnvelope: Codable, Equatable, Sendable {
        let account: Account
    }

    struct DeleteResponse: Codable, Equatable, Sendable {
        let ok: Bool
        let deletedId: String
    }

    struct ConnectResponse: Codable, Equatable, Sendable {
        let ok: Bool
        let status: String
        let needsTakeControl: Bool
        let message: String?
        let account: Account?

        var summaryMessage: String {
            if let message {
                let clean = message.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { return clean }
            }
            if let account {
                return account.statusSummaryMessage
            }
            if status == "connected" {
                return "Connected to Facebook Messenger"
            }
            if status == "needs_pin" {
                return "Open Browser Box and enter your Messenger E2EE PIN via Take Control."
            }
            if status == "needs_login" || needsTakeControl {
                return "Open Browser Box and sign in at facebook.com/messages via Take Control."
            }
            return "Messenger status: \(status)"
        }
    }

    struct SyncResponse: Codable, Equatable, Sendable {
        let ok: Bool
        let syncedChats: Int
        let syncedMessages: Int
        let triggeredEvents: Int
        let account: Account?

        var summaryMessage: String {
            let chats = "\(syncedChats) \(syncedChats == 1 ? "chat" : "chats")"
            let messages = "\(syncedMessages) \(syncedMessages == 1 ? "message" : "messages")"
            return "Synced \(chats) · \(messages)"
        }
    }

    struct DisconnectResponse: Codable, Equatable, Sendable {
        let ok: Bool
        let status: String
        let account: Account?
    }

    struct GrantsResponse: Codable, Equatable, Sendable {
        let grants: [BotGrant]
    }

    struct DraftsResponse: Codable, Equatable, Sendable {
        let drafts: [OutboundDraft]
    }

    struct DraftEnvelope: Codable, Equatable, Sendable {
        let draft: OutboundDraft
    }

    struct CreateRequest: Encodable, Equatable, Sendable {
        var mode: Mode = .browserBridge
        var label: String? = nil
        var accountHandle: String? = nil
        var displayName: String? = nil
        var pageId: String? = nil
        var browserBotId: String? = nil
        var bridgeUrl: String? = nil
        var cdpUrl: String? = nil
        var bridgeToken: String? = nil
        var pageAccessToken: String? = nil
        var appSecret: String? = nil
        var pollIntervalSecs: UInt64? = nil
        var ingestGroups: Bool? = nil

        enum CodingKeys: String, CodingKey {
            case mode, label
            case accountHandle = "account_handle"
            case displayName = "display_name"
            case pageId = "page_id"
            case browserBotId = "browser_bot_id"
            case bridgeUrl = "bridge_url"
            case cdpUrl = "cdp_url"
            case bridgeToken = "bridge_token"
            case pageAccessToken = "page_access_token"
            case appSecret = "app_secret"
            case pollIntervalSecs = "poll_interval_secs"
            case ingestGroups = "ingest_groups"
        }

        static func browserBridge(
            label: String? = "Messenger Personal",
            accountHandle: String? = nil,
            displayName: String? = nil,
            browserBotId: String? = nil,
            bridgeUrl: String? = nil,
            cdpUrl: String? = nil,
            bridgeToken: String? = nil,
            pollIntervalSecs: UInt64? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .browserBridge,
                label: nonEmpty(label) ?? "Messenger Personal",
                accountHandle: nonEmpty(accountHandle),
                displayName: nonEmpty(displayName),
                browserBotId: nonEmpty(browserBotId),
                bridgeUrl: nonEmpty(bridgeUrl),
                cdpUrl: nonEmpty(cdpUrl),
                bridgeToken: nonEmpty(bridgeToken),
                pollIntervalSecs: pollIntervalSecs,
                ingestGroups: ingestGroups
            )
        }

        private static func nonEmpty(_ value: String?) -> String? {
            guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
                return nil
            }
            return trimmed
        }
    }

    struct PatchRequest: Encodable, Equatable, Sendable {
        var label: String? = nil
        var accountHandle: String? = nil
        var displayName: String? = nil
        var browserBotId: String? = nil
        var bridgeUrl: String? = nil
        var cdpUrl: String? = nil
        var bridgeToken: String? = nil
        var pageAccessToken: String? = nil
        var pollIntervalSecs: UInt64? = nil
        var enabled: Bool? = nil
        var ingestGroups: Bool? = nil

        enum CodingKeys: String, CodingKey {
            case label
            case accountHandle = "account_handle"
            case displayName = "display_name"
            case browserBotId = "browser_bot_id"
            case bridgeUrl = "bridge_url"
            case cdpUrl = "cdp_url"
            case bridgeToken = "bridge_token"
            case pageAccessToken = "page_access_token"
            case pollIntervalSecs = "poll_interval_secs"
            case enabled
            case ingestGroups = "ingest_groups"
        }
    }

    struct GrantUpdate: Encodable, Equatable, Sendable {
        let botName: String
        let access: AccessLevel
        var allowGroups: Bool = false
        var chatAllowlist: [String]? = nil

        init(
            botName: String,
            access: AccessLevel = .readDraft,
            allowGroups: Bool = false,
            chatAllowlist: [String]? = nil
        ) {
            self.botName = botName
            self.access = access
            self.allowGroups = allowGroups
            self.chatAllowlist = chatAllowlist
        }

        enum CodingKeys: String, CodingKey {
            case botName = "bot_name"
            case access
            case allowGroups = "allow_groups"
            case chatAllowlist = "chat_allowlist"
        }
    }

    struct ConnectReadiness: Equatable, Sendable {
        let canSubmit: Bool
        let collapsesAdvancedBridge: Bool
        let showsBridgeHint: Bool

        static func evaluate(
            bridgeReady: Bool,
            bridgeHint: String?,
            bridgeUrl: String = "",
            cdpUrl: String = "",
            saving: Bool = false
        ) -> ConnectReadiness {
            let trimmedBridge = bridgeUrl.trimmingCharacters(in: .whitespacesAndNewlines)
            let trimmedCdp = cdpUrl.trimmingCharacters(in: .whitespacesAndNewlines)
            let canSubmit = !saving && (bridgeReady || !trimmedBridge.isEmpty || !trimmedCdp.isEmpty)
            let hasHint = !(bridgeHint?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
            return ConnectReadiness(
                canSubmit: canSubmit,
                collapsesAdvancedBridge: bridgeReady,
                showsBridgeHint: !bridgeReady && hasHint
            )
        }
    }

    static func validatedId(_ id: String) throws -> String {
        guard !id.isEmpty, id.utf8.count <= 128,
              id.utf8.allSatisfy({
                  (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95
              }) else {
            throw HerdrClient.Failure.invalidURL
        }
        return id
    }

    static func validatedChatId(_ chatId: String) throws -> String {
        let trimmed = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed == chatId, !trimmed.isEmpty, trimmed.utf8.count <= 128,
              trimmed.utf8.allSatisfy({
                  (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0)
                      || $0 == 45 || $0 == 95 || $0 == 46 || $0 == 58
              }) else {
            throw HerdrClient.Failure.invalidURL
        }
        return trimmed
    }
}

private struct MessengerPutGrantsPayload: Encodable {
    let grants: [HerdrMessenger.GrantUpdate]
}

extension HerdrClient {
    func messengerAccounts() async throws -> HerdrMessenger.AccountsResponse {
        try await get("/api/integrations/messenger/accounts", timeout: 10)
    }

    func messengerCreateAccount(_ payload: HerdrMessenger.CreateRequest) async throws -> HerdrMessenger.Account {
        let body = try JSONEncoder().encode(payload)
        let envelope: HerdrMessenger.AccountEnvelope = try await send(
            request("/api/integrations/messenger/accounts", method: "POST", body: body, timeout: 25)
        )
        return envelope.account
    }

    func messengerUpdateAccount(
        accountId: String,
        _ payload: HerdrMessenger.PatchRequest
    ) async throws -> HerdrMessenger.Account {
        let safeId = try HerdrMessenger.validatedId(accountId)
        let body = try JSONEncoder().encode(payload)
        let envelope: HerdrMessenger.AccountEnvelope = try await send(
            request("/api/integrations/messenger/accounts/\(safeId)", method: "PATCH", body: body, timeout: 20)
        )
        return envelope.account
    }

    @discardableResult
    func messengerDeleteAccount(accountId: String) async throws -> HerdrMessenger.DeleteResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        return try await send(
            request("/api/integrations/messenger/accounts/\(safeId)", method: "DELETE", body: nil, timeout: 15)
        )
    }

    func messengerConnect(accountId: String) async throws -> HerdrMessenger.ConnectResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        return try await post("/api/integrations/messenger/accounts/\(safeId)/connect", [:], timeout: 30)
    }

    func messengerStatus(accountId: String, refresh: Bool = true) async throws -> HerdrMessenger.Account {
        let safeId = try HerdrMessenger.validatedId(accountId)
        let path = "/api/integrations/messenger/accounts/\(safeId)/status"
        let envelope: HerdrMessenger.AccountEnvelope
        if refresh {
            envelope = try await post(path, [:], timeout: 25)
        } else {
            envelope = try await get(path, timeout: 25)
        }
        return envelope.account
    }

    func messengerSyncAccount(accountId: String) async throws -> HerdrMessenger.SyncResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        return try await post("/api/integrations/messenger/accounts/\(safeId)/sync", [:], timeout: 35)
    }

    @discardableResult
    func messengerDisconnect(accountId: String) async throws -> HerdrMessenger.DisconnectResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        return try await post("/api/integrations/messenger/accounts/\(safeId)/disconnect", [:], timeout: 15)
    }

    func messengerGrants(accountId: String) async throws -> HerdrMessenger.GrantsResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        return try await get("/api/integrations/messenger/accounts/\(safeId)/grants", timeout: 10)
    }

    @discardableResult
    func messengerUpdateGrants(
        accountId: String,
        grants: [HerdrMessenger.GrantUpdate]
    ) async throws -> HerdrMessenger.GrantsResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        let body = try JSONEncoder().encode(MessengerPutGrantsPayload(grants: grants))
        return try await send(
            request("/api/integrations/messenger/accounts/\(safeId)/grants", method: "PUT", body: body, timeout: 15)
        )
    }

    @discardableResult
    func messengerSetGrant(
        accountId: String,
        botName: String,
        access: HerdrMessenger.AccessLevel = .readDraft,
        allowGroups: Bool = false,
        chatAllowlist: [String]? = nil
    ) async throws -> HerdrMessenger.GrantsResponse {
        try await messengerUpdateGrants(
            accountId: accountId,
            grants: [
                HerdrMessenger.GrantUpdate(
                    botName: botName,
                    access: access,
                    allowGroups: allowGroups,
                    chatAllowlist: chatAllowlist
                ),
            ]
        )
    }

    @discardableResult
    func messengerDeleteGrant(accountId: String, botName: String) async throws -> HerdrMessenger.GrantsResponse {
        try await messengerSetGrant(
            accountId: accountId,
            botName: botName,
            access: .none,
            allowGroups: false,
            chatAllowlist: nil
        )
    }

    func messengerChats(accountId: String, limit: Int? = nil) async throws -> HerdrMessenger.ChatsResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        let path: String
        if let limit {
            path = "/api/integrations/messenger/accounts/\(safeId)/chats?limit=\(max(1, limit))"
        } else {
            path = "/api/integrations/messenger/accounts/\(safeId)/chats"
        }
        return try await get(path, timeout: 10)
    }

    func messengerMessages(
        accountId: String,
        chatId: String? = nil,
        limit: Int? = nil
    ) async throws -> HerdrMessenger.MessagesResponse {
        let safeId = try HerdrMessenger.validatedId(accountId)
        var components = URLComponents()
        components.path = "/api/integrations/messenger/accounts/\(safeId)/messages"
        var queryItems: [URLQueryItem] = []
        if let chatId, !chatId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let safeChatId = try HerdrMessenger.validatedChatId(chatId)
            queryItems.append(URLQueryItem(name: "chat_id", value: safeChatId))
        }
        if let limit {
            queryItems.append(URLQueryItem(name: "limit", value: String(max(1, limit))))
        }
        if !queryItems.isEmpty {
            components.queryItems = queryItems
        }
        guard let path = components.string else { throw Failure.invalidURL }
        return try await get(path, timeout: 10)
    }

    func messengerDrafts(
        accountId: String? = nil,
        status: String? = nil,
        limit: Int? = nil
    ) async throws -> HerdrMessenger.DraftsResponse {
        var components = URLComponents()
        components.path = "/api/integrations/messenger/drafts"
        var queryItems: [URLQueryItem] = []
        if let accountId {
            let safeId = try HerdrMessenger.validatedId(accountId)
            queryItems.append(URLQueryItem(name: "account_id", value: safeId))
        }
        if let status, !status.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            queryItems.append(URLQueryItem(name: "status", value: status.trimmingCharacters(in: .whitespacesAndNewlines)))
        }
        if let limit {
            queryItems.append(URLQueryItem(name: "limit", value: String(max(1, limit))))
        }
        if !queryItems.isEmpty {
            components.queryItems = queryItems
        }
        guard let path = components.string else { throw Failure.invalidURL }
        return try await get(path, timeout: 10)
    }

    func messengerApproveDraft(draftId: String) async throws -> HerdrMessenger.OutboundDraft {
        let safeId = try HerdrMessenger.validatedId(draftId)
        let envelope: HerdrMessenger.DraftEnvelope = try await post(
            "/api/integrations/messenger/drafts/\(safeId)/approve",
            [:],
            timeout: 35
        )
        return envelope.draft
    }

    func messengerRejectDraft(
        draftId: String,
        reason: String? = nil
    ) async throws -> HerdrMessenger.OutboundDraft {
        let safeId = try HerdrMessenger.validatedId(draftId)
        var body: [String: Any] = [:]
        if let reason, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["reason"] = reason
        }
        let envelope: HerdrMessenger.DraftEnvelope = try await post(
            "/api/integrations/messenger/drafts/\(safeId)/reject",
            body,
            timeout: 15
        )
        return envelope.draft
    }

    func messengerDismissDraft(
        draftId: String,
        reason: String? = nil
    ) async throws -> HerdrMessenger.OutboundDraft {
        let safeId = try HerdrMessenger.validatedId(draftId)
        var body: [String: Any] = [:]
        if let reason, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["reason"] = reason
        }
        let envelope: HerdrMessenger.DraftEnvelope = try await post(
            "/api/integrations/messenger/drafts/\(safeId)/dismiss",
            body,
            timeout: 15
        )
        return envelope.draft
    }
}
