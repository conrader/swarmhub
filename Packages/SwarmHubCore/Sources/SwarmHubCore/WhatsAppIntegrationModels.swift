import Foundation

// The wire contract of `HerdrWorkspace/src/whatsapp_accounts.rs` and `whatsapp_integration.rs`.
// The server refuses unknown request fields, so requests carry only what was set.

/// Whom a WhatsApp number is for. A bot's own number wakes and answers as that bot.
public enum WhatsAppAccountPurpose: String, Codable, CaseIterable, Sendable {
    case bot
    case personal
    case shared
}

/// Who may write with a bot's own number.
public enum WhatsAppContactPolicy: String, Codable, CaseIterable, Identifiable, Sendable {
    case approvedOnly = "approved_only"
    case anyone

    public var id: Self { self }

    public var titleKey: String {
        switch self {
        case .approvedOnly: "Approved contacts only"
        case .anyone: "Anyone"
        }
    }

    public var detailKey: String {
        switch self {
        case .approvedOnly: "Only contacts you approved reach the bot. Others wait here for your decision."
        case .anyone: "Anyone who writes to this number reaches the bot, except blocked contacts."
        }
    }
}

public enum WhatsAppContactStatus: String, Codable, CaseIterable, Sendable {
    case approved
    /// Someone unknown wrote and waits for the person's decision.
    case request
    case blocked
}

/// When messages may wake the owner. Days count from Monday (1); none means every day.
public struct WhatsAppActiveHours: Codable, Equatable, Sendable {
    public var start: String
    public var end: String
    public var days: [Int]
    public var timezone: String?

    public init(start: String, end: String, days: [Int] = [], timezone: String? = nil) {
        self.start = start
        self.end = end
        self.days = days
        self.timezone = timezone
    }

    private enum CodingKeys: String, CodingKey {
        case start, end, days, timezone
    }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        start = try values.decode(String.self, forKey: .start)
        end = try values.decode(String.self, forKey: .end)
        days = try values.decodeIfPresent([Int].self, forKey: .days) ?? []
        timezone = try values.decodeIfPresent(String.self, forKey: .timezone)
    }

    public func encode(to encoder: Encoder) throws {
        var values = encoder.container(keyedBy: CodingKeys.self)
        try values.encode(start, forKey: .start)
        try values.encode(end, forKey: .end)
        if !days.isEmpty { try values.encode(days, forKey: .days) }
        try values.encodeIfPresent(timezone, forKey: .timezone)
    }
}

/// A setting that has a server default: a value of its own, or back to the default (`null` on the wire).
public enum WhatsAppSetting<Value: Encodable & Equatable & Sendable>: Encodable, Equatable, Sendable {
    case set(Value)
    case useDefault

    public func encode(to encoder: Encoder) throws {
        var value = encoder.singleValueContainer()
        switch self {
        case .set(let wanted): try value.encode(wanted)
        case .useDefault: try value.encodeNil()
        }
    }
}

/// One WhatsApp number as the server lists it. Servers without bot-owned numbers leave the ownership fields out:
/// their accounts read as personal ones.
public struct WhatsAppAccount: Decodable, Equatable, Identifiable, Sendable {
    public static let relinkRequiredStatus = "relink_required"

    public let id: String
    public let label: String
    public let phoneNumber: String?
    public let jid: String?
    public let status: String
    public let enabled: Bool
    public let lastError: String?
    public let purpose: WhatsAppAccountPurpose
    public let ownerBotID: String?
    public let ownerBotName: String?
    public let contactPolicy: WhatsAppContactPolicy
    public let inboundWakeEnabled: Bool
    /// The number's own send limits per 10 minutes; nil means the server's defaults.
    public let rateLimitAccount10m: Int?
    public let rateLimitChat10m: Int?
    public let activeHours: WhatsAppActiveHours?
    /// The phone unlinked this number. Its history, contacts and settings are kept until it is linked again.
    public let needsRelink: Bool
    /// Unknown senders waiting for a decision.
    public let contactRequests: Int
    public let pairingCode: String?
    public let pairingCodeExpiresMs: Int64?

