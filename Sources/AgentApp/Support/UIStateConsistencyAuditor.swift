import Foundation

/// Pure, deterministic detector for contradictory macOS UI vs server states and Browser Box
/// viewer connecting hangs (#todo-8504). Performs zero network I/O and zero blocking work;
/// callers feed snapshots from existing polling ticks or viewer state transitions and forward
/// any returned `Finding` values to `UIClickDiagnostics`.
struct UIStateConsistencyAuditor: Sendable {
    static let defaultCooldownSeconds: TimeInterval = 60
    static let defaultReadyContradictionThreshold: TimeInterval = 15
    static let defaultWorkingContradictionThreshold: TimeInterval = 30
    static let defaultUnreadContradictionThreshold: TimeInterval = 5
    static let defaultBrowserBoxConnectingThreshold: TimeInterval = 5
    static let maxTrackedKeys = 512

    enum ContradictionKind: String, Codable, Hashable, Sendable {
        case standingContradiction = "standing_contradiction"
        case unreadContradiction = "unread_contradiction"
        case browserBoxConnectingHang = "browser_box_connecting_hang"
    }

    struct Finding: Equatable, Sendable {
        let kind: ContradictionKind
        let botID: UUID?
        let botName: String?
        let reason: String
        let elapsedSeconds: TimeInterval
        let details: [String: String]
    }

    struct BotStandingSnapshot: Equatable, Sendable {
        enum UIStanding: String, Equatable, Sendable {
            case ready
            case working
            case waking
            case queued
            case needsYou = "needs_you"
            case sleeping
            case other
        }

        let botID: UUID
        let botName: String
        let uiStanding: UIStanding
        /// When the local UI turn started working, if known (logged for context only;
        /// contradiction duration is measured from when server-idle disagreement began).
        let uiWorkingSince: Date?
        /// True when the latest server snapshot reports an active turn or working helper for this bot.
        let serverHasActiveTurn: Bool
        /// True when the latest server snapshot (or local queue state) reports an undelivered/pending user message.
        let serverHasPendingMessage: Bool
        /// Timestamp of the oldest undelivered/queued user message for this bot, if known.
        let oldestUndeliveredMessageAt: Date?
        /// True when the server agent is starting up or blocked at a prompt (not idle).
        let serverIsStartingOrBlocked: Bool
        let serverAgentState: String?
        let serverTaskState: String?

        init(
            botID: UUID,
            botName: String,
            uiStanding: UIStanding,
            uiWorkingSince: Date? = nil,
            serverHasActiveTurn: Bool = false,
            serverHasPendingMessage: Bool = false,
            oldestUndeliveredMessageAt: Date? = nil,
            serverIsStartingOrBlocked: Bool = false,
            serverAgentState: String? = nil,
            serverTaskState: String? = nil
        ) {
            self.botID = botID
            self.botName = botName
            self.uiStanding = uiStanding
            self.uiWorkingSince = uiWorkingSince
            self.serverHasActiveTurn = serverHasActiveTurn
            self.serverHasPendingMessage = serverHasPendingMessage
            self.oldestUndeliveredMessageAt = oldestUndeliveredMessageAt
            self.serverIsStartingOrBlocked = serverIsStartingOrBlocked
            self.serverAgentState = serverAgentState
            self.serverTaskState = serverTaskState
        }
    }

    struct BotUnreadSnapshot: Equatable, Sendable {
        let botID: UUID
        let botName: String
        let unreadCount: Int
        /// True when the bot's direct chat is currently selected, uncovered, and visible in a foreground window.
        let isVisibleInActiveForegroundChat: Bool

        init(
            botID: UUID,
            botName: String,
            unreadCount: Int,
            isVisibleInActiveForegroundChat: Bool
        ) {
            self.botID = botID
            self.botName = botName
            self.unreadCount = unreadCount
            self.isVisibleInActiveForegroundChat = isVisibleInActiveForegroundChat
        }
    }

