import Foundation

// MARK: - Sessions, Bot Directory & Workspace Summary DTOs

/// Reference to a saved agent session on a HerdrWorkspace server.
public struct WorkspaceSessionRef: Codable, Sendable, Hashable {
    public let core: String
    public let address: String
    public let createdMs: Int64

    public enum CodingKeys: String, CodingKey {
        case core
        case address
        case createdMs = "created_ms"
    }

    public init(core: String, address: String, createdMs: Int64) {
        self.core = core
        self.address = address
        self.createdMs = createdMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        core = try c.decodeWire(String.self, "core")
        address = try c.decodeWire(String.self, "address")
        createdMs = try c.decodeWire(Int64.self, "created_ms")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(core, forKey: .core)
        try c.encode(address, forKey: .address)
        try c.encode(createdMs, forKey: .createdMs)
    }
}

/// Summary of a bot from `GET /api/bots`.
public struct BotSummary: Codable, Sendable, Identifiable, Equatable {
    public struct Last: Codable, Sendable, Equatable {
        public let kind: String
        public var state: String
        public let text: String
        public let atMs: Int64

        public enum CodingKeys: String, CodingKey {
            case kind
            case state
            case text
            case atMs = "at_ms"
        }

        public init(kind: String, state: String = "", text: String, atMs: Int64) {
            self.kind = kind
            self.state = state
            self.text = text
            self.atMs = atMs
        }

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: WireKey.self)
            kind = try c.decodeWire(String.self, "kind")
            state = try c.decodeWireIfPresent(String.self, "state") ?? ""
            text = try c.decodeWire(String.self, "text")
            atMs = try c.decodeWire(Int64.self, "at_ms")
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: CodingKeys.self)
            try c.encode(kind, forKey: .kind)
            try c.encode(state, forKey: .state)
            try c.encode(text, forKey: .text)
            try c.encode(atMs, forKey: .atMs)
        }
    }

    /// The window or prompt the bot's own session stands at and cannot get past, and since when.
    public struct BlockedWindow: Codable, Sendable, Equatable {
        /// A window this old was most likely seen by nobody: the bot's row carries a mark.
        public static let stuckAfter: TimeInterval = 3600
        public let sinceMs: Int64

        public init(sinceMs: Int64) { self.sinceMs = sinceMs }

        public init(from decoder: Decoder) throws {
            sinceMs = try decoder.container(keyedBy: WireKey.self).decodeWire(Int64.self, "since_ms")
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: CodingKeys.self)
            try c.encode(sinceMs, forKey: .sinceMs)
        }

        private enum CodingKeys: String, CodingKey { case sinceMs = "since_ms" }

        /// Since when the bot is stuck there; nil while the window is newer than `stuckAfter` or unset.
        public func stuckSince(now: Date) -> Date? {
            guard sinceMs > 1_000_000_000_000 else { return nil }
            let since = Date(timeIntervalSince1970: Double(sinceMs) / 1000)
            return now.timeIntervalSince(since) >= Self.stuckAfter ? since : nil
        }
    }

    public let id: String
    public var name: String
    public let agentName: String
    public let main: Bool
    public let template: String
    public let model: String
    public let instructions: String
    public var projects: [Int]
    public var unread: Int
    public var readThrough: Int
    /// The newest line of the bot's conversation, from a workspace that sends it.
    public var last: Last?
    /// The bot's newest non-helper session, from a workspace that sends it.
    public var latestSession: WorkspaceSessionRef?
    /// The person put it to sleep: it starts nothing by itself and takes no messages from other bots.
    public var sleeping: Bool
    /// Off: its missions, heartbeat and planned check-ins wait.
    public var takesInitiative: Bool
    /// From a workspace that sends it; nil when no window is open.
    public var blockedWindow: BlockedWindow?
    /// Grows with every change to the bot's settings, whoever made it: the `base_revision` of the next change. Nil from
    /// an older workspace, which takes a change without one.
    public var revision: Int64?

    public enum CodingKeys: String, CodingKey {
        case id, name, main, template, model, instructions, projects, unread, last, sleeping, revision
        case takesInitiative = "takes_initiative"
        case agentName = "agent_name"
        case readThrough = "read_through"
        case latestSession = "latest_session"
        case blockedWindow = "blocked_window"
    }

    public init(
        id: String,
        name: String,
        agentName: String,
        main: Bool,
        template: String,
        model: String,
        instructions: String,
        projects: [Int] = [],
        unread: Int = 0,
        readThrough: Int = 0,
        last: Last? = nil,
        latestSession: WorkspaceSessionRef? = nil,
        sleeping: Bool = false,
        takesInitiative: Bool = true,
        blockedWindow: BlockedWindow? = nil,
        revision: Int64? = nil
    ) {
        self.id = id
        self.name = name
        self.agentName = agentName
        self.main = main
        self.template = template
        self.model = model
        self.instructions = instructions
        self.projects = projects
        self.unread = unread
        self.readThrough = readThrough
        self.last = last
        self.latestSession = latestSession
        self.sleeping = sleeping
        self.takesInitiative = takesInitiative
        self.blockedWindow = blockedWindow
        self.revision = revision
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(String.self, "id")
        name = try c.decodeWire(String.self, "name")
        agentName = try c.decodeWire(String.self, "agent_name")
        main = try c.decodeWire(Bool.self, "main")
        template = try c.decodeWire(String.self, "template")
        model = try c.decodeWire(String.self, "model")
        instructions = try c.decodeWire(String.self, "instructions")
        projects = try c.decodeWireIfPresent([Int].self, "projects") ?? []
        unread = try c.decodeWireIfPresent(Int.self, "unread") ?? 0
        readThrough = try c.decodeWireIfPresent(Int.self, "read_through") ?? 0
        last = try c.decodeWireIfPresent(Last.self, "last")
        latestSession = try c.decodeWireIfPresent(WorkspaceSessionRef.self, "latest_session")
        sleeping = try c.decodeWireIfPresent(Bool.self, "sleeping") ?? false
        takesInitiative = try c.decodeWireIfPresent(Bool.self, "takes_initiative") ?? true
        // Never a reason to lose the whole list.
        blockedWindow = (try? c.decodeWireIfPresent(BlockedWindow.self, "blocked_window")) ?? nil
        revision = (try? c.decodeWireIfPresent(Int64.self, "revision")) ?? nil
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(name, forKey: .name)
        try c.encode(agentName, forKey: .agentName)
        try c.encode(main, forKey: .main)
        try c.encode(template, forKey: .template)
        try c.encode(model, forKey: .model)
        try c.encode(instructions, forKey: .instructions)
        try c.encode(projects, forKey: .projects)
        try c.encode(unread, forKey: .unread)
        try c.encode(readThrough, forKey: .readThrough)
        try c.encodeIfPresent(last, forKey: .last)
        try c.encodeIfPresent(latestSession, forKey: .latestSession)
        try c.encode(sleeping, forKey: .sleeping)
        try c.encode(takesInitiative, forKey: .takesInitiative)
        try c.encodeIfPresent(blockedWindow, forKey: .blockedWindow)
        try c.encodeIfPresent(revision, forKey: .revision)
    }
}

