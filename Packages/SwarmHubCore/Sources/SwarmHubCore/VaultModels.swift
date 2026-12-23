import Foundation

// MARK: - Vault Validation

/// Validation rules matching `HerdrWorkspace/src/vault.rs`.
public enum VaultValidation {
    public static let maxNameBytes = 80
    public static let maxSecretBytes = 4096

    /// Validates a 32-character lowercase hexadecimal Vault identifier (entry, request, or grant ID).
    public static func isValidHexID(_ id: String) -> Bool {
        id.utf8.count == 32 && id.utf8.allSatisfy { byte in
            (48...57).contains(byte) || (97...102).contains(byte)
        }
    }

    /// Validates a Vault secret name: 1–80 ASCII letters, numbers, spaces, dots, dashes, or underscores,
    /// without leading/trailing whitespace.
    public static func isValidName(_ raw: String) -> Bool {
        let name = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, name.utf8.count <= maxNameBytes, name == raw else {
            return false
        }
        return name.utf8.allSatisfy { byte in
            (48...57).contains(byte)
                || (65...90).contains(byte)
                || (97...122).contains(byte)
                || byte == 32 // ' '
                || byte == 46 // '.'
                || byte == 95 // '_'
                || byte == 45 // '-'
        }
    }

    /// Validates a Vault secret value: 1–4096 UTF-8 bytes on a single line with no control characters.
    public static func isValidValue(_ value: String) -> Bool {
        guard !value.isEmpty, value.utf8.count <= maxSecretBytes else { return false }
        return !value.unicodeScalars.contains { scalar in
            scalar.properties.generalCategory == .control
        }
    }
}

// MARK: - Vault Wire Models

/// Metadata for a single stored secret returned by `GET /api/vault` and Vault entry mutations.
/// Never carries the plaintext secret value.
public struct VaultEntry: Codable, Sendable, Equatable, Identifiable {
    public let id: String
    public let name: String
    public let revision: Int64
    public let updatedMs: Int64?

    public enum CodingKeys: String, CodingKey {
        case id, name, revision
        case updatedMs = "updated_ms"
    }

    public init(id: String, name: String, revision: Int64, updatedMs: Int64? = nil) {
        self.id = id
        self.name = name
        self.revision = revision
        self.updatedMs = updatedMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(String.self, "id")
        name = try c.decodeWire(String.self, "name")
        revision = try c.decodeWire(Int64.self, "revision")
        updatedMs = try c.decodeWireIfPresent(Int64.self, "updated_ms")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(name, forKey: .name)
        try c.encode(revision, forKey: .revision)
        try c.encodeIfPresent(updatedMs, forKey: .updatedMs)
    }
}

/// Connector binding metadata returned by `GET /api/vault`.
public struct VaultBinding: Codable, Sendable, Equatable, Identifiable {
    public let name: String
    public let usedBy: [String]
    public let present: Bool

    public var id: String { name.lowercased() }

    public enum CodingKeys: String, CodingKey {
        case name, present
        case usedBy = "used_by"
    }

    public init(name: String, usedBy: [String], present: Bool) {
        self.name = name
        self.usedBy = usedBy
        self.present = present
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        name = try c.decodeWire(String.self, "name")
        usedBy = try c.decodeWireIfPresent([String].self, "used_by") ?? []
        present = try c.decodeWireIfPresent(Bool.self, "present") ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(name, forKey: .name)
        try c.encode(usedBy, forKey: .usedBy)
        try c.encode(present, forKey: .present)
    }
}

/// Permanent per-bot grant returned in `GET /api/vault`.
public struct VaultGrant: Codable, Sendable, Equatable, Identifiable {
    public let id: String
    public let bot: String
    public let name: String

    public init(id: String, bot: String, name: String) {
        self.id = id
        self.bot = bot
        self.name = name
    }
}

/// Response from `GET /api/vault`.
public struct VaultListing: Codable, Sendable, Equatable {
    public let configured: Bool
    public let entries: [VaultEntry]
    public let bindings: [VaultBinding]
    public let grants: [VaultGrant]

