import Foundation

struct BotPlaybookTriggers: Codable, Sendable, Equatable {
    var keywords: [String] = []
    var regex: [String] = []
    var errorCodes: [String] = []
    var always: Bool = false

    private enum CodingKeys: String, CodingKey {
        case keywords, regex, always
        case errorCodes = "error_codes"
    }

    init(keywords: [String] = [], regex: [String] = [], errorCodes: [String] = [], always: Bool = false) {
        self.keywords = keywords
        self.regex = regex
        self.errorCodes = errorCodes
        self.always = always
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        keywords = try values.decodeIfPresent([String].self, forKey: .keywords) ?? []
        regex = try values.decodeIfPresent([String].self, forKey: .regex) ?? []
        errorCodes = try values.decodeIfPresent([String].self, forKey: .errorCodes) ?? []
        always = try values.decodeIfPresent(Bool.self, forKey: .always) ?? false
    }

    static func parseKeywords(_ text: String) -> [String] {
        parse(text, separators: CharacterSet.newlines.union(CharacterSet(charactersIn: ",")))
    }

    static func parseRegex(_ text: String) -> [String] {
        parse(text, separators: .newlines)
    }

    private static func parse(_ text: String, separators: CharacterSet) -> [String] {
        text.components(separatedBy: separators)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }
}

struct BotPlaybook: Codable, Sendable, Equatable, Identifiable {
    let slug: String
    let title: String
    let triggers: BotPlaybookTriggers
    let priority: Int
    let bodyMd: String
    let verifiedAtMs: Int64
    let staleAfterD: Int
    let stale: Bool
    let enabled: Bool
    let version: Int
    let botID: String
    let isFleet: Bool

    var id: String { "\(isFleet ? "fleet" : botID):\(slug)" }
    var isUnverified: Bool { verifiedAtMs == 0 }
    var isStandingRule: Bool { triggers.always }
    var bodyByteCount: Int { bodyMd.utf8.count }

    var statusLabel: String {
        if !enabled { return "Disabled" }
        if triggers.always { return "Always on" }
        if isUnverified { return "Unverified" }
        return stale ? "Stale" : "Verified"
    }

    var triggerSummary: String {
        if triggers.always { return "Always included" }
        let terms = triggers.keywords + triggers.errorCodes + triggers.regex.map { "/\($0)/" }
        return terms.isEmpty ? "No triggers" : terms.joined(separator: ", ")
    }

    private enum CodingKeys: String, CodingKey {
        case slug, title, triggers, priority, stale, enabled, version
        case bodyMd = "body_md"
        case verifiedAtMs = "verified_at_ms"
        case staleAfterD = "stale_after_d"
        case botID = "bot_id"
        case isFleet = "is_fleet"
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        slug = try values.decode(String.self, forKey: .slug)
        title = try values.decode(String.self, forKey: .title)
        triggers = try values.decodeIfPresent(BotPlaybookTriggers.self, forKey: .triggers) ?? .init()
        priority = try values.decodeIfPresent(Int.self, forKey: .priority) ?? 50
        bodyMd = try values.decode(String.self, forKey: .bodyMd)
        verifiedAtMs = try values.decodeIfPresent(Int64.self, forKey: .verifiedAtMs) ?? 0
        staleAfterD = try values.decodeIfPresent(Int.self, forKey: .staleAfterD) ?? 14
        stale = try values.decodeIfPresent(Bool.self, forKey: .stale) ?? false
        enabled = try values.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        version = try values.decodeIfPresent(Int.self, forKey: .version) ?? 1
        botID = try values.decode(String.self, forKey: .botID)
        isFleet = try values.decodeIfPresent(Bool.self, forKey: .isFleet) ?? false
    }
}

struct BotPlaybookDraft: Codable, Sendable, Equatable {
    var slug = ""
    var title = ""
    var triggers = BotPlaybookTriggers()
    var priority = 50
    var bodyMd = Self.template
    var staleAfterD = 14
    var fleet = false

    private enum CodingKeys: String, CodingKey {
        case slug, title, triggers, priority, fleet
        case bodyMd = "body_md"
        case staleAfterD = "stale_after_d"
    }

    static func slugify(_ title: String) -> String {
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

    static let standingRuleBudgetBytes = 3072
    static let standingRuleMaxCount = 3

    static let standingRulePlaceholder = """
    Write concise rules this bot must follow on every turn.

    - Route 2FA or login prompts to the right Chrome profile or Vault key.
    - Keep rules short — up to 3 active Standing Rules / 3.0 KiB total are always injected.
    """

    static let template = """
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
