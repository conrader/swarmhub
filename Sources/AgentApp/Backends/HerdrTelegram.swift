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

/// Models and helpers for SwarmHub's native Telegram integration (Bot API and Personal MTProto).
enum HerdrTelegram {
    enum Mode: String, Codable, CaseIterable, Identifiable, Sendable {
        case botApi = "bot_api"
        case mtproto = "mtproto"

        var id: String { rawValue }

        var badgeTitle: String {
            switch self {
            case .botApi: "Bot"
            case .mtproto: "Personal"
            }
        }

        var displayName: String {
            switch self {
            case .botApi: "Bot API"
            case .mtproto: "Personal (MTProto)"
            }
        }
    }

    enum AccessLevel: String, Codable, CaseIterable, Identifiable, Sendable {
        case none = "none"
        case readOnly = "read_only"
        case readDraft = "read_draft"
        case readSend = "read_send"
        case sendOnly = "send_only"

        var id: String { rawValue }

        var title: String {
            switch self {
            case .none: "Off"
            case .readOnly: "Read only"
            case .readDraft: "Read & Draft"
            case .readSend: "Read & Send"
            case .sendOnly: "Send only"
            }
        }

        var integrationAccess: IntegrationAccess {
            switch self {
            case .none: .none
            case .readOnly: .read
            case .readDraft: .readDraft
            case .readSend: .readSend
            case .sendOnly: .sendOnly
            }
        }

        init?(integrationAccess: IntegrationAccess) {
            switch integrationAccess {
            case .none: self = .none
            case .read: self = .readOnly
            case .readDraft: self = .readDraft
            case .readSend: self = .readSend
            case .sendOnly: self = .sendOnly
            case .draftOnly, .readWrite, .comment, .write: return nil
            }
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.singleValueContainer()
            let raw = try container.decode(String.self).trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if raw == "read" {
                self = .readOnly
                return
            }
            guard let value = AccessLevel(rawValue: raw) else {
                throw DecodingError.dataCorruptedError(in: container, debugDescription: "Invalid Telegram access level: \(raw)")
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
        var canDismiss: Bool { status == "approved" }
        var createdAt: Date { Date(timeIntervalSince1970: Double(createdMs) / 1_000) }
    }

    struct Account: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let mode: String
        let label: String
        let botUserId: Int64?
        let username: String?
        let phoneNumber: String?
        let status: String
        let enabled: Bool
        let ingestGroups: Bool
        let updateOffset: Int64
        let lastConnectedMs: Int64?
        let lastPollMs: Int64?
        let lastError: String?
        let createdMs: Int64
        let updatedMs: Int64
        let chatCount: Int64
        let messageCount: Int64
        let qr: String?
        let qrExpiresMs: Int64?
        let mtprotoApiId: Int64?
        let mtprotoBridgeUrl: String?
        let mtprotoAuthMethod: String?
        let mtprotoHasSession: Bool
        let grants: [BotGrant]
        let pendingDrafts: [OutboundDraft]

        var accountMode: Mode {
            Mode(rawValue: mode.lowercased()) ?? .botApi
        }

        var isBotApi: Bool { accountMode == .botApi }
        var isMtproto: Bool { accountMode == .mtproto }
        var modeBadge: String { accountMode.badgeTitle }

        var handle: String? {
            if let username, !username.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                let clean = username.trimmingCharacters(in: .whitespacesAndNewlines)
                return clean.hasPrefix("@") ? clean : "@\(clean)"
            }
            if let phoneNumber, !phoneNumber.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return phoneNumber.trimmingCharacters(in: .whitespacesAndNewlines)
            }
            return nil
        }

        var displayName: String {
            let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty { return trimmed }
            return handle ?? (isMtproto ? "Telegram Personal" : "Telegram Bot")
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
        let botApiReady: Bool
        let mtprotoReady: Bool
        let mtprotoHint: String?
    }

    struct CreateRequest: Encodable, Equatable, Sendable {
        var mode: Mode? = nil
        var label: String? = nil
        var botToken: String? = nil
        var phoneNumber: String? = nil
        var apiId: Int64? = nil
        var apiHash: String? = nil
        var sessionString: String? = nil
        var authMethod: String? = nil
        var bridgeUrl: String? = nil
        var bridgeToken: String? = nil
        var ingestGroups: Bool? = nil

        enum CodingKeys: String, CodingKey {
            case mode, label
            case botToken = "bot_token"
            case phoneNumber = "phone_number"
            case apiId = "api_id"
            case apiHash = "api_hash"
            case sessionString = "session_string"
            case authMethod = "auth_method"
            case bridgeUrl = "bridge_url"
            case bridgeToken = "bridge_token"
            case ingestGroups = "ingest_groups"
        }

        static func botApi(
            botToken: String,
            label: String? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .botApi,
                label: nonEmpty(label),
                botToken: botToken.trimmingCharacters(in: .whitespacesAndNewlines),
                ingestGroups: ingestGroups
            )
        }