/// Directory payload returned by `GET /api/bots`.
public struct BotDirectory: Codable, Sendable, Equatable {
    public let bots: [BotSummary]
    public let main: String?

    public init(bots: [BotSummary], main: String? = nil) {
        self.bots = bots
        self.main = main
    }
}

/// The one bot per server that holds the Browser Box (`GET /api/browser-box/bot`).
public struct BrowserBoxHolder: Codable, Sendable, Equatable {
    public let bot: String?

    public init(bot: String? = nil) {
        self.bot = bot
    }
}

/// Metadata for a file attached to a history task entry.
public struct HistoryTaskFile: Codable, Sendable, Equatable, Identifiable {
    public let id: Int
    public let name: String
    public let bytes: Int

    public init(id: Int, name: String, bytes: Int) {
        self.id = id
        self.name = name
        self.bytes = bytes
    }
}

// MARK: - Missions

/// A standing mission kept running in cycles by HerdrWorkspace (`bots/missions.rs`).
public struct WorkspaceMission: Codable, Sendable, Equatable, Identifiable {
    public struct Metric: Codable, Sendable, Equatable, Identifiable {
        public let name: String
        public let unit: String
        public let first: Double
        public let latest: Double
        /// The newest reading that is at least a week old.
        public var weekAgo: Double?
        public let readings: Int
        public var id: String { name }

        public enum CodingKeys: String, CodingKey {
            case name, unit, first, latest, readings
            case weekAgo = "week_ago"
        }