    public var isBotOwned: Bool { purpose == .bot }
    public var isConnected: Bool { status == "connected" }
    public var isUnlinked: Bool { jid == nil && phoneNumber == nil }

    private enum CodingKeys: String, CodingKey {
        case id, label, jid, status, enabled, purpose
        case phoneNumber = "phone_number"
        case lastError = "last_error"
        case ownerBotID = "owner_bot_id"
        case ownerBotName = "owner_bot_name"
        case contactPolicy = "contact_policy"
        case inboundWakeEnabled = "inbound_wake_enabled"
        case rateLimitAccount10m = "rate_limit_account_10m"
        case rateLimitChat10m = "rate_limit_chat_10m"
        case activeHours = "active_hours"
        case needsRelink = "needs_relink"
        case contactRequests = "contact_requests"
        case pairingCode = "pairing_code"
        case pairingCodeExpiresMs = "pairing_code_expires_ms"
    }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        id = try values.decode(String.self, forKey: .id)
        label = try values.decodeIfPresent(String.self, forKey: .label) ?? ""
        phoneNumber = try values.decodeIfPresent(String.self, forKey: .phoneNumber)
        jid = try values.decodeIfPresent(String.self, forKey: .jid)
        let status = try values.decodeIfPresent(String.self, forKey: .status) ?? "disconnected"
        self.status = status
        enabled = try values.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        lastError = try values.decodeIfPresent(String.self, forKey: .lastError)
        purpose = try values.decodeIfPresent(String.self, forKey: .purpose)
            .flatMap(WhatsAppAccountPurpose.init(rawValue:)) ?? .personal
        ownerBotID = try values.decodeIfPresent(String.self, forKey: .ownerBotID)
        ownerBotName = try values.decodeIfPresent(String.self, forKey: .ownerBotName)
        // An unknown policy of a newer server must not read as the open one.
        contactPolicy = try values.decodeIfPresent(String.self, forKey: .contactPolicy)
            .map { WhatsAppContactPolicy(rawValue: $0) ?? .approvedOnly } ?? .anyone
        inboundWakeEnabled = try values.decodeIfPresent(Bool.self, forKey: .inboundWakeEnabled) ?? true
        rateLimitAccount10m = try values.decodeIfPresent(Int.self, forKey: .rateLimitAccount10m)
        rateLimitChat10m = try values.decodeIfPresent(Int.self, forKey: .rateLimitChat10m)
        activeHours = try values.decodeIfPresent(WhatsAppActiveHours.self, forKey: .activeHours)
        needsRelink = try values.decodeIfPresent(Bool.self, forKey: .needsRelink)
            ?? (status == Self.relinkRequiredStatus)
        contactRequests = try values.decodeIfPresent(Int.self, forKey: .contactRequests) ?? 0
        pairingCode = try values.decodeIfPresent(String.self, forKey: .pairingCode)
        pairingCodeExpiresMs = try values.decodeIfPresent(Int64.self, forKey: .pairingCodeExpiresMs)
    }
}

public struct WhatsAppAccountListing: Decodable, Equatable, Sendable {
    public let accounts: [WhatsAppAccount]
    public let bots: [String]

    private enum CodingKeys: String, CodingKey {
        case accounts, bots
    }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        accounts = try values.decodeIfPresent([WhatsAppAccount].self, forKey: .accounts) ?? []
        bots = try values.decodeIfPresent([String].self, forKey: .bots) ?? []
    }
}

/// A bot has at most one WhatsApp number of its own.
public enum WhatsAppNumberOwnership {
    /// Bots that have a number already, by name.
    public static func botsWithNumber(in accounts: [WhatsAppAccount]) -> [String] {
        accounts.filter(\.isBotOwned).compactMap(\.ownerBotName)
            .sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
    }

