import Foundation

/// A fleet note: a short fact every bot on a server sees on its next turn, once per change
/// (`GET/POST /api/bots/fleet-notes`). Notes the workspace writes itself (`workspace` author) are read-only.
struct FleetNote: Codable, Sendable, Equatable, Identifiable {
    let key: String
    let text: String
    let author: String
    let updatedMs: Int64

    var id: String { key }
    var updatedAt: Date { Date(timeIntervalSince1970: Double(updatedMs) / 1_000) }
    /// The workspace's own notes (`models`, later `quota`) cannot be set or cleared.
    var isReadOnly: Bool { author == "workspace" || Self.reservedKeys.contains(key) }

    /// Keys the workspace keeps for itself.
    static let reservedKeys: Set<String> = ["models", "quota"]
}

struct HerdrFleetNotes: Decodable, Sendable, Equatable { let notes: [FleetNote] }

/// What `GET /api/bots/settings` answers, as far as the app reads it. `defaultModels` and `fallbackModels` are nil
/// on a server that has no such setting.
struct HerdrBotSettings: Decodable, Sendable, Equatable {
    struct Settings: Decodable, Sendable, Equatable {
        var defaultModels: [String: String]? = nil
        var fallbackModels: [HerdrFallbackModel]? = nil
        /// How long chat-type trigger events wait for quiet before they wake their bot (0: off); nil on a server
        /// from before 0.8.156.
        var triggerQuietSeconds: Int? = nil
        var triggerQuietMaxSeconds: Int? = nil
    }
    var settings: Settings
    /// Who last changed the trigger quiet period and when: `person` or a bot's name. nil when nobody did yet.
    struct QuietChange: Decodable, Sendable, Equatable { let by: String; let atMs: Int64 }
    var triggerQuietChanged: QuietChange? = nil
}

extension HerdrClient {
    /// The notes, the workspace's own included. An older server has no such route and answers 404.
    func fleetNotes() async throws -> [FleetNote] {
        let answer: HerdrFleetNotes = try await get("/api/bots/fleet-notes")
        return answer.notes
    }

    /// Sets a note, or clears it when `text` is nil. Answers the notes as they are now; a refusal throws with the
    /// server's sentence.
    func setFleetNote(key: String, text: String?) async throws -> [FleetNote] {
        let answer: HerdrFleetNotes = try await post("/api/bots/fleet-notes", Self.fleetNoteBody(key: key, text: text))
        return answer.notes
    }

    nonisolated static func fleetNoteBody(key: String, text: String?) -> [String: Any] {
        ["key": key, "text": text.map { $0 as Any } ?? NSNull()]
    }

    func botSettings() async throws -> HerdrBotSettings { try await get("/api/bots/settings") }

    /// Replaces the default models. Only the changed setting is sent; the server merges it into the rest.
    func saveDefaultModels(_ models: [String: String]) async throws -> HerdrBotSettings {
        try await post("/api/bots/settings", Self.defaultModelsBody(models))
    }

    nonisolated static func defaultModelsBody(_ models: [String: String]) -> [String: Any] { ["default_models": models] }

    /// Sets the trigger quiet period. Only this setting is sent; the server merges it into the rest.
    func saveTriggerQuiet(seconds: Int) async throws -> HerdrBotSettings {
        try await post("/api/bots/settings", Self.triggerQuietBody(seconds: seconds))
    }

    nonisolated static func triggerQuietBody(seconds: Int) -> [String: Any] { ["trigger_quiet_seconds": seconds] }
}

/// The default model per program as a form edits them. Programs the app does not list are kept as the server has them.
struct HerdrDefaultModelsDraft: Equatable, Sendable {
    /// The programs the server accepts, with the names people know them by.
    static let programs: [(kind: String, name: String)] = [
        ("claude", "Claude Code"), ("codex", "Codex"), ("gemini", "Gemini CLI"), ("opencode", "OpenCode"), ("antigravity", "Antigravity CLI"),
    ]

    private(set) var models: [String: String]
    init(_ models: [String: String] = [:]) { self.models = models }

    func model(for program: String) -> String { models[program] ?? "" }

    mutating func set(_ program: String, _ model: String) {
        let trimmed = model.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { models[program] = nil } else { models[program] = trimmed }
    }

    /// The server's rule: a model is at most 64 characters without spaces; empty means none.
    nonisolated static func validationMessage(program: String, model: String) -> String? {
        let trimmed = model.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return nil }
        if trimmed.count > 64 || trimmed.contains(where: \.isWhitespace) {
            return "A model is at most 64 characters without spaces."
        }
        return nil
    }
}