        public init(
            name: String,
            unit: String,
            first: Double,
            latest: Double,
            weekAgo: Double? = nil,
            readings: Int = 0
        ) {
            self.name = name
            self.unit = unit
            self.first = first
            self.latest = latest
            self.weekAgo = weekAgo
            self.readings = readings
        }

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: WireKey.self)
            name = try c.decodeWire(String.self, "name")
            unit = try c.decodeWire(String.self, "unit")
            first = try c.decodeWire(Double.self, "first")
            latest = try c.decodeWire(Double.self, "latest")
            weekAgo = try c.decodeWireIfPresent(Double.self, "week_ago")
            readings = try c.decodeWireIfPresent(Int.self, "readings") ?? 0
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: CodingKeys.self)
            try c.encode(name, forKey: .name)
            try c.encode(unit, forKey: .unit)
            try c.encode(first, forKey: .first)
            try c.encode(latest, forKey: .latest)
            try c.encodeIfPresent(weekAgo, forKey: .weekAgo)
            try c.encode(readings, forKey: .readings)
        }
    }

    public let id: Int
    public let bot: String
    public let objective: String
    /// `active` or `stopped` (older servers before v158 may still send `paused`).
    public let state: String
    /// Legacy pause reason from older servers before v158.
    public var pause: String?
    public let intervalSeconds: Int
    public var dailyBudgetUsd: Double?
    public let spentTodayUsd: Double
    public let cycle: Int
    public let nextMs: Int64
    /// A cycle is with the bot's agent now.
    public let running: Bool
    /// Cycles in a row without a new result.
    public let stalls: Int
    public let missed: Int
    public let detail: String
    public let nextStep: String
    public var metrics: [Metric]?
    /// `main_directed` (woken by main bot) or `self_timer` (standalone periodic heartbeat).
    public var wakeMode: String?
    public var lastValue: String?
    /// Last cycle value reported for auto-backoff: `productive`, `blocked` or `no_op`.
    public var lastCycleValue: String?
    public var consecutiveLowValue: Int?
    public var backoffUntilMs: Int64?

    public var isLive: Bool { state != "stopped" }
    public var isOverBudget: Bool { dailyBudgetUsd.map { spentTodayUsd >= $0 } ?? false }
    public var effectiveWakeMode: String { wakeMode ?? "self_timer" }
    public var isMainDirected: Bool { effectiveWakeMode == "main_directed" }

    public func isBackedOff(now: Date) -> Bool {
        guard let backoffUntilMs else { return false }
        return Double(backoffUntilMs) / 1000 > now.timeIntervalSince1970
    }

    public enum CodingKeys: String, CodingKey {
        case id, bot, objective, state, pause, cycle, running, stalls, missed, detail, metrics
        case intervalSeconds = "interval_seconds"
        case dailyBudgetUsd = "daily_budget_usd"
        case spentTodayUsd = "spent_today_usd"
        case nextMs = "next_ms"
        case nextStep = "next_step"
        case wakeMode = "wake_mode"
        case lastValue = "last_value"
        case lastCycleValue = "last_cycle_value"
        case consecutiveLowValue = "consecutive_low_value"
        case backoffUntilMs = "backoff_until_ms"
    }

    public init(
        id: Int,
        bot: String,
        objective: String,
        state: String,
        pause: String? = nil,
        intervalSeconds: Int,
        dailyBudgetUsd: Double? = nil,
        spentTodayUsd: Double = 0,
        cycle: Int,
        nextMs: Int64,
        running: Bool,
        stalls: Int,
        missed: Int = 0,
        detail: String,
        nextStep: String,
        metrics: [Metric]? = nil,
        wakeMode: String? = nil,
        lastValue: String? = nil,
        lastCycleValue: String? = nil,
        consecutiveLowValue: Int? = nil,
        backoffUntilMs: Int64? = nil
    ) {
        self.id = id
        self.bot = bot
        self.objective = objective
        self.state = state
        self.pause = pause
        self.intervalSeconds = intervalSeconds
        self.dailyBudgetUsd = dailyBudgetUsd
        self.spentTodayUsd = spentTodayUsd
        self.cycle = cycle
        self.nextMs = nextMs
        self.running = running
        self.stalls = stalls
        self.missed = missed
        self.detail = detail
        self.nextStep = nextStep
        self.metrics = metrics
        self.wakeMode = wakeMode
        self.lastValue = lastValue
        self.lastCycleValue = lastCycleValue
        self.consecutiveLowValue = consecutiveLowValue
        self.backoffUntilMs = backoffUntilMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(Int.self, "id")
        bot = try c.decodeWire(String.self, "bot")
        objective = try c.decodeWire(String.self, "objective")
        state = try c.decodeWire(String.self, "state")
        pause = try c.decodeWireIfPresent(String.self, "pause")
        intervalSeconds = try c.decodeWire(Int.self, "interval_seconds")
        dailyBudgetUsd = try c.decodeWireIfPresent(Double.self, "daily_budget_usd")
        spentTodayUsd = try c.decodeWireIfPresent(Double.self, "spent_today_usd") ?? 0
        cycle = try c.decodeWire(Int.self, "cycle")
        nextMs = try c.decodeWire(Int64.self, "next_ms")
        running = try c.decodeWire(Bool.self, "running")
        stalls = try c.decodeWire(Int.self, "stalls")
        missed = try c.decodeWireIfPresent(Int.self, "missed") ?? 0
        detail = try c.decodeWire(String.self, "detail")
        nextStep = try c.decodeWire(String.self, "next_step")
        metrics = try c.decodeWireIfPresent([Metric].self, "metrics")
        wakeMode = try c.decodeWireIfPresent(String.self, "wake_mode")
        lastValue = try c.decodeWireIfPresent(String.self, "last_value")
        lastCycleValue = try c.decodeWireIfPresent(String.self, "last_cycle_value")
        consecutiveLowValue = try c.decodeWireIfPresent(Int.self, "consecutive_low_value")
        backoffUntilMs = try c.decodeWireIfPresent(Int64.self, "backoff_until_ms")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(bot, forKey: .bot)
        try c.encode(objective, forKey: .objective)
        try c.encode(state, forKey: .state)
        try c.encodeIfPresent(pause, forKey: .pause)
        try c.encode(intervalSeconds, forKey: .intervalSeconds)
        try c.encodeIfPresent(dailyBudgetUsd, forKey: .dailyBudgetUsd)
        try c.encode(spentTodayUsd, forKey: .spentTodayUsd)
        try c.encode(cycle, forKey: .cycle)
        try c.encode(nextMs, forKey: .nextMs)
        try c.encode(running, forKey: .running)
        try c.encode(stalls, forKey: .stalls)
        try c.encode(missed, forKey: .missed)
        try c.encode(detail, forKey: .detail)
        try c.encode(nextStep, forKey: .nextStep)
        try c.encodeIfPresent(metrics, forKey: .metrics)
        try c.encodeIfPresent(wakeMode, forKey: .wakeMode)
        try c.encodeIfPresent(lastValue, forKey: .lastValue)
        try c.encodeIfPresent(lastCycleValue, forKey: .lastCycleValue)
        try c.encodeIfPresent(consecutiveLowValue, forKey: .consecutiveLowValue)
        try c.encodeIfPresent(backoffUntilMs, forKey: .backoffUntilMs)
    }
}