    struct BrowserBoxSnapshot: Equatable, Sendable {
        let botID: UUID?
        let botName: String?
        let serverID: String?
        let transport: String
        let control: Bool
        let isConnecting: Bool
        let isPaused: Bool
        let connectingSince: Date?
        let boxState: String?

        init(
            botID: UUID? = nil,
            botName: String? = nil,
            serverID: String? = nil,
            transport: String,
            control: Bool = false,
            isConnecting: Bool,
            isPaused: Bool = false,
            connectingSince: Date? = nil,
            boxState: String? = nil
        ) {
            self.botID = botID
            self.botName = botName
            self.serverID = serverID
            self.transport = transport
            self.control = control
            self.isConnecting = isConnecting
            self.isPaused = isPaused
            self.connectingSince = connectingSince
            self.boxState = boxState
        }
    }

    private struct TrackingKey: Hashable, Sendable {
        let kind: ContradictionKind
        let botID: UUID?
    }

    private struct ActiveCondition: Equatable, Sendable {
        let subKind: String
        var firstObservedAt: Date
        var lastSeenAt: Date
    }

    let cooldownSeconds: TimeInterval
    let readyContradictionThreshold: TimeInterval
    let workingContradictionThreshold: TimeInterval
    let unreadContradictionThreshold: TimeInterval
    let browserBoxConnectingThreshold: TimeInterval

    private var activeConditions: [TrackingKey: ActiveCondition] = [:]
    private var lastEmittedAt: [TrackingKey: Date] = [:]

    init(
        cooldownSeconds: TimeInterval = UIStateConsistencyAuditor.defaultCooldownSeconds,
        readyContradictionThreshold: TimeInterval = UIStateConsistencyAuditor.defaultReadyContradictionThreshold,
        workingContradictionThreshold: TimeInterval = UIStateConsistencyAuditor.defaultWorkingContradictionThreshold,
        unreadContradictionThreshold: TimeInterval = UIStateConsistencyAuditor.defaultUnreadContradictionThreshold,
        browserBoxConnectingThreshold: TimeInterval = UIStateConsistencyAuditor.defaultBrowserBoxConnectingThreshold
    ) {
        self.cooldownSeconds = max(0, cooldownSeconds)
        self.readyContradictionThreshold = max(0, readyContradictionThreshold)
        self.workingContradictionThreshold = max(0, workingContradictionThreshold)
        self.unreadContradictionThreshold = max(0, unreadContradictionThreshold)
        self.browserBoxConnectingThreshold = max(0, browserBoxConnectingThreshold)
    }

    mutating func reset() {
        activeConditions.removeAll()
        lastEmittedAt.removeAll()
    }

    // MARK: - Standing Audit