        static func mtproto(
            label: String? = nil,
            phoneNumber: String? = nil,
            apiId: Int64? = nil,
            apiHash: String? = nil,
            sessionString: String? = nil,
            authMethod: String? = nil,
            bridgeUrl: String? = nil,
            bridgeToken: String? = nil,
            ingestGroups: Bool = true
        ) -> CreateRequest {
            CreateRequest(
                mode: .mtproto,
                label: nonEmpty(label),
                phoneNumber: nonEmpty(phoneNumber),
                apiId: apiId,
                apiHash: nonEmpty(apiHash),
                sessionString: nonEmpty(sessionString),
                authMethod: nonEmpty(authMethod),
                bridgeUrl: nonEmpty(bridgeUrl),
                bridgeToken: nonEmpty(bridgeToken),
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
        var botToken: String? = nil
        var bridgeUrl: String? = nil

        enum CodingKeys: String, CodingKey {
            case label, enabled
            case ingestGroups = "ingest_groups"
            case botToken = "bot_token"
            case bridgeUrl = "bridge_url"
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
        let botUserId: Int64?
        let username: String?
        let status: String?
        let error: String?

        var summaryMessage: String {
            if ok {
                if let username, !username.isEmpty {
                    let handle = username.hasPrefix("@") ? username : "@\(username)"
                    return "Connected as \(handle)"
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
        let updateOffset: Int64?

        var summaryMessage: String {
            "Synced \(syncedMessages) \(syncedMessages == 1 ? "message" : "messages")"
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

private struct TelegramPutGrantsPayload: Encodable {
    let grants: [HerdrTelegram.GrantUpdate]
}

extension HerdrClient {
    func telegramAccounts() async throws -> HerdrTelegram.AccountsResponse {
        try await get("/api/integrations/telegram/accounts", timeout: 10)
    }

    func telegramCreateAccount(_ payload: HerdrTelegram.CreateRequest) async throws -> HerdrTelegram.Account {
        let body = try JSONEncoder().encode(payload)
        return try await send(
            request("/api/integrations/telegram/accounts", method: "POST", body: body, timeout: 25)
        )
    }

    func telegramUpdateAccount(
        accountId: String,
        _ payload: HerdrTelegram.PatchRequest
    ) async throws -> HerdrTelegram.Account {
        let safeId = try HerdrTelegram.validatedId(accountId)
        let body = try JSONEncoder().encode(payload)
        return try await send(
            request("/api/integrations/telegram/accounts/\(safeId)", method: "PATCH", body: body, timeout: 20)
        )
    }

    @discardableResult
    func telegramDeleteAccount(accountId: String) async throws -> HerdrTelegram.DeleteResult {
        let safeId = try HerdrTelegram.validatedId(accountId)
        return try await send(
            request("/api/integrations/telegram/accounts/\(safeId)", method: "DELETE", body: nil, timeout: 15)
        )
    }

    func telegramTestAccount(accountId: String) async throws -> HerdrTelegram.TestResult {
        let safeId = try HerdrTelegram.validatedId(accountId)
        return try await post("/api/integrations/telegram/accounts/\(safeId)/test", [:], timeout: 25)
    }

    func telegramSyncAccount(accountId: String) async throws -> HerdrTelegram.SyncResult {
        let safeId = try HerdrTelegram.validatedId(accountId)
        return try await post("/api/integrations/telegram/accounts/\(safeId)/sync", [:], timeout: 30)
    }

    func telegramConnect(accountId: String) async throws -> HerdrTelegram.Account {
        let safeId = try HerdrTelegram.validatedId(accountId)
        return try await post("/api/integrations/telegram/accounts/\(safeId)/connect", [:], timeout: 15)
    }

    func telegramDisconnect(accountId: String) async throws -> HerdrTelegram.Account {
        let safeId = try HerdrTelegram.validatedId(accountId)
        return try await post("/api/integrations/telegram/accounts/\(safeId)/disconnect", [:], timeout: 15)
    }

    func telegramGrants(accountId: String) async throws -> HerdrTelegram.GrantsResponse {
        let safeId = try HerdrTelegram.validatedId(accountId)
        return try await get("/api/integrations/telegram/accounts/\(safeId)/grants", timeout: 10)
    }

    func telegramUpdateGrants(
        accountId: String,
        grants: [HerdrTelegram.GrantUpdate]
    ) async throws -> HerdrTelegram.Account {
        let safeId = try HerdrTelegram.validatedId(accountId)
        let body = try JSONEncoder().encode(TelegramPutGrantsPayload(grants: grants))
        return try await send(
            request("/api/integrations/telegram/accounts/\(safeId)/grants", method: "PUT", body: body, timeout: 15)
        )
    }

    func telegramSetGrant(
        accountId: String,
        botName: String,
        access: HerdrTelegram.AccessLevel,
        allowGroups: Bool,
        chatAllowlist: [String]? = nil
    ) async throws -> HerdrTelegram.Account {
        try await telegramUpdateGrants(
            accountId: accountId,
            grants: [
                HerdrTelegram.GrantUpdate(
                    botName: botName,
                    access: access,
                    allowGroups: allowGroups,
                    chatAllowlist: chatAllowlist
                ),
            ]
        )
    }

    func telegramDrafts(accountId: String? = nil) async throws -> HerdrTelegram.DraftsResponse {
        let path: String
        if let accountId {
            let safeId = try HerdrTelegram.validatedId(accountId)
            path = "/api/integrations/telegram/drafts?account_id=\(safeId)"
        } else {
            path = "/api/integrations/telegram/drafts"
        }
        return try await get(path, timeout: 10)
    }

    func telegramApproveDraft(draftId: String) async throws -> HerdrTelegram.OutboundDraft {
        let safeId = try HerdrTelegram.validatedId(draftId)
        return try await post("/api/integrations/telegram/drafts/\(safeId)/approve", [:], timeout: 35)
    }

    func telegramRejectDraft(
        draftId: String,
        reason: String? = nil,
        dismissApproved: Bool = false
    ) async throws -> HerdrTelegram.OutboundDraft {
        let safeId = try HerdrTelegram.validatedId(draftId)
        var body: [String: Any] = [:]
        if dismissApproved { body["dismiss_approved"] = true }
        if let reason, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["reason"] = reason
        }
        return try await post("/api/integrations/telegram/drafts/\(safeId)/reject", body, timeout: 15)
    }
}
