import Foundation
#if canImport(AppKit)
import AppKit
#endif
#if canImport(CoreImage)
import CoreImage
import CoreImage.CIFilterBuiltins
#endif
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Models and helpers for SwarmHub's native LINE integration
/// (Official LINE Messaging API and Personal Browser Box bridge).
enum HerdrLine {
    enum Mode: String, Codable, CaseIterable, Identifiable, Sendable {
        case messagingApi = "messaging_api"
        case browserBridge = "browser_bridge"

        var id: String { rawValue }

        var badgeTitle: String {
            switch self {
            case .messagingApi: "Official"
            case .browserBridge: "Personal"
            }
        }

        var displayName: String {
            switch self {
            case .messagingApi: "Official Messaging API"
            case .browserBridge: "Personal (Browser Box)"
            }
        }
    }

    enum AccessLevel: String, Codable, CaseIterable, Identifiable, Sendable {
        case none = "none"
        case read = "read"
        case readDraft = "read_draft"
        case readSend = "read_send"
        case sendOnly = "send_only"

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
            let raw = try container.decode(String.self).trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if raw == "read_only" {
                self = .read
                return
            }
            guard let value = AccessLevel(rawValue: raw) else {
                throw DecodingError.dataCorruptedError(in: container, debugDescription: "Invalid LINE access level: \(raw)")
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
            access: AccessLevel,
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

        var recipientLabel: String { chatId }
        var canApprove: Bool { status == "pending" }
        var canDismiss: Bool {
            status == "approved"
                && !(error?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
        }
        var createdAt: Date { Date(timeIntervalSince1970: Double(createdMs) / 1_000) }
    }

    struct ChatSummary: Codable, Equatable, Identifiable, Sendable {
        let chatId: String
        let chatType: String
        let title: String
        let isGroup: Bool
        let lastMessageMs: Int64?
        let unreadCount: Int64

        var id: String { chatId }
    }

    struct ChatsResponse: Codable, Equatable, Sendable {
        let accountId: String
        let chats: [ChatSummary]
    }

    struct MessageItem: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let senderId: String
        let senderName: String
        let fromMe: Bool
        let body: String
        let mediaType: String?
        let replyToMessageId: String?
        let timestampMs: Int64
    }

    struct MessagesResponse: Codable, Equatable, Sendable {
        let accountId: String
        let chatId: String
        let messages: [MessageItem]
    }

    struct Account: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let mode: String
        let label: String
        let botUserId: String?
        let basicId: String?
        let displayName: String?
        let channelId: String?
        let webhookUrl: String?
        let webhookPath: String
        let status: String
        let enabled: Bool
        let ingestGroups: Bool
        let lastConnectedMs: Int64?
        let lastSyncMs: Int64?
        let lastWebhookMs: Int64?
        let lastError: String?
        let createdMs: Int64
        let updatedMs: Int64
        let chatCount: Int64
        let messageCount: Int64
        let qr: String?
        let qrExpiresMs: Int64?
        let bridgeUrl: String?
        let sessionMode: String?
        let bridgeHasSession: Bool
        let grants: [BotGrant]
        let pendingDrafts: [OutboundDraft]

        var accountMode: Mode {
            Mode(rawValue: mode.lowercased()) ?? .messagingApi
        }

        var isMessagingApi: Bool { accountMode == .messagingApi }
        var isBrowserBridge: Bool { accountMode == .browserBridge }
        var canSync: Bool { isBrowserBridge }
        var modeBadge: String { accountMode.badgeTitle }

