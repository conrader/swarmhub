import Foundation
import Observation

/// Scoped observable state for high-churn Herdr polling data (presence, readiness, helpers,
/// agent readings, AI quotas, helper rosters, and SSH login requests).
///
/// Updating polling state for one bot only notifies views observing that specific bot's `BotBox`
/// (or the narrow quota / roster / SSH / fleet boxes for views that display server-wide state),
/// without broadcasting `AppStore.objectWillChange` across `ContentView`, `SidebarView`,
/// sibling `BotRowBody` rows, or unrelated pooled chat views.
@MainActor final class HerdrPollingState {
    /// Per-bot scoped observable state. Views for Bot A only observe Bot A's box.
    @Observable @MainActor final class BotBox {
        /// Incremented when this bot's structural presence changes (ignores token/cost-only ticks,
        /// which are isolated in `BotUsageBook`).
        var presenceRevision: UInt64 = 0
        /// Shared by the inspector, context popover and chat, independent of session usage.
        var chatSummary: ChatSummaryStatus = .idle
        /// Current readiness of this bot's agent.
        var readiness: HerdrAgentReadiness?
        var restartingSession = false
        var recoveringVaultSession = false
        /// Current runtime/model reading of this bot's agent.
        var reading: HerdrAgentReading?
        /// Shared by the model inspector and chat menu, scoped to this bot on its current server.
        /// A nil snapshot is unknown. A snapshot with a nil level selects Default (Auto).
        private(set) var codexEffort: (server: HerdrServer, level: String?)?
        var savingCodexEffort = false
        @ObservationIgnored private var effortUpdated: ContinuousClock.Instant?

        func selectsCodexEffort(_ level: String?, on server: HerdrServer) -> Bool {
            guard let codexEffort else { return false }
            return codexEffort.server == server && codexEffort.level == level
        }

        /// A poll or inspector read started before a successful save must not undo it.
        func recordCodexEffort(_ level: String?, on server: HerdrServer, readStarted: ContinuousClock.Instant? = nil) {
            if let readStarted {
                guard !savingCodexEffort, effortUpdated.map({ $0 <= readStarted }) ?? true else { return }
            }
            effortUpdated = readStarted ?? .now
            if !selectsCodexEffort(level, on: server) { codexEffort = (server, level) }
        }

        /// Incremented when any `herdrHelpers`, `herdrHelperReads`, or `helperGroupNames` entry
        /// belonging to this bot changes.
        var helpersRevision: UInt64 = 0
        /// Whether this bot currently has any root sidebar helper sessions (`source == nil && hasSidebarSessions`).
        var hasSidebarHelperSessions: Bool = false
        /// Live checklist steps for this bot's active turn.
        var liveSteps: [HerdrTodoStep] = []
        /// The plan of this bot's current work, when its workspace knows plans.
        var livePlan: TurnPlan?
        /// The window this bot has stood at for an hour or longer; its row carries a mark (`AppStore+StuckWindows.swift`).
        fileprivate(set) var stuckWindow: HerdrStuckWindow?
        /// Incremented whenever `liveSteps` changes for this bot.
        var liveStepsRevision: UInt64 = 0

        init(readiness: HerdrAgentReadiness?, reading: HerdrAgentReading?, hasSidebarHelperSessions: Bool, liveSteps: [HerdrTodoStep] = []) {
            self.readiness = readiness
            self.reading = reading
            self.hasSidebarHelperSessions = hasSidebarHelperSessions
            self.liveSteps = liveSteps
        }
    }

    /// Scoped observable state for server-wide AI quotas (rendered in the sidebar quota footer).
    @Observable @MainActor final class QuotaBox {
        var quotasByServer: [String: [AIQuota.Row]] = [:]
        // A bot can move before either server reports a different quota or presence.
        var serverRevision: UInt64 = 0
    }

