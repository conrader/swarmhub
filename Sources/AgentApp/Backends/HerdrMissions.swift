import Foundation

extension HerdrClient {
    /// A mission the workspace keeps a bot working on in cycles (`bots/missions.rs`): a standing direction with
    /// no end and no step limit, also while no app is open.
    struct ServerMission: Decodable, Sendable, Equatable, Identifiable {
        struct Metric: Decodable, Sendable, Equatable, Identifiable {
            let name: String
            let unit: String
            let first: Double
            let latest: Double
            /// The newest reading that is at least a week old.
            var weekAgo: Double? = nil
            let readings: Int
            var id: String { name }
        }
        let id: Int
        let bot: String
        let objective: String
        /// `active`, `paused` or `stopped`.
        let state: String
        /// Why it is paused: `person`, `budget` (until tomorrow) or `silent` (its agent gave no results).
        var pause: String? = nil
        let intervalSeconds: Int
        var dailyBudgetUsd: Double? = nil
        let spentTodayUsd: Double
        let cycle: Int
        let nextMs: Int64
        /// A cycle is with the bot's agent now.
        let running: Bool
        /// Cycles in a row without a new result.
        let stalls: Int
        let missed: Int
        let detail: String
        let nextStep: String
        var metrics: [Metric]? = nil
        /// `main_directed` (woken by main bot) or `self_timer` (standalone periodic heartbeat).
        var wakeMode: String? = nil
        /// Last cycle value reported for auto-backoff: `productive`, `blocked` or `no_op`.
        var lastCycleValue: String? = nil
        var consecutiveLowValue: Int? = nil
        var backoffUntilMs: Int64? = nil

        var isLive: Bool { state != "stopped" }
        var isPaused: Bool { state == "paused" }
        var effectiveWakeMode: String { wakeMode ?? "self_timer" }
        var isMainDirected: Bool { effectiveWakeMode == "main_directed" }
        func isBackedOff(now: Date) -> Bool {
            guard let backoffUntilMs else { return false }
            return Double(backoffUntilMs) / 1000 > now.timeIntervalSince1970
        }
    }

    /// A line of a mission's journal.
    struct MissionEntry: Decodable, Sendable, Equatable, Identifiable {
        let id: Int
        let cycle: Int
        /// `did`, `learned`, `note`, `question`, `missed`, `signal` or `changed`.
        let kind: String
        let text: String
        let atMs: Int64
    }

    struct MissionPage: Decodable, Sendable, Equatable {
        let mission: ServerMission?
        var journal: [MissionEntry]? = nil
    }

    enum MissionAction: String, Sendable { case pause, resume, run, stop }

    private struct MissionAnswer: Decodable { let mission: ServerMission? }
    private struct MissionKept: Decodable { let kept: Bool }

    func mission(for bot: UUID) async throws -> MissionPage {
        try await get("/api/bots/\(bot.uuidString.lowercased())/mission")
    }

    /// Sets the bot's mission, or changes the one it has: its journal and metrics stay.
    func setMission(_ objective: String, intervalSeconds: Int?, dailyBudgetUSD: Double?, noBudget: Bool = false, wakeMode: String? = nil, for bot: UUID) async throws -> ServerMission? {
        var body: [String: Any] = ["objective": objective]
        if let intervalSeconds { body["interval_seconds"] = intervalSeconds }
        if let dailyBudgetUSD { body["daily_budget_usd"] = dailyBudgetUSD }
        if noBudget { body["no_budget"] = true }
        if let wakeMode { body["wake_mode"] = wakeMode }
        let answer: MissionAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/mission", body)
        return answer.mission
    }

    func plantChiefMission(_ objective: String, chief: UUID, reason: String, for bot: UUID) async throws -> ServerMission? {
        let answer: MissionAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/mission/plant", [
            "objective": objective, "chief": chief.uuidString.lowercased(), "reason": reason
        ])
        return answer.mission
    }

    func changeMission(_ action: MissionAction, for bot: UUID) async throws -> ServerMission? {
        let answer: MissionAnswer = try await post("/api/bots/\(bot.uuidString.lowercased())/mission/\(action.rawValue)", [:])
        return answer.mission
    }

    func noteMission(_ text: String, for bot: UUID) async throws {
        let _: MissionKept = try await post("/api/bots/\(bot.uuidString.lowercased())/mission/note", ["text": text])
    }
}

/// How a mission reads in the app.
enum MissionCopy {
    /// The rhythms the app offers; the server takes any between 15 minutes and 7 days.
    static let rhythms = [1_800, 3_600, 7_200, 14_400, 28_800, 43_200, 86_400]
    static let defaultRhythm = 14_400
    static let objectiveLimit = 2_000
    static let prompt = "The lasting direction this bot works on, for example “Make the app known among Mac developers”."
    static let explanation = "A mission has no end and no step limit. The server brings the bot back to it in cycles, around the clock, also while SwarmHub is closed. The bot keeps a journal and its numbers, and may change the mission when your interest calls for it: you are told."