/// A single journal entry on a bot's mission.
public struct MissionJournalEntry: Codable, Sendable, Equatable, Identifiable {
    public let id: Int
    public let cycle: Int
    /// `did`, `learned`, `note`, `question`, `missed`, `signal`, or `changed`.
    public let kind: String
    public let text: String
    public let atMs: Int64

    public enum CodingKeys: String, CodingKey {
        case id, cycle, kind, text
        case atMs = "at_ms"
    }

    public init(id: Int, cycle: Int, kind: String, text: String, atMs: Int64) {
        self.id = id
        self.cycle = cycle
        self.kind = kind
        self.text = text
        self.atMs = atMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(Int.self, "id")
        cycle = try c.decodeWire(Int.self, "cycle")
        kind = try c.decodeWire(String.self, "kind")
        text = try c.decodeWire(String.self, "text")
        atMs = try c.decodeWire(Int64.self, "at_ms")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(cycle, forKey: .cycle)
        try c.encode(kind, forKey: .kind)
        try c.encode(text, forKey: .text)
        try c.encode(atMs, forKey: .atMs)
    }
}

/// Response from `GET /api/bots/{id}/mission`.
public struct WorkspaceMissionPage: Codable, Sendable, Equatable {
    public typealias Entry = MissionJournalEntry

    public let mission: WorkspaceMission?
    public var journal: [MissionJournalEntry]?

    public init(mission: WorkspaceMission?, journal: [MissionJournalEntry]? = nil) {
        self.mission = mission
        self.journal = journal
    }
}
