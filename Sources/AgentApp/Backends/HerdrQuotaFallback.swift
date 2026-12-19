import Foundation

/// A bot whose provider is out of quota works on the fleet's fallback model until the quota resets
/// (`HerdrWorkspace/src/bots/quota_fallback.rs`). The server's bot directory (`GET /api/bots`) carries it per bot as
/// `quota_fallback` while it lasts (snake case, as the history feed and every other field; decoded with
/// `.convertFromSnakeCase`); `to` is null while the bot waits because every fallback is out as well.
struct HerdrQuotaFallback: Decodable, Sendable, Equatable {
    struct Target: Decodable, Sendable, Equatable { let template: String; let model: String }
    let to: Target?
    /// When the provider's quota resets, in Unix milliseconds.
    let until: Int64?
    let provider: String

    /// `On {model} until {provider}'s quota resets ({HH:mm})`, the time in this Mac's zone on a 24-hour clock. A time
    /// more than a day away, one already past (the server takes the bot back once it is idle), or none is left out
    /// rather than shown wrong. nil while the bot is on no fallback model.
    func line(templateLabel: String?, now: Date, timeZone: TimeZone = .current) -> String? {
        guard let to else { return nil }
        let model = to.model.isEmpty ? (templateLabel ?? to.template) : to.model
        let text = "On \(model) until \(provider)'s quota resets"
        guard let until else { return text }
        let at = Date(timeIntervalSince1970: Double(until) / 1_000)
        guard at > now, at.timeIntervalSince(now) <= 24 * 3600 else { return text }
        var calendar = Calendar(identifier: .gregorian); calendar.timeZone = timeZone
        let parts = calendar.dateComponents([.hour, .minute], from: at)
        return text + String(format: " (%02d:%02d)", parts.hour ?? 0, parts.minute ?? 0)
    }
}

/// One bot's quota fallback as the history feed the app polls carries it (`quota_fallbacks`).
struct HerdrQuotaFallbackEntry: Decodable, Sendable, Equatable {
    let bot: String
    var fallback: Bool? = nil
    var quotaFallback: HerdrQuotaFallback? = nil
}

/// The bot directory as far as the quota fallback reads it. A server from before the fallback sends neither field.
struct HerdrTeamDirectory: Decodable, Sendable, Equatable {
    struct Member: Decodable, Sendable, Equatable {
        let id: String
        /// The bot works on the fallback model when its provider is out of quota (default on).
        var fallback: Bool? = nil
        var quotaFallback: HerdrQuotaFallback? = nil
    }
    let bots: [Member]
    var entries: [HerdrQuotaFallbackEntry] { bots.map { HerdrQuotaFallbackEntry(bot: $0.id, fallback: $0.fallback, quotaFallback: $0.quotaFallback) } }
}

/// One entry of the fleet's fallback list: a template and the model it starts on (`fallback_models`).
struct HerdrFallbackModel: Codable, Sendable, Equatable { var template: String; var model: String }

extension HerdrClient {
    /// The whole directory: heavier than the feed the app polls, so read only to settle a decision, and briefly.
    func teamDirectory(timeout: TimeInterval = Self.requestSeconds) async throws -> HerdrTeamDirectory {
        try await snakeCaseCoreAPI.botDirectory(timeout: timeout, as: HerdrTeamDirectory.self)
    }

    /// What `POST /api/bots/{id}` answers, as far as the fallback switch reads it.
    struct QuotaFallbackAnswer: Decodable { struct Saved: Decodable { let id: String; let fallback: Bool? }; let bot: Saved }

    /// Turns one bot's fallback on or off; answers the value the server saved.
    func setQuotaFallback(_ enabled: Bool, for bot: UUID) async throws -> Bool {
        let answer: QuotaFallbackAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())", ["fallback": enabled])
        guard let saved = answer.bot.fallback else { throw BackendError.unavailable("This server has no quota fallback.") }
        return saved
    }

    /// Replaces the fallback list. Only this setting is sent; the server merges it into the rest.
    func saveFallbackModels(_ models: [HerdrFallbackModel]) async throws -> HerdrBotSettings {
        try await post("/api/bots/settings", Self.fallbackModelsBody(models))
    }

    nonisolated static func fallbackModelsBody(_ models: [HerdrFallbackModel]) -> [String: Any] {
        ["fallback_models": models.map { ["template": $0.template, "model": $0.model] }]
    }
}

/// The fallback list as a form edits it: ordered, at most 8 entries.
struct HerdrFallbackModelsDraft: Equatable, Sendable {
    static let limit = 8
    struct Entry: Equatable, Sendable, Identifiable {
        let id: UUID
        var template: String
        var model: String
    }

    var entries: [Entry]
    init(_ models: [HerdrFallbackModel] = []) { entries = models.map { Entry(id: UUID(), template: $0.template, model: $0.model) } }

    /// What is sent: the models trimmed, in this order.
    var models: [HerdrFallbackModel] {
        entries.map { HerdrFallbackModel(template: $0.template, model: $0.model.trimmingCharacters(in: .whitespacesAndNewlines)) }
    }

    var canAdd: Bool { entries.count < Self.limit }

    func entry(at index: Int) -> Entry? { entries.indices.contains(index) ? entries[index] : nil }

    mutating func add(template: String) {
        guard canAdd else { return }
        entries.append(Entry(id: UUID(), template: template, model: ""))
    }

    mutating func remove(at index: Int) { if entries.indices.contains(index) { entries.remove(at: index) } }

    mutating func move(from index: Int, to target: Int) {
        guard entries.indices.contains(index), entries.indices.contains(target) else { return }
        entries.insert(entries.remove(at: index), at: target)
    }

    /// The server's refusal sentence for the first entry it would refuse (`Settings::problem`), else nil.
    var validationMessage: String? {
        if entries.count > Self.limit { return "fallback_models may list at most 8 models." }
        for entry in models {
            let name = entry.template
            let nameOK = (1...32).contains(name.utf8.count) && name != "." && name != ".."
                && name.utf8.allSatisfy { ($0 >= 97 && $0 <= 122) || ($0 >= 48 && $0 <= 57) || $0 == 46 || $0 == 95 || $0 == 45 }
            if !nameOK { return "fallback_models has no template \"\(name)\"." }
            if entry.model.isEmpty || entry.model.count > 64 || entry.model.contains(where: \.isWhitespace) {
                return "fallback_models \(name) must be a model of at most 64 characters without spaces."
            }
        }
        return nil
    }

    /// Equal when what would be sent is equal: fresh entry ids do not count.
    static func == (lhs: Self, rhs: Self) -> Bool { lhs.models == rhs.models }
}