    /// Bots that can still get a number, in the order given. `keeping`: the account whose own bot stays in the list.
    public static func availableBots(
        _ bots: [String], accounts: [WhatsAppAccount], keeping accountID: String? = nil
    ) -> [String] {
        let taken = Set(botsWithNumber(in: accounts.filter { $0.id != accountID }).map { $0.lowercased() })
        return bots.filter { !taken.contains($0.lowercased()) }
    }
}

/// `POST /api/integrations/whatsapp/accounts`
public struct WhatsAppAccountCreateRequest: Encodable, Equatable, Sendable {
    /// The longest label the server takes.
    public static let maxLabelLength = 80

    public var label: String?
    public var ingestGroups: Bool?
    public var selfChatDrafts: Bool?
    /// Links by a code for this phone number instead of the QR.
    public var pairingPhone: String?
    public var purpose: WhatsAppAccountPurpose?
    /// The owner's id. The server takes the bot's name too.
    public var ownerBotID: String?
    public var contactPolicy: WhatsAppContactPolicy?
    public var inboundWakeEnabled: Bool?
    public var rateLimitAccount10m: Int?
    public var rateLimitChat10m: Int?
    public var activeHours: WhatsAppActiveHours?

    public init(
        label: String? = nil,
        ingestGroups: Bool? = nil,
        selfChatDrafts: Bool? = nil,
        pairingPhone: String? = nil,
        purpose: WhatsAppAccountPurpose? = nil,
        ownerBotID: String? = nil,
        contactPolicy: WhatsAppContactPolicy? = nil,
        inboundWakeEnabled: Bool? = nil,
        rateLimitAccount10m: Int? = nil,
        rateLimitChat10m: Int? = nil,
        activeHours: WhatsAppActiveHours? = nil
    ) {
        self.label = label
        self.ingestGroups = ingestGroups
        self.selfChatDrafts = selfChatDrafts
        self.pairingPhone = pairingPhone
        self.purpose = purpose
        self.ownerBotID = ownerBotID
        self.contactPolicy = contactPolicy
        self.inboundWakeEnabled = inboundWakeEnabled
        self.rateLimitAccount10m = rateLimitAccount10m
        self.rateLimitChat10m = rateLimitChat10m
        self.activeHours = activeHours
    }

    /// A number that belongs to `owner` (a bot's id or name).
    public static func bot(
        owner: String, label: String? = nil, contactPolicy: WhatsAppContactPolicy, inboundWakeEnabled: Bool
    ) -> Self {
        Self(
            label: String((label ?? owner).prefix(maxLabelLength)),
            ingestGroups: true,
            // The preview in the own chat is for a person who holds the phone.
            selfChatDrafts: false,
            purpose: .bot,
            ownerBotID: owner,
            contactPolicy: contactPolicy,
            inboundWakeEnabled: inboundWakeEnabled
        )
    }

    /// A personal or shared number. Names no purpose, so servers without bot-owned numbers take it too.
    public static func personal(label: String) -> Self {
        Self(label: String(label.prefix(maxLabelLength)), ingestGroups: true, selfChatDrafts: true)
    }

    private enum CodingKeys: String, CodingKey {
        case label, purpose
        case ingestGroups = "ingest_groups"
        case selfChatDrafts = "self_chat_drafts"
        case pairingPhone = "pairing_phone"
        case ownerBotID = "owner_bot_id"
        case contactPolicy = "contact_policy"
        case inboundWakeEnabled = "inbound_wake_enabled"
        case rateLimitAccount10m = "rate_limit_account_10m"
        case rateLimitChat10m = "rate_limit_chat_10m"
        case activeHours = "active_hours"
    }
}

/// `PATCH /api/integrations/whatsapp/accounts/{id}`. A field left nil stays as it is.
public struct WhatsAppAccountUpdate: Encodable, Equatable, Sendable {
    public var label: String?
    public var enabled: Bool?
    public var ingestGroups: Bool?
    public var selfChatDrafts: Bool?
    public var purpose: WhatsAppAccountPurpose?
    /// The owner's id. The server takes the bot's name too.
    public var ownerBotID: String?
    public var contactPolicy: WhatsAppContactPolicy?
    public var inboundWakeEnabled: Bool?
    public var rateLimitAccount10m: WhatsAppSetting<Int>?
    public var rateLimitChat10m: WhatsAppSetting<Int>?
    public var activeHours: WhatsAppSetting<WhatsAppActiveHours>?