    public init(
        configured: Bool,
        entries: [VaultEntry] = [],
        bindings: [VaultBinding] = [],
        grants: [VaultGrant] = []
    ) {
        self.configured = configured
        self.entries = entries
        self.bindings = bindings
        self.grants = grants
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        configured = try c.decodeWire(Bool.self, "configured")
        entries = try c.decodeWireIfPresent([VaultEntry].self, "entries") ?? []
        bindings = try c.decodeWireIfPresent([VaultBinding].self, "bindings") ?? []
        grants = try c.decodeWireIfPresent([VaultGrant].self, "grants") ?? []
    }
}

/// Duration/scope choice when approving a non-proposal `VaultRequest`.
public enum VaultAccessScope: String, Sendable, Equatable, Hashable, CaseIterable {
    case once
    case repeated
    case permanent

    public var title: String {
        switch self {
        case .once: SwarmHubL10n.tr("Allow once")
        case .repeated: SwarmHubL10n.tr("Allow repeated")
        case .permanent: SwarmHubL10n.tr("Allow permanently")
        }
    }

    public var detail: String {
        switch self {
        case .once: SwarmHubL10n.tr("One command within 5 minutes")
        case .repeated: SwarmHubL10n.tr("Up to 10 commands in 30 minutes")
        case .permanent: SwarmHubL10n.tr("Permanent access for this bot until revoked")
        }
    }
}

/// Pending `vault request` or `vault propose` item returned by `GET /api/vault/requests`.
public struct VaultRequest: Codable, Sendable, Equatable, Identifiable {
    public let id: String
    public let bot: String
    public let name: String
    public let label: String
    public let description: String
    public let needsValue: Bool
    public let proposal: Bool
    public let canAllowPermanently: Bool

    public var isProposal: Bool { proposal }

    public var accessOptions: [VaultAccessScope] {
        if isProposal { return [] }
        return canAllowPermanently ? [.once, .repeated, .permanent] : [.once, .repeated]
    }

    public enum CodingKeys: String, CodingKey {
        case id, bot, name, label, description, proposal
        case needsValue = "needs_value"
        case canAllowPermanently = "can_allow_permanently"
    }

    public init(
        id: String,
        bot: String,
        name: String,
        label: String,
        description: String,
        needsValue: Bool,
        proposal: Bool = false,
        canAllowPermanently: Bool = false
    ) {
        self.id = id
        self.bot = bot
        self.name = name
        self.label = label
        self.description = description
        self.needsValue = needsValue
        self.proposal = proposal
        self.canAllowPermanently = canAllowPermanently
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(String.self, "id")
        bot = try c.decodeWire(String.self, "bot")
        name = try c.decodeWire(String.self, "name")
        label = try c.decodeWireIfPresent(String.self, "label") ?? ""
        description = try c.decodeWireIfPresent(String.self, "description") ?? ""
        needsValue = try c.decodeWireIfPresent(Bool.self, "needs_value") ?? false
        proposal = try c.decodeWireIfPresent(Bool.self, "proposal") ?? false
        canAllowPermanently = try c.decodeWireIfPresent(Bool.self, "can_allow_permanently") ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(bot, forKey: .bot)
        try c.encode(name, forKey: .name)
        try c.encode(label, forKey: .label)
        try c.encode(description, forKey: .description)
        try c.encode(needsValue, forKey: .needsValue)
        try c.encode(proposal, forKey: .proposal)
        try c.encode(canAllowPermanently, forKey: .canAllowPermanently)
    }
}

/// Operator decision for `POST /api/vault/requests/{id}`.
/// Redacts secret values in string/debug descriptions.
public enum VaultDecision: Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    case acceptProposal
    case save(String?)
    case allowRepeated(String?)
    case allowPermanently(String?)
    case cancel

    public var actionString: String {
        switch self {
        case .acceptProposal: "accept_proposal"
        case .save: "save"
        case .allowRepeated: "allow_repeated"
        case .allowPermanently: "allow_permanently"
        case .cancel: "cancel"
        }
    }

    public var secretValue: String? {
        switch self {
        case .acceptProposal, .cancel: nil
        case .save(let value), .allowRepeated(let value), .allowPermanently(let value): value
        }
    }

    public var description: String {
        switch self {
        case .acceptProposal: "VaultDecision.acceptProposal"
        case .save(let v): "VaultDecision.save(\(v == nil ? "nil" : "<redacted>"))"
        case .allowRepeated(let v): "VaultDecision.allowRepeated(\(v == nil ? "nil" : "<redacted>"))"
        case .allowPermanently(let v): "VaultDecision.allowPermanently(\(v == nil ? "nil" : "<redacted>"))"
        case .cancel: "VaultDecision.cancel"
        }
    }

    public var debugDescription: String { description }
}

