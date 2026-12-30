import Foundation

// MARK: - Todo Grouping, Filtering & Display Helpers

/// A priority-ordered section of open todos (`Failed` → `In review` → `In progress` → `Queued`).
public struct FleetTodoGroup<Item: Sendable>: Identifiable, Sendable {
    public let rank: Int
    public let statusLabel: String
    public let symbolName: String
    public let items: [Item]

    public var id: Int { rank }

    public init(rank: Int, statusLabel: String, symbolName: String, items: [Item]) {
        self.rank = rank
        self.statusLabel = statusLabel
        self.symbolName = symbolName
        self.items = items
    }
}

extension FleetTodoGroup: Equatable where Item: Equatable {}

/// Shared pure-Swift grouping & filtering helpers for tracked Fleet Todos across macOS and iOS.
public enum FleetTodoGrouping {
    /// Groups arbitrary todo-bearing items by `FleetBotTodo.priorityRank`, sorted ascending.
    public static func group<Item: Sendable>(
        _ items: [Item],
        todo extract: (Item) -> FleetBotTodo
    ) -> [FleetTodoGroup<Item>] {
        let buckets = Dictionary(grouping: items) { extract($0).priorityRank }
        return buckets.keys.sorted().compactMap { rank in
            guard let rows = buckets[rank], let first = rows.first.map(extract) else { return nil }
            return FleetTodoGroup(
                rank: rank,
                statusLabel: first.statusLabel,
                symbolName: first.symbolName,
                items: rows
            )
        }
    }
}

public extension FleetBotTodo {
    /// Display title including an optional parent breadcrumb (`"Parent · Child"`).
    func displayTitle(parent: FleetBotTodo?) -> String {
        parent.map { "\($0.title) · \(title)" } ?? title
    }

    /// Compact badge text listing blocking todo references (`"Blocked · After #todo-1, #todo-2"`), or nil when unblocked.
    var blockedReferencesText: String? {
        guard isBlocked else { return nil }
        let references = blockedBy.map { "#todo-\($0)" }.joined(separator: ", ")
        return SwarmHubL10n.tr("Blocked · After %@", references)
    }

    /// Matches a todo's `botID` / `botName` against a target bot ID & display name.
    /// When `botID` is a valid UUID, exact UUID equality is authoritative so bots with duplicate names never collide.
    func matchesBot(id targetID: String, name targetName: String) -> Bool {
        if let todoUUID = UUID(uuidString: botID) {
            return UUID(uuidString: targetID) == todoUUID
        }
        if !botID.isEmpty, !targetID.isEmpty, botID.caseInsensitiveCompare(targetID) == .orderedSame {
            return true
        }
        return !botName.isEmpty && botName.caseInsensitiveCompare(targetName) == .orderedSame
    }
}

public extension FleetTodosSnapshot {
    /// Fast ID lookup table over user-visible tracked todos.
    var todoLookup: [Int: FleetBotTodo] {
        Dictionary(trackedTodos.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
    }

    /// Open work grouped into canonical priority sections (`Failed` → `In review` → `In progress` → `Queued`).
    /// What waits is in `waitingTodos`, for a section of its own.
    func groupedOpenSections() -> [FleetTodoGroup<FleetBotTodo>] {
        FleetTodoGrouping.group(openTrackedTodos.filter(\.isActionable), todo: { $0 })
    }

    /// Open tracked todos filtered to a specific bot (or all bots when `botID` is nil).
    func filteredOpenTodos(botID: String?, botName: String = "") -> [FleetBotTodo] {
        guard let botID else { return openTrackedTodos }
        return openTrackedTodos.filter { $0.matchesBot(id: botID, name: botName) }
    }
}

// MARK: - Playbook vs Standing Rule Partitioning & Budget State

/// Shared pure-Swift partition and budget calculator for a bot's Standing Rules & conditional Playbooks.
public struct BotPlaybookPartition: Sendable, Equatable {
    public let all: [BotPlaybook]
    public let standingRules: [BotPlaybook]
    public let conditionalPlaybooks: [BotPlaybook]
    public let activeStandingRules: [BotPlaybook]
    public let usedBytes: Int

    public init(_ playbooks: [BotPlaybook]) {
        self.all = playbooks
        self.standingRules = playbooks.filter(\.isStandingRule)
        self.conditionalPlaybooks = playbooks.filter { !$0.isStandingRule }
        self.activeStandingRules = standingRules.filter(\.enabled)
        self.usedBytes = activeStandingRules.reduce(0) { $0 + $1.bodyByteCount }
    }

    public var overBudget: Bool {
        usedBytes > BotPlaybookDraft.standingRuleBudgetBytes
            || activeStandingRules.count > BotPlaybookDraft.standingRuleMaxCount
    }

    /// e.g. `"1.2 / 3.0 KiB"`.
    public var budgetRatioText: String {
        let usedKB = Double(usedBytes) / 1024.0
        let capKB = Double(BotPlaybookDraft.standingRuleBudgetBytes) / 1024.0
        return String(format: "%.1f / %.1f KiB", usedKB, capKB)
    }