    /// Evaluates one bot's UI standing against the server snapshot.
    /// - `ready` while server reports an active turn (>15s) or undelivered queued user message (>15s) -> `standing_contradiction`.
    /// - `working` for >30s while server reports no active turn, no pending message, and not starting/blocked -> `standing_contradiction`.
    ///   (Measures contradiction persistence rather than total turn age so normal turn completions never false-positive.)
    mutating func evaluateStanding(_ snapshot: BotStandingSnapshot, now: Date) -> Finding? {
        let key = TrackingKey(kind: .standingContradiction, botID: snapshot.botID)
        let hasPendingOrUndelivered = snapshot.serverHasPendingMessage || snapshot.oldestUndeliveredMessageAt != nil

        if snapshot.uiStanding == .ready && (snapshot.serverHasActiveTurn || hasPendingOrUndelivered) {
            let observedStart = recordObservation(key: key, subKind: "ready_vs_server_work", now: now)
            let observedElapsed = max(0, now.timeIntervalSince(observedStart))
            let undeliveredAge = snapshot.oldestUndeliveredMessageAt.map { max(0, now.timeIntervalSince($0)) }
            let elapsed = max(observedElapsed, undeliveredAge ?? 0)
            guard elapsed > readyContradictionThreshold else { return nil }
            guard shouldEmit(key: key, now: now) else { return nil }

            let reason: String
            if snapshot.serverHasActiveTurn, let undeliveredAge, undeliveredAge > readyContradictionThreshold {
                reason = "ready_while_server_active_and_undelivered"
            } else if snapshot.serverHasActiveTurn && (observedElapsed > readyContradictionThreshold || !hasPendingOrUndelivered) {
                reason = "ready_while_server_active_turn"
            } else {
                reason = "ready_while_undelivered_message"
            }

            var details: [String: String] = [
                "ui_standing": snapshot.uiStanding.rawValue,
                "server_active_turn": snapshot.serverHasActiveTurn ? "true" : "false",
                "server_pending_message": hasPendingOrUndelivered ? "true" : "false"
            ]
            if let undeliveredAge {
                details["undelivered_age_s"] = Self.formatSeconds(undeliveredAge)
            }
            if let agentState = snapshot.serverAgentState, !agentState.isEmpty {
                details["server_agent_state"] = agentState
            }
            if let taskState = snapshot.serverTaskState, !taskState.isEmpty {
                details["server_task_state"] = taskState
            }
            return Finding(
                kind: .standingContradiction,
                botID: snapshot.botID,
                botName: snapshot.botName,
                reason: reason,
                elapsedSeconds: elapsed,
                details: details
            )
        }

        if snapshot.uiStanding == .working
            && !snapshot.serverHasActiveTurn
            && !hasPendingOrUndelivered
            && !snapshot.serverIsStartingOrBlocked {
            let observedStart = recordObservation(key: key, subKind: "working_vs_server_idle", now: now)
            let effectiveStart: Date
            if let uiWorkingSince = snapshot.uiWorkingSince, uiWorkingSince > observedStart {
                effectiveStart = uiWorkingSince
            } else {
                effectiveStart = observedStart
            }
            let elapsed = max(0, now.timeIntervalSince(effectiveStart))
            guard elapsed > workingContradictionThreshold else { return nil }
            guard shouldEmit(key: key, now: now) else { return nil }

            var details: [String: String] = [
                "ui_standing": snapshot.uiStanding.rawValue,
                "server_active_turn": "false",
                "server_pending_message": "false"
            ]
            if let uiWorkingSince = snapshot.uiWorkingSince {
                details["ui_working_for_s"] = Self.formatSeconds(max(0, now.timeIntervalSince(uiWorkingSince)))
            }
            if let agentState = snapshot.serverAgentState, !agentState.isEmpty {
                details["server_agent_state"] = agentState
            }
            return Finding(
                kind: .standingContradiction,
                botID: snapshot.botID,
                botName: snapshot.botName,
                reason: "working_while_server_idle",
                elapsedSeconds: elapsed,
                details: details
            )
        }

        clearRecovery(key: key)
        return nil
    }

    mutating func evaluateStandings(_ snapshots: [BotStandingSnapshot], now: Date) -> [Finding] {
        snapshots.compactMap { evaluateStanding($0, now: now) }
    }

    // MARK: - Unread Audit

    /// Detects a sidebar/bot unread badge (`unreadCount > 0`) persisting while the bot is currently
    /// selected and visible in the active foreground chat for >5s.
    mutating func evaluateUnread(_ snapshot: BotUnreadSnapshot, now: Date) -> Finding? {
        let key = TrackingKey(kind: .unreadContradiction, botID: snapshot.botID)
        guard snapshot.unreadCount > 0 && snapshot.isVisibleInActiveForegroundChat else {
            clearRecovery(key: key)
            return nil
        }

        let observedStart = recordObservation(key: key, subKind: "unread_visible_chat", now: now)
        let elapsed = max(0, now.timeIntervalSince(observedStart))
        guard elapsed > unreadContradictionThreshold else { return nil }
        guard shouldEmit(key: key, now: now) else { return nil }

        return Finding(
            kind: .unreadContradiction,
            botID: snapshot.botID,
            botName: snapshot.botName,
            reason: "unread_badge_while_active_foreground_chat",
            elapsedSeconds: elapsed,
            details: [
                "unread_count": String(snapshot.unreadCount),
                "active_foreground_chat": "true"
            ]
        )
    }