        var handle: String? {
            if let basicId, !basicId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                let clean = basicId.trimmingCharacters(in: .whitespacesAndNewlines)
                return clean.hasPrefix("@") ? clean : "@\(clean)"
            }
            if let channelId, !channelId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return "Channel \(channelId.trimmingCharacters(in: .whitespacesAndNewlines))"
            }
            if let botUserId, !botUserId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return botUserId.trimmingCharacters(in: .whitespacesAndNewlines)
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
            return handle ?? (isBrowserBridge ? "LINE Personal" : "LINE Official")
        }

        var isConnected: Bool { status == "connected" }
        var isPairing: Bool { status == "pairing" }
        var isReconnecting: Bool { status == "reconnecting" }
        var isError: Bool { status == "error" }
        var isDisconnected: Bool { status == "disconnected" }

        var statusLabel: String {
            switch status {
            case "connected": "Connected"
            case "pairing": "Pairing"
            case "reconnecting": "Reconnecting"
            case "error": "Error"
            default: "Disconnected"
            }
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
        let vaultConfigured: Bool
        let messagingApiReady: Bool
        let bridgeReady: Bool
        let bridgeHint: String?
    }

    struct CreateRequest: Encodable, Equatable, Sendable {
        var mode: Mode? = nil
        var label: String? = nil
        var channelAccessToken: String? = nil
        var channelSecret: String? = nil
        var channelId: String? = nil
        var webhookUrl: String? = nil
        var bridgeUrl: String? = nil
        var bridgeToken: String? = nil
        var sessionMode: String? = nil
        var sessionToken: String? = nil
        var ingestGroups: Bool? = nil

        enum CodingKeys: String, CodingKey {
            case mode, label
            case channelAccessToken = "channel_access_token"
            case channelSecret = "channel_secret"
            case channelId = "channel_id"
            case webhookUrl = "webhook_url"
            case bridgeUrl = "bridge_url"
            case bridgeToken = "bridge_token"
            case sessionMode = "session_mode"
            case sessionToken = "session_token"
            case ingestGroups = "ingest_groups"
        }

        static func messagingApi(
            channelAccessToken: String,
            channelSecret: String,
            label: String? = nil,
            channelId: String? = nil,
            webhookUrl: String? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .messagingApi,
                label: nonEmpty(label),
                channelAccessToken: channelAccessToken.trimmingCharacters(in: .whitespacesAndNewlines),
                channelSecret: channelSecret.trimmingCharacters(in: .whitespacesAndNewlines),
                channelId: nonEmpty(channelId),
                webhookUrl: nonEmpty(webhookUrl),
                ingestGroups: ingestGroups
            )
        }

        static func browserBridge(
            label: String? = nil,
            bridgeUrl: String? = nil,
            bridgeToken: String? = nil,
            sessionMode: String? = nil,
            sessionToken: String? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .browserBridge,
                label: nonEmpty(label),
                bridgeUrl: nonEmpty(bridgeUrl),
                bridgeToken: nonEmpty(bridgeToken),
                sessionMode: nonEmpty(sessionMode),
                sessionToken: nonEmpty(sessionToken),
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
        var enabled: Bool? = nil
        var ingestGroups: Bool? = nil
        var channelAccessToken: String? = nil
        var channelSecret: String? = nil
        var webhookUrl: String? = nil
        var bridgeUrl: String? = nil
        var bridgeToken: String? = nil
        var sessionMode: String? = nil

        enum CodingKeys: String, CodingKey {
            case label, enabled
            case ingestGroups = "ingest_groups"
            case channelAccessToken = "channel_access_token"
            case channelSecret = "channel_secret"
            case webhookUrl = "webhook_url"
            case bridgeUrl = "bridge_url"
            case bridgeToken = "bridge_token"
            case sessionMode = "session_mode"
        }
    }

    struct GrantUpdate: Encodable, Equatable, Sendable {
        let botName: String
        let access: AccessLevel
        var allowGroups: Bool = false
        var chatAllowlist: [String]? = nil

        enum CodingKeys: String, CodingKey {
            case botName = "bot_name"
            case access
            case allowGroups = "allow_groups"
            case chatAllowlist = "chat_allowlist"
        }
    }

    struct GrantsResponse: Codable, Equatable, Sendable {
        let accountId: String
        let grants: [BotGrant]
    }

    struct DraftsResponse: Codable, Equatable, Sendable {
        let drafts: [OutboundDraft]
    }

    struct TestResult: Codable, Equatable, Sendable {
        let ok: Bool
        let mode: String
        let botUserId: String?
        let basicId: String?
        let displayName: String?
        let status: String?
        let error: String?

        var summaryMessage: String {
            if ok {
                if let displayName, !displayName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    let clean = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
                    if let basicId, !basicId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        let handle = basicId.hasPrefix("@") ? basicId : "@\(basicId)"
                        return "Connected as \(clean) (\(handle))"
                    }
                    return "Connected as \(clean)"
                }
                if let basicId, !basicId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    let handle = basicId.hasPrefix("@") ? basicId : "@\(basicId)"
                    return "Connected as \(handle)"
                }
                if status == "pairing" {
                    return "Bridge ready — scan QR code to pair"
                }
                return "Connection verified"
            }
            return error ?? "Connection test failed"
        }
    }

    struct SyncResult: Codable, Equatable, Sendable {
        let ok: Bool
        let accountId: String
        let syncedMessages: Int
        let triggeredEvents: Int?
        let note: String?

        var summaryMessage: String {
            if let note, !note.isEmpty, syncedMessages == 0 {
                return note
            }
            return "Synced \(syncedMessages) \(syncedMessages == 1 ? "message" : "messages")"
        }
    }

    struct DeleteResult: Codable, Equatable, Sendable {
        let id: String
        let deleted: Bool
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

    #if canImport(AppKit) && canImport(CoreImage)
    static func qrImage(from payload: String, scale: CGFloat = 10) -> NSImage? {
        let trimmed = payload.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(trimmed.utf8)
        filter.correctionLevel = "M"
        guard let base = filter.outputImage else { return nil }
        let scaled = base.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
        let context = CIContext(options: [.useSoftwareRenderer: false])
        guard let cgImage = context.createCGImage(scaled, from: scaled.extent) else { return nil }
        return NSImage(
            cgImage: cgImage,
            size: NSSize(width: scaled.extent.width / 2, height: scaled.extent.height / 2)
        )
    }
    #endif
}