    /// The composer observes only its server's one-minute average. Other telemetry (e.g. RSS)
    /// is sampled when opening the quota popover and must not redraw the composer on each poll.
    @Observable @MainActor final class ServerLoadBox {
        @ObservationIgnored private(set) var snapshot: ServerLoadSnapshot?
        private(set) var average: Double?
        private(set) var isLoading = true

        func record(_ snapshot: ServerLoadSnapshot?) {
            self.snapshot = snapshot
            if isLoading { isLoading = false }
            let next = snapshot?.oneMinuteLoadAverage
            if average != next { average = next }
        }
    }

    /// Scoped observable state for server helper rosters (workspace availability in overview/active helpers).
    @Observable @MainActor final class RosterBox {
        var rostersByServer: [String: HerdrHelperRoster] = [:]
    }

    /// Scoped observable state for SSH login request banners (`ContentView` bottom bar only).
    @Observable @MainActor final class SSHLoginBox {
        var requestsByServer: [String: HerdrServer] = [:]
    }

    /// Scoped observable state for `/api/fleet/todos` snapshots and the open todo badge.
    /// `openBadgeCount` is separated so `SidebarView`'s Todos badge only invalidates when the count changes,
    /// and `byServer` ignores `generatedMs`-only poll ticks so unchanged 15s polls cause zero invalidations.
    @Observable @MainActor final class TodosBox {
        var byServer: [String: FleetTodosResponse] = [:]
        var openBadgeCount: Int = 0
        var contentRevision: UInt64 = 0
        var liveStepsRevision: UInt64 = 0
    }

    /// Fleet-wide revisions for views that aggregate polling state across all bots
    /// (e.g. `MenuBarSummary`, `WorkspaceActivityView`, fleet-wide `HerdrActiveHelpersSection`,
    /// `WorkspaceTerminals`, `NativeThreadOutput`).
    @Observable @MainActor final class FleetBox {
        var helpersRevision: UInt64 = 0
        var presenceRevision: UInt64 = 0
        var readinessRevision: UInt64 = 0
    }

    private(set) var presence: [UUID: HerdrAgentPresence] = [:]
    private(set) var readiness: [UUID: HerdrAgentReadiness] = [:]
    private(set) var readings: [UUID: HerdrAgentReading] = [:]
    private(set) var helpers: [HerdrHelperParent: HerdrClient.Helpers] = [:]
    private(set) var helperReads: [HerdrHelperParent: HerdrHelperRead] = [:]
    private(set) var helperGroupNames: [HerdrHelperParent: String] = [:]
    private(set) var liveSteps: [UUID: [HerdrTodoStep]] = [:]
    private(set) var livePlans: [UUID: TurnPlan] = [:]
    private(set) var stuckWindows: [UUID: HerdrStuckWindow] = [:]

    // An edited endpoint can keep its server ID. Never reuse the previous host's reading.
    var serverLoads: [HerdrServer: ServerLoadBox] = [:]

    func serverLoad(for server: HerdrServer) -> ServerLoadBox {
        if let existing = serverLoads[server] { return existing }
        let box = ServerLoadBox()
        serverLoads[server] = box
        return box
    }

    let quotas = QuotaBox()
    let rosters = RosterBox()
    let sshLogins = SSHLoginBox()
    let todos = TodosBox()
    let fleet = FleetBox()

    private var botBoxes: [UUID: BotBox] = [:]
    private var todoMentionCache: [UUID: (serverID: String, contentRev: UInt64, stepsRev: UInt64, items: [TodoMentionItem])] = [:]

    /// Called when attention-relevant polling state (structural presence, readiness, or helpers) changes
    /// so `WorkspaceAttentionCache` marks its snapshot dirty without broadcasting `objectWillChange`.
    var onAttentionRelevantChange: (() -> Void)?