// MARK: - Canonical Vault Wire Request & Response Bodies

/// Wire payload for `POST /api/vault/requests/{id}`.
public struct VaultDecisionPayload: Encodable, Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    public let action: String
    public let value: String?

    public init(_ decision: VaultDecision) {
        self.action = decision.actionString
        self.value = decision.secretValue
    }

    public enum CodingKeys: String, CodingKey {
        case action, value
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(action, forKey: .action)
        try c.encodeIfPresent(value, forKey: .value)
    }

    public var description: String {
        "VaultDecisionPayload(action: \(action), value: \(value == nil ? "nil" : "<redacted>"))"
    }

    public var debugDescription: String { description }
}

/// Wire payload for `POST /api/vault`.
public struct VaultCreateRequest: Encodable, Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    public let name: String
    public let value: String

    public init(name: String, value: String) {
        self.name = name
        self.value = value
    }

    public var description: String {
        "VaultCreateRequest(name: \(name), value: <redacted>)"
    }

    public var debugDescription: String { description }
}

/// Wire payload for `POST /api/vault/{id}/replace`.
public struct VaultReplaceRequest: Encodable, Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    public let value: String
    public let revision: Int64

    public init(value: String, revision: Int64) {
        self.value = value
        self.revision = revision
    }

    public var description: String {
        "VaultReplaceRequest(revision: \(revision), value: <redacted>)"
    }

    public var debugDescription: String { description }
}

/// Wire payload for `POST /api/vault/{id}/rename`.
public struct VaultRenameRequest: Encodable, Sendable, Equatable {
    public let name: String
    public let revision: Int64

    public init(name: String, revision: Int64) {
        self.name = name
        self.revision = revision
    }
}

/// Wire payload for `POST /api/vault/{id}/remove`.
public struct VaultRemoveRequest: Encodable, Sendable, Equatable {
    public let revision: Int64

    public init(revision: Int64) {
        self.revision = revision
    }
}

/// Wire payload for `POST /api/vault/recover-session`.
public struct VaultRecoverSessionRequest: Encodable, Sendable, Equatable {
    public struct Target: Encodable, Sendable, Equatable {
        public let address: String
        public let createdMs: Int64

        public enum CodingKeys: String, CodingKey {
            case address
            case createdMs = "created_ms"
        }

        public init(address: String, createdMs: Int64) {
            self.address = address
            self.createdMs = createdMs
        }
    }

    public let core: String
    public let bot: String
    public let target: Target

    public init(core: String, bot: String, address: String, createdMs: Int64) {
        self.core = core
        self.bot = bot.lowercased()
        self.target = Target(address: address, createdMs: createdMs)
    }
}

/// Response from `POST /api/vault/requests/{id}`.
public struct VaultDecisionResponse: Decodable, Sendable, Equatable {
    public let status: String
    public let name: String

    public init(status: String, name: String) {
        self.status = status
        self.name = name
    }
}

/// Response from `POST /api/vault/{id}/remove`.
public struct VaultRemoveResponse: Decodable, Sendable, Equatable {
    public let removed: Bool

    public init(removed: Bool) {
        self.removed = removed
    }
}

/// Response from `POST /api/vault/recover-session`.
public struct VaultRecoverSessionResponse: Decodable, Sendable, Equatable {
    public let ended: Bool

    public init(ended: Bool) {
        self.ended = ended
    }
}

/// Response from `POST /api/vault/secrets/{name}/reveal`.
/// Redacts the plaintext secret value in string/debug descriptions.
public struct VaultSecretRevealResponse: Codable, Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    public let name: String
    public let value: String

    public enum CodingKeys: String, CodingKey {
        case name, value
    }

    public init(name: String, value: String) {
        self.name = name
        self.value = value
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        name = try c.decodeWire(String.self, "name")
        value = try c.decodeWire(String.self, "value")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(name, forKey: .name)
        try c.encode(value, forKey: .value)
    }

    public var description: String {
        "VaultSecretRevealResponse(name: \(name), value: <redacted>)"
    }

    public var debugDescription: String { description }
}