    mutating func evaluateUnreads(_ snapshots: [BotUnreadSnapshot], now: Date) -> [Finding] {
        snapshots.compactMap { evaluateUnread($0, now: now) }
    }

    // MARK: - Browser Box Connecting Hang Audit

    /// Detects a Browser Box viewer remaining in Connecting / waiting-for-first-frame state for >5s.
    mutating func evaluateBrowserBox(_ snapshot: BrowserBoxSnapshot, now: Date) -> Finding? {
        let key = TrackingKey(kind: .browserBoxConnectingHang, botID: snapshot.botID)
        guard snapshot.isConnecting && !snapshot.isPaused else {
            clearRecovery(key: key)
            return nil
        }

        let observedStart = recordObservation(key: key, subKind: "connecting_hang", now: now)
        let effectiveStart: Date
        if let connectingSince = snapshot.connectingSince {
            effectiveStart = min(observedStart, connectingSince)
        } else {
            effectiveStart = observedStart
        }
        let elapsed = max(0, now.timeIntervalSince(effectiveStart))
        guard elapsed > browserBoxConnectingThreshold else { return nil }
        guard shouldEmit(key: key, now: now) else { return nil }

        var details: [String: String] = [
            "transport": snapshot.transport,
            "control": snapshot.control ? "true" : "false"
        ]
        if let serverID = snapshot.serverID, !serverID.isEmpty {
            details["server_id"] = serverID
        }
        if let boxState = snapshot.boxState, !boxState.isEmpty {
            details["box_state"] = boxState
        }

        return Finding(
            kind: .browserBoxConnectingHang,
            botID: snapshot.botID,
            botName: snapshot.botName,
            reason: "connecting_waiting_for_first_frame",
            elapsedSeconds: elapsed,
            details: details
        )
    }

    // MARK: - Bounded Deduplication & Recovery

    private mutating func recordObservation(key: TrackingKey, subKind: String, now: Date) -> Date {
        if var existing = activeConditions[key] {
            if existing.subKind == subKind {
                if now < existing.firstObservedAt {
                    existing.firstObservedAt = now
                }
                existing.lastSeenAt = now
                activeConditions[key] = existing
                return existing.firstObservedAt
            }
            activeConditions[key] = ActiveCondition(subKind: subKind, firstObservedAt: now, lastSeenAt: now)
            return now
        }
        pruneIfNeeded()
        activeConditions[key] = ActiveCondition(subKind: subKind, firstObservedAt: now, lastSeenAt: now)
        return now
    }

    private mutating func shouldEmit(key: TrackingKey, now: Date) -> Bool {
        if let previous = lastEmittedAt[key], now.timeIntervalSince(previous) < cooldownSeconds {
            return false
        }
        pruneIfNeeded()
        lastEmittedAt[key] = now
        return true
    }

    private mutating func clearRecovery(key: TrackingKey) {
        activeConditions.removeValue(forKey: key)
        lastEmittedAt.removeValue(forKey: key)
    }

    private mutating func pruneIfNeeded() {
        if activeConditions.count >= Self.maxTrackedKeys,
           let oldestKey = activeConditions.min(by: { $0.value.lastSeenAt < $1.value.lastSeenAt })?.key {
            activeConditions.removeValue(forKey: oldestKey)
        }
        if lastEmittedAt.count >= Self.maxTrackedKeys,
           let oldestKey = lastEmittedAt.min(by: { $0.value < $1.value })?.key {
            lastEmittedAt.removeValue(forKey: oldestKey)
        }
    }

    private static func formatSeconds(_ value: TimeInterval) -> String {
        String(format: "%.1f", max(0, value))
    }
}
