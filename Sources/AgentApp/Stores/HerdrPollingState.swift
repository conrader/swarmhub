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
        /// Current readiness of this bot's agent.
        var readiness: HerdrAgentReadiness?
        /// Current runtime/model reading of this bot's agent.
        var reading: HerdrAgentReading?
        /// Incremented when any `herdrHelpers`, `herdrHelperReads`, or `helperGroupNames` entry
        /// belonging to this bot changes.
        var helpersRevision: UInt64 = 0
        /// Whether this bot currently has any root sidebar helper sessions (`source == nil && hasSidebarSessions`).
        var hasSidebarHelperSessions: Bool = false

        init(readiness: HerdrAgentReadiness?, reading: HerdrAgentReading?, hasSidebarHelperSessions: Bool) {
            self.readiness = readiness
            self.reading = reading
            self.hasSidebarHelperSessions = hasSidebarHelperSessions
        }
    }

    /// Scoped observable state for server-wide AI quotas (rendered in the sidebar quota footer).
    @Observable @MainActor final class QuotaBox {
        var quotasByServer: [String: [AIQuota.Row]] = [:]
    }

    /// Scoped observable state for server helper rosters (workspace availability in overview/active helpers).
    @Observable @MainActor final class RosterBox {
        var rostersByServer: [String: HerdrHelperRoster] = [:]
    }

    /// Scoped observable state for SSH login request banners (`ContentView` bottom bar only).
    @Observable @MainActor final class SSHLoginBox {
        var requestsByServer: [String: HerdrServer] = [:]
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

    let quotas = QuotaBox()
    let rosters = RosterBox()
    let sshLogins = SSHLoginBox()
    let fleet = FleetBox()

    private var botBoxes: [UUID: BotBox] = [:]

    /// Called when attention-relevant polling state (structural presence, readiness, or helpers) changes
    /// so `WorkspaceAttentionCache` marks its snapshot dirty without broadcasting `objectWillChange`.
    var onAttentionRelevantChange: (() -> Void)?

    func botBox(for botID: UUID) -> BotBox {
        if let existing = botBoxes[botID] { return existing }
        let created = BotBox(
            readiness: readiness[botID],
            reading: readings[botID],
            hasSidebarHelperSessions: computeHasSidebarHelperSessions(for: botID)
        )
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
}