    /// e.g. `"2/3 active · 1.2 / 3.0 KiB"`.
    public var budgetSummary: String {
        SwarmHubL10n.tr("%lld/%lld active · %@", activeStandingRules.count, BotPlaybookDraft.standingRuleMaxCount, budgetRatioText)
    }

    /// Pure reducer applying an upserted or updated playbook into an existing list by `id`.
    public static func applying(_ updated: BotPlaybook, to list: [BotPlaybook]) -> [BotPlaybook] {
        var next = list
        if let index = next.firstIndex(where: { $0.id == updated.id }) {
            next[index] = updated
        } else {
            next.append(updated)
        }
        return next
    }
}

// MARK: - Mission Presentation & Budget Parsing

/// A bot's Heartbeat switch: whether it wakes itself, how often, and why it cannot now. The same on Mac and iPhone.
public struct HeartbeatSetting: Sendable, Equatable {
    public enum Hold: Sendable, Equatable { case sleeping, initiativeOff }

    /// The main bot always has a heartbeat: nobody else could wake it.
    public let isMainBot: Bool
    public let isOn: Bool
    public let intervalSeconds: Int
    public let hold: Hold?

    public init(mission: WorkspaceMission?, isMainBot: Bool, isSleeping: Bool, takesInitiative: Bool) {
        let live = mission.flatMap { $0.isLive ? $0 : nil }
        self.isMainBot = isMainBot
        isOn = isMainBot || live.map { !$0.isMainDirected } ?? false
        intervalSeconds = live?.intervalSeconds ?? MissionPresentation.defaultRhythm
        hold = isSleeping ? .sleeping : takesInitiative ? nil : .initiativeOff
    }

    public var showsInterval: Bool { isOn }

    /// 30 minutes to 24 hours, and the rhythm it has now when that is another one.
    public var intervals: [Int] {
        Array(Set(MissionPresentation.rhythms + [intervalSeconds])).sorted()
    }

    /// What the switch means now: the key of a string in each app's own table.
    public var captionKey: String {
        switch hold {
        case .sleeping: return "The heartbeat waits while this bot sleeps."
        case .initiativeOff: return "Turn on “Takes initiative” to use the heartbeat."
        case nil: break
        }
        if isMainBot { return "Always on for the main bot. It looks after the other bots." }
        return isOn ? "The bot wakes itself and goes on with its work, day and night."
            : "Off: the main bot wakes this bot when there is work."
    }
}

/// Shared pure-Swift formatting and parsing helpers for `WorkspaceMission` across macOS and iOS.
public enum MissionPresentation {
    public static let rhythms = [1_800, 3_600, 7_200, 14_400, 28_800, 43_200, 86_400]
    public static let defaultRhythm = 14_400
    public static let objectiveLimit = 2_000
    public static let wakeModes = ["main_directed", "self_timer"]

    public static func span(_ seconds: Int, clampSubMinuteToOneMinute: Bool = false) -> String {
        if seconds >= 86_400, seconds % 86_400 == 0 {
            let days = seconds / 86_400
            return days == 1 ? SwarmHubL10n.tr("day") : SwarmHubL10n.tr("%lld days", days)
        }
        if seconds >= 3_600, seconds % 3_600 == 0 {
            let hours = seconds / 3_600
            return hours == 1 ? SwarmHubL10n.tr("hour") : SwarmHubL10n.tr("%lld hours", hours)
        }
        if clampSubMinuteToOneMinute {
            return SwarmHubL10n.tr("%lld minutes", max(1, seconds / 60))
        }
        return seconds >= 60 ? SwarmHubL10n.tr("%lld minutes", seconds / 60) : SwarmHubL10n.tr("%lld seconds", seconds)
    }

    public static func rhythm(_ seconds: Int) -> String {
        SwarmHubL10n.tr("Every %@", span(seconds))
    }

    public static func rhythm(_ mission: WorkspaceMission) -> String {
        mission.isMainDirected
            ? SwarmHubL10n.tr("Main-directed")
            : SwarmHubL10n.tr("Every %@", span(mission.intervalSeconds, clampSubMinuteToOneMinute: true))
    }

    /// `"in 2 h"`, `"in 25 min"`, `"now"`.
    public static func until(_ nextMs: Int64, now: Date) -> String {
        let seconds = Int(Double(nextMs) / 1000 - now.timeIntervalSince1970)
        if seconds < 60 { return SwarmHubL10n.tr("now") }
        if seconds < 3_600 { return SwarmHubL10n.tr("in %lld min", seconds / 60) }
        if seconds < 86_400 { return SwarmHubL10n.tr("in %lld h", (seconds + 1_800) / 3_600) }
        return SwarmHubL10n.tr("in %lld d", (seconds + 43_200) / 86_400)
    }