    func botBox(for botID: UUID) -> BotBox {
        if let existing = botBoxes[botID] { return existing }
        let created = BotBox(
            readiness: readiness[botID],
            reading: readings[botID],
            hasSidebarHelperSessions: computeHasSidebarHelperSessions(for: botID),
            liveSteps: liveSteps[botID] ?? []
        )
        created.livePlan = livePlans[botID]
        created.stuckWindow = stuckWindows[botID]
        botBoxes[botID] = created
        return created
    }

    private func computeHasSidebarHelperSessions(for botID: UUID) -> Bool {
        helpers.contains { $0.key.botID == botID && $0.key.source == nil && $0.value.hasSidebarSessions }
    }

    @discardableResult
    func setPresence(_ newValue: [UUID: HerdrAgentPresence]) -> [UUID: HerdrAgentPresence] {
        let old = presence
        var changedIDs = Set<UUID>()
        for (id, value) in newValue {
            if let prev = old[id] {
                if !prev.structurallyEquals(value) { changedIDs.insert(id) }
            } else {
                changedIDs.insert(id)
            }
        }
        for id in old.keys where newValue[id] == nil {
            changedIDs.insert(id)
        }
        presence = newValue
        if !changedIDs.isEmpty {
            for id in changedIDs {
                botBoxes[id]?.presenceRevision &+= 1
            }
            fleet.presenceRevision &+= 1
            onAttentionRelevantChange?()
        }
        return old
    }

    @discardableResult
    func setReadiness(_ newValue: [UUID: HerdrAgentReadiness]) -> Bool {
        let old = readiness
        var changedIDs = Set<UUID>()
        for (id, value) in newValue where old[id] != value {
            changedIDs.insert(id)
        }
        for id in old.keys where newValue[id] == nil {
            changedIDs.insert(id)
        }
        guard !changedIDs.isEmpty else { return false }
        readiness = newValue
        for id in changedIDs {
            botBoxes[id]?.readiness = newValue[id]
        }
        fleet.readinessRevision &+= 1
        onAttentionRelevantChange?()
        return true
    }

    func setReadings(_ newValue: [UUID: HerdrAgentReading]) {
        let old = readings
        var changedIDs = Set<UUID>()
        for (id, value) in newValue where old[id] != value {
            changedIDs.insert(id)
        }
        for id in old.keys where newValue[id] == nil {
            changedIDs.insert(id)
        }
        guard !changedIDs.isEmpty else { return }
        readings = newValue
        for id in changedIDs {
            botBoxes[id]?.reading = newValue[id]
        }
    }

    @discardableResult
    func setHelpers(_ newValue: [HerdrHelperParent: HerdrClient.Helpers]) -> Bool {
        let old = helpers
        var changedBotIDs = Set<UUID>()
        for (parent, value) in newValue where old[parent] != value {
            changedBotIDs.insert(parent.botID)
        }
        for parent in old.keys where newValue[parent] == nil {
            changedBotIDs.insert(parent.botID)
        }
        helpers = newValue
        guard !changedBotIDs.isEmpty else { return false }
        for id in changedBotIDs {
            if let box = botBoxes[id] {
                box.helpersRevision &+= 1
                let nextHas = computeHasSidebarHelperSessions(for: id)
                if box.hasSidebarHelperSessions != nextHas {
                    box.hasSidebarHelperSessions = nextHas
                }
            }
        }
        fleet.helpersRevision &+= 1
        onAttentionRelevantChange?()
        return true
    }

    @discardableResult
    func setHelperReads(_ newValue: [HerdrHelperParent: HerdrHelperRead]) -> Bool {
        let old = helperReads
        var changedBotIDs = Set<UUID>()
        for (parent, value) in newValue where old[parent] != value {
            changedBotIDs.insert(parent.botID)
        }
        for parent in old.keys where newValue[parent] == nil {
            changedBotIDs.insert(parent.botID)
        }
        helperReads = newValue
        guard !changedBotIDs.isEmpty else { return false }
        for id in changedBotIDs {
            botBoxes[id]?.helpersRevision &+= 1
        }
        fleet.helpersRevision &+= 1
        return true
    }

