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

/// Models and helpers for SwarmHub's native WhatsApp linked-device integration.
enum HerdrWhatsApp {
    enum Access: String, Codable, CaseIterable, Identifiable, Sendable {
        case none = "none"
        case read = "read"
        case readDraft = "read_draft"
        case readSend = "read_send"
        case sendOnly = "send_only"

        var id: String { rawValue }

        var title: String {
            switch self {
            case .none: "Off"
            case .read: "Read & Search"
            case .readDraft: "Read & Draft"
            case .readSend: "Read & Send"
            case .sendOnly: "Send only"
            }
        }
    }

    struct BotGrant: Codable, Equatable, Identifiable, Sendable {
        let botName: String
        let access: Access
        let allowGroups: Bool
        let updatedMs: Int64

        var id: String { botName.lowercased() }
    }

    enum DraftAction: CaseIterable, Sendable { case approve, reject, dismiss }

    struct OutboundDraft: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let accountId: String
        let botName: String
        let chatJid: String
        let recipientName: String
        let body: String
        let status: String
        let cardId: String?
        let providerMsgId: String?
        let error: String?
        let createdMs: Int64
        let updatedMs: Int64

        var recipientLabel: String { chatJid }
        var canApprove: Bool { status == "pending" }
        var canDismiss: Bool { status == "approved" }

        var createdAt: Date { Date(timeIntervalSince1970: Double(createdMs) / 1_000) }
    }

    struct Account: Codable, Equatable, Identifiable, Sendable {
        let id: String
        let label: String
        let phoneNumber: String?
        let jid: String?
        let status: String
        let enabled: Bool
        let ingestGroups: Bool
        let selfChatDrafts: Bool
        let lastConnectedMs: Int64?
        let lastError: String?
        let createdMs: Int64
        let updatedMs: Int64
        let chatCount: Int64
        let messageCount: Int64
        let qr: String?
        let qrExpiresMs: Int64?
        let grants: [BotGrant]
        var cleanupFailed: Bool?
        var remoteUnlinked: Bool?
        var deleted: Bool?
        let pendingDrafts: [OutboundDraft]

        var isLoggedOut: Bool { status == "logged_out" }
        var isPairing: Bool { status == "pairing" }
        var isConnected: Bool { status == "connected" }
        var isReconnecting: Bool { status == "reconnecting" }
        var isUnlinked: Bool { jid == nil && phoneNumber == nil }
        var canPause: Bool { isConnected || isReconnecting || isPairing }

        var statusLabel: String {
            switch status {
            case "connected": "Connected"
            case "pairing": "Scan QR"
            case "reconnecting": "Reconnecting"
            case "logged_out": lastError == nil ? "Unlinked" : "Retired"
            default: "Disconnected"
            }
        }

        func grant(for botName: String) -> BotGrant {
            if let existing = grants.first(where: { $0.botName.caseInsensitiveCompare(botName) == .orderedSame }) {
                return existing
            }
            return BotGrant(botName: botName, access: .none, allowGroups: false, updatedMs: 0)
        }
    }

    struct AccountsListing: Codable, Equatable, Sendable {
        let accounts: [Account]
        let bots: [String]
        let bridgeReady: Bool
        let bridgeDir: String
        let bridgeHint: String?
    }

    struct QrStatus: Codable, Equatable, Sendable {
        let accountId: String
        let status: String
        let qr: String?
        let expiresMs: Int64?
        let lastError: String?
    }

    struct DeleteResult: Codable, Equatable, Sendable {
        let id: String
        let deleted: Bool
        var alreadyLinked: Bool? = nil
        let remoteUnlinked: Bool?
        let lastError: String?
    }

    #if canImport(AppKit) && canImport(CoreImage)
    /// Generates a crisp nearest-neighbor QR code NSImage from a WhatsApp pairing payload.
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

extension HerdrClient {
    func whatsappAccounts() async throws -> HerdrWhatsApp.AccountsListing {
        try await get("/api/integrations/whatsapp/accounts", timeout: 10)
    }

    func whatsappCreateAccount(
        label: String,
        ingestGroups: Bool = true,
        selfChatDrafts: Bool = true
    ) async throws -> HerdrWhatsApp.Account {
        try await post(
            "/api/integrations/whatsapp/accounts",
            [
                "label": label,
                "ingest_groups": ingestGroups,
                "self_chat_drafts": selfChatDrafts,
            ],
            timeout: 15
        )
    }

    func whatsappQR(accountId: String) async throws -> HerdrWhatsApp.QrStatus {
        try await get("/api/integrations/whatsapp/accounts/\(accountId)/qr", timeout: 8)
    }

    func whatsappConnect(accountId: String) async throws -> HerdrWhatsApp.Account {
        try await post("/api/integrations/whatsapp/accounts/\(accountId)/connect", [:], timeout: 15)
    }

    func whatsappDisconnect(accountId: String) async throws -> HerdrWhatsApp.Account {
        try await post("/api/integrations/whatsapp/accounts/\(accountId)/disconnect", [:], timeout: 15)
    }

    func whatsappLogout(accountId: String) async throws -> HerdrWhatsApp.Account {
        try await post("/api/integrations/whatsapp/accounts/\(accountId)/logout", [:], timeout: 15)
    }

    @discardableResult
    func whatsappDeleteAccount(accountId: String, onlyUnlinked: Bool = false) async throws -> HerdrWhatsApp.DeleteResult {
        let suffix = onlyUnlinked ? "?only_unlinked=1" : ""
        return try await send(
            request("/api/integrations/whatsapp/accounts/\(accountId)\(suffix)", method: "DELETE", body: nil, timeout: 15)
        )
    }

    func whatsappUpdateAccount(
        accountId: String,
        label: String? = nil,
        enabled: Bool? = nil,
        ingestGroups: Bool? = nil,
        selfChatDrafts: Bool? = nil
    ) async throws -> HerdrWhatsApp.Account {
        var body: [String: Any] = [:]
        if let label { body["label"] = label }
        if let enabled { body["enabled"] = enabled }
        if let ingestGroups { body["ingest_groups"] = ingestGroups }
        if let selfChatDrafts { body["self_chat_drafts"] = selfChatDrafts }
        let data = try JSONSerialization.data(withJSONObject: body)
        return try await send(
            request("/api/integrations/whatsapp/accounts/\(accountId)", method: "PATCH", body: data, timeout: 15)
        )
    }

    func whatsappSetGrant(
        accountId: String,
        botName: String,
        access: HerdrWhatsApp.Access,
        allowGroups: Bool
    ) async throws -> HerdrWhatsApp.Account {
        let body: [String: Any] = [
            "bot_name": botName,
            "access": access.rawValue,
            "allow_groups": allowGroups,
        ]
        let data = try JSONSerialization.data(withJSONObject: body)
        return try await send(
            request("/api/integrations/whatsapp/accounts/\(accountId)/grants", method: "PUT", body: data, timeout: 15)
        )
    }

    func whatsappApproveDraft(draftId: String) async throws -> HerdrWhatsApp.OutboundDraft {
        try await post("/api/integrations/whatsapp/drafts/\(draftId)/approve", [:], timeout: 35)
    }

    func whatsappRejectDraft(draftId: String, reason: String? = nil, dismissApproved: Bool = false) async throws -> HerdrWhatsApp.OutboundDraft {
        var body: [String: Any] = [:]
        if dismissApproved { body["dismiss_approved"] = true }
        if let reason, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["reason"] = reason
        }
        return try await post("/api/integrations/whatsapp/drafts/\(draftId)/reject", body, timeout: 15)
    }
}