    static func span(_ seconds: Int) -> String {
        if seconds >= 86_400, seconds % 86_400 == 0 { return seconds == 86_400 ? "day" : "\(seconds / 86_400) days" }
        if seconds >= 3_600, seconds % 3_600 == 0 { return seconds == 3_600 ? "hour" : "\(seconds / 3_600) hours" }
        return seconds >= 60 ? "\(seconds / 60) minutes" : "\(seconds) seconds"
    }

    static func rhythm(_ seconds: Int) -> String { "Every " + span(seconds) }

    /// "in 2 h", "in 25 min", "now".
    static func until(_ nextMs: Int64, now: Date) -> String {
        let seconds = Int(Double(nextMs) / 1000 - now.timeIntervalSince1970)
        if seconds < 60 { return "now" }
        if seconds < 3_600 { return "in \(seconds / 60) min" }
        if seconds < 86_400 { return "in \((seconds + 1_800) / 3_600) h" }
        return "in \((seconds + 43_200) / 86_400) d"
    }

    static let wakeModes = ["main_directed", "self_timer"]

    static func wakeMode(_ mode: String) -> String {
        switch mode {
        case "main_directed": "Main-directed"
        case "self_timer": "Self-timer"
        default: mode.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    static func cycleValue(_ value: String) -> String {
        switch value {
        case "productive": "Productive"
        case "blocked": "Blocked"
        case "no_op": "No-op"
        default: value.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    static func backoffSummary(_ mission: HerdrClient.ServerMission, now: Date) -> String? {
        guard mission.isBackedOff(now: now), let untilMs = mission.backoffUntilMs else { return nil }
        let count = mission.consecutiveLowValue ?? 0
        if count > 1 {
            return "Backoff \(until(untilMs, now: now)) (\(count)× low-value)"
        }
        return "Backoff \(until(untilMs, now: now))"
    }

    static func cadenceSummary(_ mission: HerdrClient.ServerMission, now: Date) -> String? {
        var parts: [String] = []
        if let mode = mission.wakeMode {
            parts.append(wakeMode(mode))
        }
        if let value = mission.lastCycleValue {
            parts.append("Last: \(cycleValue(value))")
        }
        if let backoff = backoffSummary(mission, now: now) {
            parts.append(backoff)
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    static func status(_ mission: HerdrClient.ServerMission, now: Date) -> String {
        switch (mission.state, mission.pause) {
        case ("stopped", _): return "Stopped"
        case ("paused", "budget"): return "Paused until tomorrow (UTC). Raise the daily budget to resume today."
        case ("paused", "silent"): return "Paused: its agent gave no results"
        case ("paused", _): return "Paused"
        default:
            if mission.running { return "Working on cycle \(mission.cycle)" }
            if mission.isMainDirected {
                var parts = ["Active", "main-directed"]
                if mission.cycle > 0 { parts.append("cycle \(mission.cycle)") }
                if let untilMs = mission.backoffUntilMs, mission.isBackedOff(now: now) {
                    parts.append("backoff \(until(untilMs, now: now))")
                }
                return parts.joined(separator: " · ")
            }
            if let untilMs = mission.backoffUntilMs, mission.isBackedOff(now: now) {
                return "Active · cycle \(mission.cycle) · backoff \(until(untilMs, now: now))"
            }
            return mission.cycle == 0 ? "Starting" : "Active · cycle \(mission.cycle) · next \(until(mission.nextMs, now: now))"
        }
    }

    static func number(_ value: Double) -> String {
        value == value.rounded() && abs(value) < 1e15 ? String(format: "%.0f", value) : String(format: "%.2f", value)
    }

    /// "GitHub stars: 15 stars (12 a week ago)".
    static func metric(_ metric: HerdrClient.ServerMission.Metric) -> String {
        let unit = metric.unit.isEmpty ? "" : " " + metric.unit
        let before = metric.weekAgo.map { " (\(number($0)) a week ago)" }
            ?? (metric.readings > 1 && metric.first != metric.latest ? " (\(number(metric.first)) at the start)" : "")
        return "\(metric.name): \(number(metric.latest))\(unit)\(before)"
    }

    static func kind(_ kind: String) -> String {
        switch kind {
        case "did": "Did"
        case "learned": "Learned"
        case "note": "Note"
        case "question": "Question"
        case "missed": "Missed"
        case "signal": "Arrived"
        case "changed": "Changed"
        case "skipped_all_quiet": "Skipped (quiet)"
        default: kind.capitalized
        }
    }

    /// A daily budget as typed: empty means none, nil means it is not an amount.
    static func budget(_ input: String) -> Double?? {
        let text = input.trimmingCharacters(in: .whitespaces).replacingOccurrences(of: ",", with: ".")
        if text.isEmpty { return .some(nil) }
        guard text.wholeMatch(of: #/[0-9]+(?:\.[0-9]{1,2})?/#) != nil, let usd = Double(text), usd > 0, usd <= 10_000 else { return nil }
        return .some(usd)
    }
}