private struct LinePutGrantsPayload: Encodable {
    let grants: [HerdrLine.GrantUpdate]
}

extension HerdrClient {
    func lineAccounts() async throws -> HerdrLine.AccountsResponse {
        try await get("/api/integrations/line/accounts", timeout: 10)
    }

    func lineCreateAccount(_ payload: HerdrLine.CreateRequest) async throws -> HerdrLine.Account {
        let body = try JSONEncoder().encode(payload)
        return try await send(
            request("/api/integrations/line/accounts", method: "POST", body: body, timeout: 25)
        )
    }

    func lineUpdateAccount(
        accountId: String,
        _ payload: HerdrLine.PatchRequest
    ) async throws -> HerdrLine.Account {
        let safeId = try HerdrLine.validatedId(accountId)
        let body = try JSONEncoder().encode(payload)
        return try await send(
            request("/api/integrations/line/accounts/\(safeId)", method: "PATCH", body: body, timeout: 20)
        )
    }

    @discardableResult
    func lineDeleteAccount(accountId: String) async throws -> HerdrLine.DeleteResult {
        let safeId = try HerdrLine.validatedId(accountId)
        return try await send(
            request("/api/integrations/line/accounts/\(safeId)", method: "DELETE", body: nil, timeout: 15)
        )
    }

    func lineTestAccount(accountId: String) async throws -> HerdrLine.TestResult {
        let safeId = try HerdrLine.validatedId(accountId)
        return try await post("/api/integrations/line/accounts/\(safeId)/test", [:], timeout: 25)
    }

    func lineSyncAccount(accountId: String) async throws -> HerdrLine.SyncResult {
        let safeId = try HerdrLine.validatedId(accountId)
        return try await post("/api/integrations/line/accounts/\(safeId)/sync", [:], timeout: 30)
    }

    func lineConnect(accountId: String) async throws -> HerdrLine.Account {
        let safeId = try HerdrLine.validatedId(accountId)
        return try await post("/api/integrations/line/accounts/\(safeId)/connect", [:], timeout: 15)
    }

