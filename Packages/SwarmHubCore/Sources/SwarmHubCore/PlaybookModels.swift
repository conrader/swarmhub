import Foundation

/// Trigger configuration for a bot Playbook or Standing Rule.
public struct BotPlaybookTriggers: Codable, Sendable, Equatable {
    public var keywords: [String]
    public var regex: [String]
    public var errorCodes: [String]
    public var always: Bool

    public enum CodingKeys: String, CodingKey {
        case keywords, regex, always
        case errorCodes = "error_codes"
    }

    public init(keywords: [String] = [], regex: [String] = [], errorCodes: [String] = [], always: Bool = false) {
        self.keywords = keywords
        self.regex = regex
        self.errorCodes = errorCodes
        self.always = always
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        keywords = try c.decodeWireIfPresent([String].self, "keywords") ?? []
        regex = try c.decodeWireIfPresent([String].self, "regex") ?? []
        errorCodes = try c.decodeWireIfPresent([String].self, "error_codes") ?? []
        always = try c.decodeWireIfPresent(Bool.self, "always") ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(keywords, forKey: .keywords)
        try c.encode(regex, forKey: .regex)
        try c.encode(errorCodes, forKey: .errorCodes)
        try c.encode(always, forKey: .always)
    }

    public static func parseKeywords(_ text: String) -> [String] {
        parse(text, separators: CharacterSet.newlines.union(CharacterSet(charactersIn: ",")))
    }

    public static func parseLines(_ text: String) -> [String] {
        parse(text, separators: .newlines)
    }

    public static func parseRegex(_ text: String) -> [String] {
        parseLines(text)
    }

    private static func parse(_ text: String, separators: CharacterSet) -> [String] {
        text.components(separatedBy: separators)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }
}

/// A Standing Rule or conditional Playbook returned by `/api/bots/{id}/playbooks`.
public struct BotPlaybook: Codable, Sendable, Equatable, Identifiable {
    public let slug: String
    public let title: String
    public let triggers: BotPlaybookTriggers
    public let priority: Int
    public let bodyMd: String
    public let verifiedAtMs: Int64
    public let staleAfterD: Int
    public let stale: Bool
    public let enabled: Bool
    public let version: Int
    public let botID: String
    public let isFleet: Bool

    /// Compatibility accessor matching camelCase naming used in older iOS views.
    public var botId: String { botID }

    public var id: String { "\(isFleet ? "fleet" : botID):\(slug)" }
    public var isUnverified: Bool { verifiedAtMs == 0 }
    public var isStandingRule: Bool { triggers.always }
    public var bodyByteCount: Int { bodyMd.utf8.count }

    public var statusLabel: String {
        if !enabled { return SwarmHubL10n.tr("Disabled") }
        if triggers.always { return SwarmHubL10n.tr("Always on") }
        if isUnverified { return SwarmHubL10n.tr("Unverified") }
        return stale ? SwarmHubL10n.tr("Stale") : SwarmHubL10n.tr("Verified")
    }

    public var triggerSummary: String {
        if triggers.always { return SwarmHubL10n.tr("Always included") }
        let terms = triggers.keywords + triggers.errorCodes + triggers.regex.map { "/\($0)/" }
        return terms.isEmpty ? SwarmHubL10n.tr("No triggers") : terms.joined(separator: ", ")
    }

    public enum CodingKeys: String, CodingKey {
        case slug, title, triggers, priority, stale, enabled, version
        case bodyMd = "body_md"
        case verifiedAtMs = "verified_at_ms"
        case staleAfterD = "stale_after_d"
        case botID = "bot_id"
        case isFleet = "is_fleet"
    }

