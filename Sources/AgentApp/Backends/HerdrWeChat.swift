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

/// Models and helpers for SwarmHub's native WeChat integration
/// (WeCom, WeChat Official Account, and Personal Browser Box bridge).
enum HerdrWeChat {
    enum Mode: String, Codable, CaseIterable, Identifiable, Sendable {
        case wecom = "wecom"
        case officialAccount = "official_account"
        case browserBridge = "browser_bridge"

        var id: String { rawValue }

        var badgeTitle: String {
            switch self {
            case .wecom: "WeCom"
            case .officialAccount: "Official"
            case .browserBridge: "Personal"
            }
        }

        var displayName: String {
            switch self {
            case .wecom: "WeCom"
            case .officialAccount: "Official Account"
            case .browserBridge: "Personal (Legacy Web WeChat)"
            }
        }

        var pickerTitle: String {
            switch self {
            case .wecom: "WeCom (Recommended)"
            case .officialAccount: "Official Account"
            case .browserBridge: "Personal (Legacy Web WeChat)"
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
                throw DecodingError.dataCorruptedError(in: container, debugDescription: "Invalid WeChat access level: \(raw)")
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
        let corpId: String?
        let agentId: Int64?
        let appId: String?
        let accountHandle: String?
        let displayName: String?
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
            Mode(rawValue: mode.lowercased()) ?? .wecom
        }

        var isWecom: Bool { accountMode == .wecom }
        var isOfficialAccount: Bool { accountMode == .officialAccount }
        var isBrowserBridge: Bool { accountMode == .browserBridge }
        var usesWebhook: Bool { isWecom || isOfficialAccount }
        var canSync: Bool { isBrowserBridge }
        var modeBadge: String { accountMode.badgeTitle }

        var handle: String? {
            if let accountHandle {
                let clean = accountHandle.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { return clean }
            }
            if let corpId {
                let clean = corpId.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty {
                    if let agentId {
                        return "Corp \(clean) · Agent \(agentId)"
                    }
                    return "Corp \(clean)"
                }
            }
            if let appId {
                let clean = appId.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty {
                    return "App \(clean)"
                }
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
            switch accountMode {
            case .wecom: return "WeCom"
            case .officialAccount: return "WeChat Official Account"
            case .browserBridge: return "WeChat Personal"
            }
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

    struct ConnectReadiness: Equatable, Sendable {
        let canSubmit: Bool
        let collapsesAdvancedBridge: Bool
        let showsBridgeHint: Bool

        static func evaluate(
            mode: Mode,
            bridgeReady: Bool,
            bridgeHint: String?,
            corpId: String = "",
            agentIdText: String = "",
            corpSecret: String = "",
            appId: String = "",
            appSecret: String = "",
            bridgeUrl: String = "",
            saving: Bool = false
        ) -> ConnectReadiness {
            let trimmedBridgeUrl = bridgeUrl.trimmingCharacters(in: .whitespacesAndNewlines)
            let canSubmit: Bool
            if saving {
                canSubmit = false
            } else {
                switch mode {
                case .wecom:
                    let parsedAgentId = Int64(agentIdText.trimmingCharacters(in: .whitespacesAndNewlines))
                    canSubmit = !corpId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        && (parsedAgentId ?? 0) > 0
                        && !corpSecret.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                case .officialAccount:
                    canSubmit = !appId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        && !appSecret.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                case .browserBridge:
                    canSubmit = bridgeReady || !trimmedBridgeUrl.isEmpty
                }
            }
            let hasHint = !(bridgeHint?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
            return ConnectReadiness(
                canSubmit: canSubmit,
                collapsesAdvancedBridge: mode == .browserBridge && bridgeReady,
                showsBridgeHint: mode == .browserBridge && !bridgeReady && hasHint
            )
        }
    }

    struct AccountsResponse: Codable, Equatable, Sendable {
        let accounts: [Account]
        let bots: [String]
        let vaultConfigured: Bool
        let wecomReady: Bool
        let officialAccountReady: Bool
        let bridgeReady: Bool
        let bridgeHint: String?
    }

    struct CreateRequest: Encodable, Equatable, Sendable {
        var mode: Mode? = nil
        var label: String? = nil
        var corpId: String? = nil
        var agentId: Int64? = nil
        var corpSecret: String? = nil
        var appId: String? = nil
        var appSecret: String? = nil
        var callbackToken: String? = nil
        var encodingAesKey: String? = nil
        var accountHandle: String? = nil
        var displayName: String? = nil
        var webhookUrl: String? = nil
        var bridgeUrl: String? = nil
        var bridgeToken: String? = nil
        var sessionMode: String? = nil
        var sessionToken: String? = nil
        var ingestGroups: Bool? = nil

        enum CodingKeys: String, CodingKey {
            case mode, label
            case corpId = "corp_id"
            case agentId = "agent_id"
            case corpSecret = "corp_secret"
            case appId = "app_id"
            case appSecret = "app_secret"
            case callbackToken = "callback_token"
            case encodingAesKey = "encoding_aes_key"
            case accountHandle = "account_handle"
            case displayName = "display_name"
            case webhookUrl = "webhook_url"
            case bridgeUrl = "bridge_url"
            case bridgeToken = "bridge_token"
            case sessionMode = "session_mode"
            case sessionToken = "session_token"
            case ingestGroups = "ingest_groups"
        }

        static func wecom(
            corpId: String,
            agentId: Int64,
            corpSecret: String,
            callbackToken: String? = nil,
            encodingAesKey: String? = nil,
            label: String? = nil,
            accountHandle: String? = nil,
            displayName: String? = nil,
            webhookUrl: String? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .wecom,
                label: nonEmpty(label),
                corpId: corpId.trimmingCharacters(in: .whitespacesAndNewlines),
                agentId: agentId,
                corpSecret: corpSecret.trimmingCharacters(in: .whitespacesAndNewlines),
                callbackToken: nonEmpty(callbackToken),
                encodingAesKey: nonEmpty(encodingAesKey),
                accountHandle: nonEmpty(accountHandle),
                displayName: nonEmpty(displayName),
                webhookUrl: nonEmpty(webhookUrl),
                ingestGroups: ingestGroups
            )
        }

        static func officialAccount(
            appId: String,
            appSecret: String,
            callbackToken: String? = nil,
            encodingAesKey: String? = nil,
            label: String? = nil,
            accountHandle: String? = nil,
            displayName: String? = nil,
            webhookUrl: String? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .officialAccount,
                label: nonEmpty(label),
                appId: appId.trimmingCharacters(in: .whitespacesAndNewlines),
                appSecret: appSecret.trimmingCharacters(in: .whitespacesAndNewlines),
                callbackToken: nonEmpty(callbackToken),
                encodingAesKey: nonEmpty(encodingAesKey),
                accountHandle: nonEmpty(accountHandle),
                displayName: nonEmpty(displayName),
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
        var corpId: String? = nil
        var agentId: Int64? = nil
        var corpSecret: String? = nil
        var appId: String? = nil
        var appSecret: String? = nil
        var callbackToken: String? = nil
        var encodingAesKey: String? = nil
        var accountHandle: String? = nil
        var displayName: String? = nil
        var webhookUrl: String? = nil
        var bridgeUrl: String? = nil
        var bridgeToken: String? = nil
        var sessionMode: String? = nil

        enum CodingKeys: String, CodingKey {
            case label, enabled
            case ingestGroups = "ingest_groups"
            case corpId = "corp_id"
            case agentId = "agent_id"
            case corpSecret = "corp_secret"
            case appId = "app_id"
            case appSecret = "app_secret"
            case callbackToken = "callback_token"
            case encodingAesKey = "encoding_aes_key"
            case accountHandle = "account_handle"
            case displayName = "display_name"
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
        let corpId: String?
        let agentId: Int64?
        let appId: String?
        let accountHandle: String?
        let displayName: String?
        let expiresInSecs: Int64?
        let status: String?
        let error: String?

        var summaryMessage: String {
            if ok {
                if let displayName {
                    let clean = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !clean.isEmpty {
                        if let accountHandle {
                            let cleanHandle = accountHandle.trimmingCharacters(in: .whitespacesAndNewlines)
                            if !cleanHandle.isEmpty {
                                return "Connected as \(clean) (\(cleanHandle))"
                            }
                        }
                        return "Connected as \(clean)"
                    }
                }
                if let accountHandle {
                    let cleanHandle = accountHandle.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !cleanHandle.isEmpty {
                        return "Connected as \(cleanHandle)"
                    }
                }
                if let corpId {
                    let cleanCorp = corpId.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !cleanCorp.isEmpty {
                        if let agentId {
                            return "Connected to WeCom \(cleanCorp) (Agent \(agentId))"
                        }
                        return "Connected to WeCom \(cleanCorp)"
                    }
                }
                if let appId {
                    let cleanApp = appId.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !cleanApp.isEmpty {
                        return "Connected to Official Account \(cleanApp)"
                    }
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
                      || $0 == 45 || $0 == 95 || $0 == 46 || $0 == 58 || $0 == 64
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

private struct WeChatPutGrantsPayload: Encodable {
    let grants: [HerdrWeChat.GrantUpdate]
}

extension HerdrClient {
    func wechatAccounts() async throws -> HerdrWeChat.AccountsResponse {
        try await get("/api/integrations/wechat/accounts", timeout: 10)
    }

    func wechatCreateAccount(_ payload: HerdrWeChat.CreateRequest) async throws -> HerdrWeChat.Account {
        let body = try JSONEncoder().encode(payload)
        return try await send(
            request("/api/integrations/wechat/accounts", method: "POST", body: body, timeout: 25)
        )
    }

    func wechatUpdateAccount(
        accountId: String,
        _ payload: HerdrWeChat.PatchRequest
    ) async throws -> HerdrWeChat.Account {
        let safeId = try HerdrWeChat.validatedId(accountId)
        let body = try JSONEncoder().encode(payload)
        return try await send(
            request("/api/integrations/wechat/accounts/\(safeId)", method: "PATCH", body: body, timeout: 20)
        )
    }

    @discardableResult
    func wechatDeleteAccount(accountId: String) async throws -> HerdrWeChat.DeleteResult {
        let safeId = try HerdrWeChat.validatedId(accountId)
        return try await send(
            request("/api/integrations/wechat/accounts/\(safeId)", method: "DELETE", body: nil, timeout: 15)
        )
    }

    func wechatTestAccount(accountId: String) async throws -> HerdrWeChat.TestResult {
        let safeId = try HerdrWeChat.validatedId(accountId)
        return try await post("/api/integrations/wechat/accounts/\(safeId)/test", [:], timeout: 25)
    }

    func wechatSyncAccount(accountId: String) async throws -> HerdrWeChat.SyncResult {
        let safeId = try HerdrWeChat.validatedId(accountId)
        return try await post("/api/integrations/wechat/accounts/\(safeId)/sync", [:], timeout: 30)
    }

    func wechatConnect(accountId: String) async throws -> HerdrWeChat.Account {
        let safeId = try HerdrWeChat.validatedId(accountId)
        return try await post("/api/integrations/wechat/accounts/\(safeId)/connect", [:], timeout: 15)
    }

    func wechatDisconnect(accountId: String) async throws -> HerdrWeChat.Account {
        let safeId = try HerdrWeChat.validatedId(accountId)
        return try await post("/api/integrations/wechat/accounts/\(safeId)/disconnect", [:], timeout: 15)
    }

    func wechatGrants(accountId: String) async throws -> HerdrWeChat.GrantsResponse {
        let safeId = try HerdrWeChat.validatedId(accountId)
        return try await get("/api/integrations/wechat/accounts/\(safeId)/grants", timeout: 10)
    }

    func wechatUpdateGrants(
        accountId: String,
        grants: [HerdrWeChat.GrantUpdate]
    ) async throws -> HerdrWeChat.Account {
        let safeId = try HerdrWeChat.validatedId(accountId)
        let body = try JSONEncoder().encode(WeChatPutGrantsPayload(grants: grants))
        return try await send(
            request("/api/integrations/wechat/accounts/\(safeId)/grants", method: "PUT", body: body, timeout: 15)
        )
    }

    func wechatSetGrant(
        accountId: String,
        botName: String,
        access: HerdrWeChat.AccessLevel,
        allowGroups: Bool,
        chatAllowlist: [String]? = nil
    ) async throws -> HerdrWeChat.Account {
        try await wechatUpdateGrants(
            accountId: accountId,
            grants: [
                HerdrWeChat.GrantUpdate(
                    botName: botName,
                    access: access,
                    allowGroups: allowGroups,
                    chatAllowlist: chatAllowlist
                ),
            ]
        )
    }

    func wechatDeleteGrant(accountId: String, botName: String) async throws -> HerdrWeChat.Account {
        try await wechatSetGrant(
            accountId: accountId,
            botName: botName,
            access: .none,
            allowGroups: false,
            chatAllowlist: nil
        )
    }

    func wechatChats(accountId: String, limit: Int? = nil) async throws -> HerdrWeChat.ChatsResponse {
        let safeId = try HerdrWeChat.validatedId(accountId)
        let path: String
        if let limit {
            path = "/api/integrations/wechat/accounts/\(safeId)/chats?limit=\(max(1, limit))"
        } else {
            path = "/api/integrations/wechat/accounts/\(safeId)/chats"
        }
        return try await get(path, timeout: 10)
    }

    func wechatMessages(
        accountId: String,
        chatId: String,
        limit: Int? = nil
    ) async throws -> HerdrWeChat.MessagesResponse {
        let safeId = try HerdrWeChat.validatedId(accountId)
        let safeChatId = try HerdrWeChat.validatedChatId(chatId)
        var components = URLComponents()
        components.path = "/api/integrations/wechat/accounts/\(safeId)/messages"
        var queryItems = [URLQueryItem(name: "chat_id", value: safeChatId)]
        if let limit {
            queryItems.append(URLQueryItem(name: "limit", value: String(max(1, limit))))
        }
        components.queryItems = queryItems
        guard let path = components.string else { throw Failure.invalidURL }
        return try await get(path, timeout: 10)
    }

    func wechatDrafts(accountId: String? = nil) async throws -> HerdrWeChat.DraftsResponse {
        let path: String
        if let accountId {
            let safeId = try HerdrWeChat.validatedId(accountId)
            path = "/api/integrations/wechat/drafts?account_id=\(safeId)"
        } else {
            path = "/api/integrations/wechat/drafts"
        }
        return try await get(path, timeout: 10)
    }

    func wechatApproveDraft(draftId: String) async throws -> HerdrWeChat.OutboundDraft {
        let safeId = try HerdrWeChat.validatedId(draftId)
        return try await post("/api/integrations/wechat/drafts/\(safeId)/approve", [:], timeout: 35)
    }

    func wechatRejectDraft(
        draftId: String,
        reason: String? = nil,
        dismissApproved: Bool = false
    ) async throws -> HerdrWeChat.OutboundDraft {
        let safeId = try HerdrWeChat.validatedId(draftId)
        var body: [String: Any] = [:]
        if dismissApproved { body["dismiss_approved"] = true }
        if let reason, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["reason"] = reason
        }
        return try await post("/api/integrations/wechat/drafts/\(safeId)/reject", body, timeout: 15)
    }
}