    func setHelperGroupNames(_ newValue: [HerdrHelperParent: String]) {
        let old = helperGroupNames
        var changedBotIDs = Set<UUID>()
        for (parent, value) in newValue where old[parent] != value {
            changedBotIDs.insert(parent.botID)
        }
        for parent in old.keys where newValue[parent] == nil {
            changedBotIDs.insert(parent.botID)
        }
        helperGroupNames = newValue
        guard !changedBotIDs.isEmpty else { return }
        for id in changedBotIDs {
            botBoxes[id]?.helpersRevision &+= 1
        }
        fleet.helpersRevision &+= 1
    }

    func setQuotas(_ newValue: [String: [AIQuota.Row]]) {
        if quotas.quotasByServer != newValue {
            quotas.quotasByServer = newValue
        }
    }

    func setRosters(_ newValue: [String: HerdrHelperRoster]) {
        if rosters.rostersByServer != newValue {
            rosters.rostersByServer = newValue
        }
    }

    func setSSHLogins(_ newValue: [String: HerdrServer]) {
        if sshLogins.requestsByServer != newValue {
            sshLogins.requestsByServer = newValue
        }
    }

    private func recomputeTodoBadgeCount() {
        let next = todos.byServer.values.reduce(0) { $0 + $1.openBadgeCount }
        if todos.openBadgeCount != next {
            todos.openBadgeCount = next
        }
    }

    func setLivePlans(_ newValue: [UUID: TurnPlan]) {
        let old = livePlans
        guard old != newValue else { return }
        livePlans = newValue
        for id in Set(old.keys).union(newValue.keys) where old[id] != newValue[id] {
            botBoxes[id]?.livePlan = newValue[id]
        }
    }

    func setStuckWindows(_ newValue: [UUID: HerdrStuckWindow]) {
        let old = stuckWindows
        guard old != newValue else { return }
        stuckWindows = newValue
        for id in Set(old.keys).union(newValue.keys) where old[id] != newValue[id] {
            botBoxes[id]?.stuckWindow = newValue[id]
        }
    }

    func setLiveSteps(_ newValue: [UUID: [HerdrTodoStep]]) {
        let old = liveSteps
        var changedIDs = Set<UUID>()
        for (id, steps) in newValue where old[id] != steps {
            changedIDs.insert(id)
        }
        for id in old.keys where newValue[id] == nil {
            changedIDs.insert(id)
        }
        guard !changedIDs.isEmpty else { return }
        liveSteps = newValue
        for id in changedIDs {
            if let box = botBoxes[id] {
                box.liveSteps = newValue[id] ?? []
                box.liveStepsRevision &+= 1
            }
            todoMentionCache.removeValue(forKey: id)
        }
        todos.liveStepsRevision &+= 1
    }

    func setFleetTodos(_ newValue: [String: FleetTodosResponse]) {
        let old = todos.byServer
        if old.count == newValue.count {
            var contentChanged = false
            for (serverID, response) in newValue {
                guard let prev = old[serverID], prev.contentEquals(response) else {
                    contentChanged = true
                    break
                }
            }
            if !contentChanged { return }
        }
        todos.byServer = newValue
        todos.contentRevision &+= 1
        todoMentionCache.removeAll(keepingCapacity: true)
        recomputeTodoBadgeCount()
    }

    func cachedTodoMentionItems(for botID: UUID, serverID: String, build: () -> [TodoMentionItem]) -> [TodoMentionItem] {
        let contentRev = todos.contentRevision
        let stepsRev = botBoxes[botID]?.liveStepsRevision ?? todos.liveStepsRevision
        if let hit = todoMentionCache[botID],
           hit.serverID == serverID,
           hit.contentRev == contentRev,
           hit.stepsRev == stepsRev {
            return hit.items
        }
        let items = build()
        todoMentionCache[botID] = (serverID, contentRev, stepsRev, items)
        return items
    }
}