    public init(
        slug: String,
        title: String,
        triggers: BotPlaybookTriggers = .init(),
        priority: Int = 50,
        bodyMd: String,
        verifiedAtMs: Int64 = 0,
        staleAfterD: Int = 14,
        stale: Bool = false,
        enabled: Bool = true,
        version: Int = 1,
        botID: String,
        isFleet: Bool = false
    ) {
        self.slug = slug
        self.title = title
        self.triggers = triggers
        self.priority = priority
        self.bodyMd = bodyMd
        self.verifiedAtMs = verifiedAtMs
        self.staleAfterD = staleAfterD
        self.stale = stale
        self.enabled = enabled
        self.version = version
        self.botID = botID
        self.isFleet = isFleet
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        slug = try c.decodeWire(String.self, "slug")
        title = try c.decodeWire(String.self, "title")
        triggers = try c.decodeWireIfPresent(BotPlaybookTriggers.self, "triggers") ?? .init()
        priority = try c.decodeWireIfPresent(Int.self, "priority") ?? 50
        bodyMd = try c.decodeWire(String.self, "body_md")
        verifiedAtMs = try c.decodeWireIfPresent(Int64.self, "verified_at_ms") ?? 0
        staleAfterD = try c.decodeWireIfPresent(Int.self, "stale_after_d") ?? 14
        stale = try c.decodeWireIfPresent(Bool.self, "stale") ?? false
        enabled = try c.decodeWireIfPresent(Bool.self, "enabled") ?? true
        version = try c.decodeWireIfPresent(Int.self, "version") ?? 1
        botID = try c.decodeWire(String.self, "bot_id")
        isFleet = try c.decodeWireIfPresent(Bool.self, "is_fleet") ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(slug, forKey: .slug)
        try c.encode(title, forKey: .title)
        try c.encode(triggers, forKey: .triggers)
        try c.encode(priority, forKey: .priority)
        try c.encode(bodyMd, forKey: .bodyMd)
        try c.encode(verifiedAtMs, forKey: .verifiedAtMs)
        try c.encode(staleAfterD, forKey: .staleAfterD)
        try c.encode(stale, forKey: .stale)
        try c.encode(enabled, forKey: .enabled)
        try c.encode(version, forKey: .version)
        try c.encode(botID, forKey: .botID)
        try c.encode(isFleet, forKey: .isFleet)
    }
}

/// Editable draft payload for creating or updating a bot Playbook or Standing Rule.
public struct BotPlaybookDraft: Codable, Sendable, Equatable {
    public var slug: String
    public var title: String
    public var triggers: BotPlaybookTriggers
    public var priority: Int
    public var bodyMd: String
    public var staleAfterD: Int
    public var fleet: Bool

    public enum CodingKeys: String, CodingKey {
        case slug, title, triggers, priority, fleet
        case bodyMd = "body_md"
        case staleAfterD = "stale_after_d"
    }

    public init(
        slug: String = "",
        title: String = "",
        triggers: BotPlaybookTriggers = BotPlaybookTriggers(),
        priority: Int = 50,
        bodyMd: String = "",
        staleAfterD: Int = 14,
        fleet: Bool = false
    ) {
        self.slug = slug
        self.title = title
        self.triggers = triggers
        self.priority = priority
        self.bodyMd = bodyMd
        self.staleAfterD = staleAfterD
        self.fleet = fleet
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        slug = try c.decodeWireIfPresent(String.self, "slug") ?? ""
        title = try c.decodeWireIfPresent(String.self, "title") ?? ""
        triggers = try c.decodeWireIfPresent(BotPlaybookTriggers.self, "triggers") ?? .init()
        priority = try c.decodeWireIfPresent(Int.self, "priority") ?? 50
        bodyMd = try c.decodeWireIfPresent(String.self, "body_md") ?? ""
        staleAfterD = try c.decodeWireIfPresent(Int.self, "stale_after_d") ?? 14
        fleet = try c.decodeWireIfPresent(Bool.self, "fleet") ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(slug, forKey: .slug)
        try c.encode(title, forKey: .title)
        try c.encode(triggers, forKey: .triggers)
        try c.encode(priority, forKey: .priority)
        try c.encode(bodyMd, forKey: .bodyMd)
        try c.encode(staleAfterD, forKey: .staleAfterD)
        try c.encode(fleet, forKey: .fleet)
    }

    public static func slugify(_ title: String) -> String {
        let locale = Locale(identifier: "en_US_POSIX")
        let latin = title.applyingTransform(StringTransform("Latin-ASCII"), reverse: false) ?? title
        let folded = latin.folding(options: [.diacriticInsensitive, .widthInsensitive], locale: locale)
            .lowercased(with: locale)
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789")
        let slug = folded.components(separatedBy: allowed.inverted)
            .filter { !$0.isEmpty }
            .joined(separator: "-")
        return String(slug.prefix(64)).trimmingCharacters(in: CharacterSet(charactersIn: "-"))
    }

    public static let standingRuleBudgetBytes = 3072
    public static let standingRuleMaxCount = 3

    public static let standingRulePlaceholder = """
    Write concise rules this bot must follow on every turn.

    - Route 2FA or login prompts to the right Chrome profile or Vault key.
    - Keep rules short — up to 3 active Standing Rules / 3.0 KiB total are always injected.
    """

    public static let template = """
    ## Canonical State
    Describe the intended outcome and where to confirm it.

    ## Preflight (run before delegating or reporting a block)
    1. Check the starting page, account, and any Vault secret names needed.

    ## Steps
    1. Describe the first action and the result to look for.

    ## Known Error Recovery
    Record known error messages and how to recover.
    """
}
