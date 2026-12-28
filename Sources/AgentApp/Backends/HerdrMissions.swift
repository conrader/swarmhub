import Foundation

extension HerdrClient {
    typealias ServerMission = WorkspaceMission
    typealias MissionEntry = MissionJournalEntry
    typealias MissionPage = WorkspaceMissionPage

    enum MissionAction: String, Sendable, CaseIterable { case run, stop }

    func mission(for bot: UUID) async throws -> MissionPage {
        try await snakeCaseCoreAPI.mission(botID: bot.uuidString.lowercased())
    }

    /// Sets the bot's mission, or changes the one it has: its journal and metrics stay.
    func setMission(_ objective: String, intervalSeconds: Int?, dailyBudgetUSD: Double?, noBudget: Bool = false, wakeMode: String? = nil, for bot: UUID) async throws -> ServerMission? {
        try await snakeCaseCoreAPI.setMission(
            botID: bot.uuidString.lowercased(),
            objective: objective,
            intervalSeconds: intervalSeconds,
            dailyBudgetUSD: dailyBudgetUSD,
            noBudget: noBudget,
            wakeMode: wakeMode
        )
    }

    /// Turns the bot's own timer on or off, or changes its rhythm. The mission's direction stays.
    func setHeartbeat(on: Bool, intervalSeconds: Int, for bot: UUID) async throws -> ServerMission? {
        try await snakeCaseCoreAPI.setMission(
            botID: bot.uuidString.lowercased(),
            objective: nil,
            intervalSeconds: on ? intervalSeconds : nil,
            wakeMode: on ? "self_timer" : "main_directed"
        )
    }

    func plantChiefMission(_ objective: String, chief: UUID, reason: String, for bot: UUID) async throws -> ServerMission? {
        try await snakeCaseCoreAPI.plantMission(
            botID: bot.uuidString.lowercased(),
            objective: objective,
            chiefID: chief.uuidString.lowercased(),
            reason: reason
        )
    }

    func changeMission(_ action: MissionAction, for bot: UUID) async throws -> ServerMission? {
        try await snakeCaseCoreAPI.changeMission(botID: bot.uuidString.lowercased(), rawAction: action.rawValue)
    }

    func noteMission(_ text: String, for bot: UUID) async throws {
        try await snakeCaseCoreAPI.noteMission(botID: bot.uuidString.lowercased(), text: text)
    }

    @discardableResult
    func rateMission(_ value: String, note: String? = nil, for bot: UUID) async throws -> ServerMission? {
        try await snakeCaseCoreAPI.rateMission(botID: bot.uuidString.lowercased(), value: value, note: note)
    }
}

/// How a mission reads in the app.
enum MissionCopy {
    /// The rhythms the app offers; the server takes any between 15 minutes and 7 days.
    static let rhythms = MissionPresentation.rhythms
    static let defaultRhythm = MissionPresentation.defaultRhythm
    static let objectiveLimit = MissionPresentation.objectiveLimit
    static let prompt = "The lasting direction this bot works on, for example “Make the app known among Mac developers”."
    static let explanation = "A mission has no end and no step limit. The server brings the bot back to it in cycles, around the clock, also while SwarmHub is closed. The bot keeps a journal and its numbers, and may change the mission when your interest calls for it: you are told."

    static func span(_ seconds: Int) -> String { MissionPresentation.span(seconds) }
    static func rhythm(_ seconds: Int) -> String { MissionPresentation.rhythm(seconds) }

    /// "in 2 h", "in 25 min", "now".
    static func until(_ nextMs: Int64, now: Date) -> String { MissionPresentation.until(nextMs, now: now) }

    static let wakeModes = MissionPresentation.wakeModes
    static func wakeMode(_ mode: String) -> String { MissionPresentation.wakeMode(mode) }
    static func cycleValue(_ value: String) -> String { MissionPresentation.cycleValue(value) }
    static func backoffSummary(_ mission: HerdrClient.ServerMission, now: Date) -> String? { MissionPresentation.backoffSummary(mission, now: now) }
    static func cadenceSummary(_ mission: HerdrClient.ServerMission, now: Date) -> String? { MissionPresentation.cadenceSummary(mission, now: now) }

    static func status(_ mission: HerdrClient.ServerMission, now: Date) -> String {
        if mission.state == "stopped" { return "Stopped" }
        if mission.running { return "Working on cycle \(mission.cycle)" }
        if mission.isOverBudget || (mission.state == "paused" && mission.pause == "budget") {
            return "Active · daily budget reached (waits until tomorrow UTC)"
        }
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

    static func number(_ value: Double) -> String { MissionPresentation.number(value) }

    /// "GitHub stars: 15 stars (12 a week ago)".
    static func metric(_ metric: HerdrClient.ServerMission.Metric) -> String { MissionPresentation.metric(metric) }

    static func kind(_ kind: String) -> String { MissionPresentation.kind(kind) }

    /// A daily budget as typed: empty means none, nil means it is not an amount.
    static func budget(_ input: String) -> Double?? { MissionPresentation.budget(input) }
}