    func lineDisconnect(accountId: String) async throws -> HerdrLine.Account {
        let safeId = try HerdrLine.validatedId(accountId)
        return try await post("/api/integrations/line/accounts/\(safeId)/disconnect", [:], timeout: 15)
    }

    func lineGrants(accountId: String) async throws -> HerdrLine.GrantsResponse {
        let safeId = try HerdrLine.validatedId(accountId)
        return try await get("/api/integrations/line/accounts/\(safeId)/grants", timeout: 10)
    }

    func lineUpdateGrants(
        accountId: String,
        grants: [HerdrLine.GrantUpdate]
    ) async throws -> HerdrLine.Account {
        let safeId = try HerdrLine.validatedId(accountId)
        let body = try JSONEncoder().encode(LinePutGrantsPayload(grants: grants))
        return try await send(
            request("/api/integrations/line/accounts/\(safeId)/grants", method: "PUT", body: body, timeout: 15)
        )
    }

    func lineSetGrant(
        accountId: String,
        botName: String,
        access: HerdrLine.AccessLevel,
        allowGroups: Bool,
        chatAllowlist: [String]? = nil
    ) async throws -> HerdrLine.Account {
        try await lineUpdateGrants(
            accountId: accountId,
            grants: [
                HerdrLine.GrantUpdate(
                    botName: botName,
                    access: access,
                    allowGroups: allowGroups,
                    chatAllowlist: chatAllowlist
                ),
            ]
        )
    }

    func lineDeleteGrant(accountId: String, botName: String) async throws -> HerdrLine.Account {
        try await lineSetGrant(
            accountId: accountId,
            botName: botName,
            access: .none,
            allowGroups: false,
            chatAllowlist: nil
        )
    }

    func lineChats(accountId: String, limit: Int? = nil) async throws -> HerdrLine.ChatsResponse {
        let safeId = try HerdrLine.validatedId(accountId)
        let path: String
        if let limit {
            path = "/api/integrations/line/accounts/\(safeId)/chats?limit=\(max(1, limit))"
        } else {
            path = "/api/integrations/line/accounts/\(safeId)/chats"
        }
        return try await get(path, timeout: 10)
    }

    func lineMessages(
        accountId: String,
        chatId: String,
        limit: Int? = nil
    ) async throws -> HerdrLine.MessagesResponse {
        let safeId = try HerdrLine.validatedId(accountId)
        let safeChatId = try HerdrLine.validatedChatId(chatId)
        var components = URLComponents()
        components.path = "/api/integrations/line/accounts/\(safeId)/messages"
        var queryItems = [URLQueryItem(name: "chat_id", value: safeChatId)]
        if let limit {
            queryItems.append(URLQueryItem(name: "limit", value: String(max(1, limit))))
        }
        components.queryItems = queryItems
        guard let path = components.string else { throw Failure.invalidURL }
        return try await get(path, timeout: 10)
    }

    func lineDrafts(accountId: String? = nil) async throws -> HerdrLine.DraftsResponse {
        let path: String
        if let accountId {
            let safeId = try HerdrLine.validatedId(accountId)
            path = "/api/integrations/line/drafts?account_id=\(safeId)"
        } else {
            path = "/api/integrations/line/drafts"
        }
        return try await get(path, timeout: 10)
    }

    func lineApproveDraft(draftId: String) async throws -> HerdrLine.OutboundDraft {
        let safeId = try HerdrLine.validatedId(draftId)
        return try await post("/api/integrations/line/drafts/\(safeId)/approve", [:], timeout: 35)
    }

    func lineRejectDraft(
        draftId: String,
        reason: String? = nil,
        dismissApproved: Bool = false
    ) async throws -> HerdrLine.OutboundDraft {
        let safeId = try HerdrLine.validatedId(draftId)
        var body: [String: Any] = [:]
        if dismissApproved { body["dismiss_approved"] = true }
        if let reason, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["reason"] = reason
        }
        return try await post("/api/integrations/line/drafts/\(safeId)/reject", body, timeout: 15)
    }
}