    public init(
        label: String? = nil,
        enabled: Bool? = nil,
        ingestGroups: Bool? = nil,
        selfChatDrafts: Bool? = nil,
        purpose: WhatsAppAccountPurpose? = nil,
        ownerBotID: String? = nil,
        contactPolicy: WhatsAppContactPolicy? = nil,
        inboundWakeEnabled: Bool? = nil,
        rateLimitAccount10m: WhatsAppSetting<Int>? = nil,
        rateLimitChat10m: WhatsAppSetting<Int>? = nil,
        activeHours: WhatsAppSetting<WhatsAppActiveHours>? = nil
    ) {
        self.label = label
        self.enabled = enabled
        self.ingestGroups = ingestGroups
        self.selfChatDrafts = selfChatDrafts
        self.purpose = purpose
        self.ownerBotID = ownerBotID
        self.contactPolicy = contactPolicy
        self.inboundWakeEnabled = inboundWakeEnabled
        self.rateLimitAccount10m = rateLimitAccount10m
        self.rateLimitChat10m = rateLimitChat10m
        self.activeHours = activeHours
    }

    private enum CodingKeys: String, CodingKey {
        case label, enabled, purpose
        case ingestGroups = "ingest_groups"
        case selfChatDrafts = "self_chat_drafts"
        case ownerBotID = "owner_bot_id"
        case contactPolicy = "contact_policy"
        case inboundWakeEnabled = "inbound_wake_enabled"
        case rateLimitAccount10m = "rate_limit_account_10m"
        case rateLimitChat10m = "rate_limit_chat_10m"
        case activeHours = "active_hours"
    }
}

// MARK: - Linking

/// Body of `POST …/{id}/pairing-code` and `POST …/{id}/relink`. Without a number, relink shows a QR code.
public struct WhatsAppLinkRequest: Encodable, Equatable, Sendable {
    public var phoneNumber: String?

    public init(phoneNumber: String? = nil) {
        self.phoneNumber = phoneNumber
    }

    private enum CodingKeys: String, CodingKey {
        case phoneNumber = "phone_number"
    }
}

/// Answer of `POST …/{id}/pairing-code` and `POST …/{id}/relink`. The code itself follows in `WhatsAppPairingStatus`.
public struct WhatsAppLinkStarted: Decodable, Equatable, Sendable {
    public let accountID: String
    public let status: String
    /// Digits without `+`; only when linking by code.
    public let pairingPhone: String?

    private enum CodingKeys: String, CodingKey {
        case status
        case accountID = "account_id"
        case pairingPhone = "pairing_phone"
    }
}

/// `GET …/{id}/qr`: the QR and, once asked for, the code to type on the phone.
public struct WhatsAppPairingStatus: Decodable, Equatable, Sendable {
    public let accountID: String
    public let status: String
    public let qr: String?
    public let expiresMs: Int64?
    public let pairingCode: String?
    public let pairingCodeExpiresMs: Int64?
    public let pairingPhone: String?
    public let lastError: String?

    public var isLinked: Bool { status == "connected" }
    /// The server still tries to link the number.
    public var isRunning: Bool { status == "pairing" || status == "reconnecting" }

    private enum CodingKeys: String, CodingKey {
        case status, qr
        case accountID = "account_id"
        case expiresMs = "expires_ms"
        case pairingCode = "pairing_code"
        case pairingCodeExpiresMs = "pairing_code_expires_ms"
        case pairingPhone = "pairing_phone"
        case lastError = "last_error"
    }
}