    public static func wakeMode(_ mode: String) -> String {
        switch mode {
        case "main_directed": SwarmHubL10n.tr("Main-directed")
        case "self_timer": SwarmHubL10n.tr("Self-timer")
        default: mode.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    public static func cycleValue(_ value: String) -> String {
        switch value {
        case "productive": SwarmHubL10n.tr("Productive")
        case "blocked": SwarmHubL10n.tr("Blocked")
        case "no_op": SwarmHubL10n.tr("No-op")
        default: value.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    public static func backoffSummary(_ mission: WorkspaceMission, now: Date) -> String? {
        guard mission.isBackedOff(now: now), let untilMs = mission.backoffUntilMs else { return nil }
        let count = mission.consecutiveLowValue ?? 0
        if count > 1 {
            return SwarmHubL10n.tr("Backoff %@ (%lld× low-value)", until(untilMs, now: now), count)
        }
        return SwarmHubL10n.tr("Backoff %@", until(untilMs, now: now))
    }

    public static func cadenceSummary(_ mission: WorkspaceMission, now: Date) -> String? {
        var parts: [String] = []
        if let mode = mission.wakeMode {
            parts.append(wakeMode(mode))
        }
        if let value = mission.lastCycleValue {
            parts.append(SwarmHubL10n.tr("Last: %@", cycleValue(value)))
        }
        if mission.isOverBudget {
            parts.append(SwarmHubL10n.tr("Daily budget reached"))
        }
        if let backoff = backoffSummary(mission, now: now) {
            parts.append(backoff)
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    public static func number(_ value: Double) -> String {
        value == value.rounded() && abs(value) < 1e15
            ? String(format: "%.0f", value)
            : String(format: "%.2f", value)
    }

    /// `"15 stars (12 a week ago)"` (or with start fallback when `includeStartFallback` is true).
    public static func metricValue(_ metric: WorkspaceMission.Metric, includeStartFallback: Bool = false) -> String {
        let unit = metric.unit.isEmpty ? "" : " " + metric.unit
        let before: String
        if let weekAgo = metric.weekAgo {
            before = " " + SwarmHubL10n.tr("(%@ a week ago)", number(weekAgo))
        } else if includeStartFallback, metric.readings > 1, metric.first != metric.latest {
            before = " " + SwarmHubL10n.tr("(%@ at the start)", number(metric.first))
        } else {
            before = ""
        }
        return "\(number(metric.latest))\(unit)\(before)"
    }

    /// `"GitHub stars: 15 stars (12 a week ago)"`.
    public static func metric(_ metric: WorkspaceMission.Metric) -> String {
        "\(metric.name): \(metricValue(metric, includeStartFallback: true))"
    }

    public static func kind(_ kind: String) -> String {
        switch kind {
        case "did": SwarmHubL10n.tr("Did")
        case "learned": SwarmHubL10n.tr("Learned")
        case "note": SwarmHubL10n.tr("Note")
        case "question": SwarmHubL10n.tr("Question")
        case "missed": SwarmHubL10n.tr("Missed")
        case "signal": SwarmHubL10n.tr("Arrived")
        case "changed": SwarmHubL10n.tr("Changed")
        case "skipped_all_quiet": SwarmHubL10n.tr("Skipped (quiet)")
        default: kind.capitalized
        }
    }

    /// Parses a daily budget string: empty means no budget (`.some(nil)`), invalid input returns `nil`.
    public static func budget(_ input: String) -> Double?? {
        let text = input.trimmingCharacters(in: .whitespaces).replacingOccurrences(of: ",", with: ".")
        if text.isEmpty { return .some(nil) }
        guard text.wholeMatch(of: #/[0-9]+(?:\.[0-9]{1,2})?/#) != nil,
              let usd = Double(text),
              usd > 0,
              usd <= 10_000 else { return nil }
        return .some(usd)
    }
}

// MARK: - Inter-Bot Exchange State Helpers

/// Canonical deduplication key for an inter-bot exchange appearing in both `/api/history/...` and `/api/bots/history`.
public struct BotExchangeDedupeKey: Hashable, Sendable {
    public let exchangeID: Int
    public let isReply: Bool

    public init(exchangeID: Int, isReply: Bool) {
        self.exchangeID = exchangeID
        self.isReply = isReply
    }

    public static func keys(exchangeID: Int?, aboutID: Int?, isReply: Bool) -> [BotExchangeDedupeKey] {
        var result: [BotExchangeDedupeKey] = []
        if let exchangeID {
            result.append(BotExchangeDedupeKey(exchangeID: exchangeID, isReply: isReply))
        }
        if isReply, let aboutID {
            result.append(BotExchangeDedupeKey(exchangeID: aboutID, isReply: true))
        }
        return result
    }
}

/// Generic fold/unfold state tracker for collapsible exchange cards across macOS and iOS.
public struct BotExchangeFoldState<ID: Hashable & Sendable>: Equatable, Sendable {
    public private(set) var open: Set<ID>

    public init(open: Set<ID> = []) {
        self.open = open
    }

    public func isOpen(_ id: ID) -> Bool {
        open.contains(id)
    }

    public mutating func toggle(_ id: ID) {
        if open.contains(id) {
            open.remove(id)
        } else {
            open.insert(id)
        }
    }

    public mutating func foldAll() {
        open = []
    }
}