/// Phone numbers and codes the way the server and WhatsApp write them.
public enum WhatsAppPhoneNumber {
    /// Digits of an international number without `+`, or nil when the server would refuse it.
    public static func digits(_ raw: String) -> String? {
        var body = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if body.hasPrefix("+") { body.removeFirst() }
        let digits = body.filter { !$0.isWhitespace && !"-().".contains($0) }
        guard (8...15).contains(digits.count), !digits.hasPrefix("0"),
              digits.utf8.allSatisfy({ (48...57).contains($0) }) else { return nil }
        return digits
    }

    /// `ABCD1234` as WhatsApp shows it: `ABCD-1234`.
    public static func displayCode(_ code: String) -> String {
        let trimmed = code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count == 8, !trimmed.contains("-") else { return trimmed }
        return "\(trimmed.prefix(4))-\(trimmed.suffix(4))"
    }
}

// MARK: - Contacts

/// One person of a bot's number: approved, waiting for a decision, or blocked.
public struct WhatsAppContact: Decodable, Equatable, Identifiable, Sendable {
    public let id: String
    public let accountID: String
    /// Digits without `+`. Someone known only by their WhatsApp id has none.
    public let phone: String?
    public let lid: String?
    public let label: String
    /// Whether their messages reach the bot.
    public let mayWake: Bool
    /// Whether the bot may write to them.
    public let maySend: Bool
    public let activeHours: WhatsAppActiveHours?
    public let status: WhatsAppContactStatus
    public let createdMs: Int64
    public let updatedMs: Int64

    public var displayPhone: String? { phone.map { "+\($0)" } }

    private enum CodingKeys: String, CodingKey {
        case id, phone, lid, label, status
        case accountID = "account_id"
        case mayWake = "may_wake"
        case maySend = "may_send"
        case activeHours = "active_hours"
        case createdMs = "created_ms"
        case updatedMs = "updated_ms"
    }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        id = try values.decode(String.self, forKey: .id)
        accountID = try values.decodeIfPresent(String.self, forKey: .accountID) ?? ""
        phone = try values.decodeIfPresent(String.self, forKey: .phone)
        lid = try values.decodeIfPresent(String.self, forKey: .lid)
        label = try values.decodeIfPresent(String.self, forKey: .label) ?? ""
        mayWake = try values.decodeIfPresent(Bool.self, forKey: .mayWake) ?? false
        maySend = try values.decodeIfPresent(Bool.self, forKey: .maySend) ?? false
        activeHours = try values.decodeIfPresent(WhatsAppActiveHours.self, forKey: .activeHours)
        // An unknown status of a newer server must not read as an approval.
        status = WhatsAppContactStatus(rawValue: try values.decode(String.self, forKey: .status)) ?? .request
        createdMs = try values.decodeIfPresent(Int64.self, forKey: .createdMs) ?? 0
        updatedMs = try values.decodeIfPresent(Int64.self, forKey: .updatedMs) ?? 0
    }
}

public struct WhatsAppContactListing: Decodable, Equatable, Sendable {
    public let contacts: [WhatsAppContact]
}

/// Body of `POST …/{id}/contacts` (needs `phone`; approves unless `status` says otherwise) and
/// `PATCH …/{id}/contacts/{contact}`. A field left nil stays as it is.
public struct WhatsAppContactChange: Encodable, Equatable, Sendable {
    public var phone: String?
    public var label: String?
    public var mayWake: Bool?
    public var maySend: Bool?
    public var status: WhatsAppContactStatus?
    public var activeHours: WhatsAppSetting<WhatsAppActiveHours>?

    public init(
        phone: String? = nil,
        label: String? = nil,
        mayWake: Bool? = nil,
        maySend: Bool? = nil,
        status: WhatsAppContactStatus? = nil,
        activeHours: WhatsAppSetting<WhatsAppActiveHours>? = nil
    ) {
        self.phone = phone
        self.label = label
        self.mayWake = mayWake
        self.maySend = maySend
        self.status = status
        self.activeHours = activeHours
    }

    private enum CodingKeys: String, CodingKey {
        case phone, label, status
        case mayWake = "may_wake"
        case maySend = "may_send"
        case activeHours = "active_hours"
    }
}
