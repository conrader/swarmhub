import AppKit
import Foundation

/// Always-on, bounded UI click & silent interface error logger writing JSON lines to
/// `~/Library/Logs/SwarmHub/ui-diagnostics.log` (rotated at 2 MiB active + 2 MiB `.1` = 4 MiB max).
/// Called only on discrete mouse clicks, UI action dispatchers, swallowed events, warm-pool anomalies,
/// and interface errors — never on hot scroll, pointer-move, or SwiftUI body evaluation loops.
@MainActor final class UIClickDiagnostics {
    static let defaultMaxFileBytes = 2 * 1024 * 1024 // 2 MiB active + <=2 MiB backup (.1) <= 4 MiB total
    static let defaultDeadClickDelayMs = 350

    static let shared = UIClickDiagnostics(
        fileURL: TestRunGuard.isTestRun ? nil : defaultLogURL(),
        maxFileBytes: defaultMaxFileBytes
    )

    static func defaultLogURL(homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser) -> URL {
        homeDirectory
            .appendingPathComponent("Library", isDirectory: true)
            .appendingPathComponent("Logs", isDirectory: true)
            .appendingPathComponent("SwarmHub", isDirectory: true)
            .appendingPathComponent("ui-diagnostics.log", isDirectory: false)
    }

    struct Entry: Codable, Equatable, Sendable {
        let timestamp: String
        let kind: String
        let fields: [String: String]
    }

    struct AccessibilityTarget: Equatable, Sendable {
        let role: String
        let subrole: String?
        let label: String?
        let identifier: String?
        let enabled: Bool?
        let isInteractive: Bool
    }

    struct WarmPoolSnapshot: Equatable, Sendable {
        let activeChatBotID: UUID?
        let activeInspectorBotID: UUID?
        let visibleChatSlotCount: Int
        let visibleInspectorSlotCount: Int
        let hitSlotBotID: UUID?
        let hitSlotKind: String?
        let hitSlotFrozen: Bool
        let hitSlotHidden: Bool
        let hitSlotMismatch: Bool
    }

    /// What became of one left click, for the opt-in `UIInteractionLog`. It decides which of these words it writes.
    struct ClickOutcome {
        let date: Date
        let topLeft: CGPoint
        let windowSize: CGSize
        let pane: UIInteraction.Pane
        let identifier: String?
        let probe: String?
        let role: String?
        let isInteractive: Bool
        let isText: Bool
        let windowWasKey: Bool
        let dragged: Bool
        let swallowed: Bool
        let changedSomething: Bool
    }

    /// Set only while the interaction log is on. The pane is asked for at the press: the click may change the view.
    struct InteractionHooks {
        let pane: @MainActor (NSWindow, CGPoint, [String: CGRect]) -> UIInteraction.Pane
        let finished: @MainActor (ClickOutcome) -> Void
    }

    var interactionHooks: InteractionHooks?

    private struct WeakWarmPool {
        weak var controller: WarmBotPoolController?
    }

    private struct WindowStateSnapshot {
        let firstResponderID: ObjectIdentifier?
        let attachedSheetID: ObjectIdentifier?
        let childWindowCount: Int
        let visibleWindowCount: Int
        let keyWindowID: ObjectIdentifier?
        let activeBotID: UUID?
        let activeGroupID: UUID?
        let place: WorkspacePlace?
        let infoTab: AgentInfoTab?
        let showInfoChoice: Bool?
        let showOnlyAttention: Bool?
        let sidebarHidden: Bool?
        let compactPane: AppStore.CompactPane?
    }

    @MainActor private final class PendingClick {
        let id: UInt64
        let createdAt: Date
        let location: NSPoint
        let topLeft: CGPoint
        weak var window: NSWindow?
        let windowSize: CGSize
        let windowTitle: String
        let clickCount: Int
        let modifiers: String
        let isKey: Bool
        let isMain: Bool
        let attachedSheet: Bool
        let modalWindow: Bool
        let firstResponder: String
        let hitChain: [String]
        let axTarget: AccessibilityTarget?
        let probe: String?
        let isInteractive: Bool
        let activeBotID: UUID?
        let activeBotName: String?
        let warmPool: WarmPoolSnapshot?
        let seqBefore: UInt64
        let baseline: WindowStateSnapshot
        var interactionPane: UIInteraction.Pane?
        var dragged = false
        var mouseUpReceived = false
        var swallowedBy: String?
        var evaluated = false

        init(
            id: UInt64,
            createdAt: Date,
            location: NSPoint,
            topLeft: CGPoint,
            window: NSWindow,
            clickCount: Int,
            modifiers: String,
            firstResponder: String,
            hitChain: [String],
            axTarget: AccessibilityTarget?,
            probe: String?,
            isInteractive: Bool,
            activeBotID: UUID?,
            activeBotName: String?,
            warmPool: WarmPoolSnapshot?,
            seqBefore: UInt64,
            baseline: WindowStateSnapshot
        ) {
            self.id = id
            self.createdAt = createdAt
            self.location = location
            self.topLeft = topLeft
            self.window = window
            self.windowSize = window.frame.size
            self.windowTitle = UIClickDiagnostics.sanitizeShort(window.title, limit: 48)
            self.clickCount = clickCount
            self.modifiers = modifiers
            self.isKey = window.isKeyWindow
            self.isMain = window.isMainWindow
            self.attachedSheet = window.attachedSheet != nil
            self.modalWindow = NSApp?.modalWindow != nil
            self.firstResponder = firstResponder
            self.hitChain = hitChain
            self.axTarget = axTarget
            self.probe = probe
            self.isInteractive = isInteractive
            self.activeBotID = activeBotID
            self.activeBotName = activeBotName
            self.warmPool = warmPool
            self.seqBefore = seqBefore
            self.baseline = baseline
        }
    }

    /// Probes that represent clickable buttons/controls (as opposed to passive drag strips or layout containers).
    static let interactiveButtonProbes: Set<String> = [
        "show_details", "chat_details", "close_details", "details_close",
        "details_tabs", "chat_mission", "chat_edit_bot", "hide_sidebar", "show_sidebar",
        "new_bot", "meeting_recorder", "search",
        "composer_send", "composer_attach", "composer_manage", "composer_steer"
    ]

    /// Accessibility roles representing interactive controls that should respond to clicks.
    static let interactiveAXRoles: Set<String> = [
        "AXButton", "AXPopUpButton", "AXCheckBox", "AXRadioButton",
        "AXMenuButton", "AXTab", "AXLink", "AXDisclosureTriangle",
        "AXSegmentedControl", "AXMenuItem", "AXSwitch"
    ]

    /// Accessibility roles that accept keyboard focus / text entry (excluded from transcript responder hijacking).
    static let textInputAXRoles: Set<String> = [
        "AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"
    ]

    let fileURL: URL?
    let maxFileBytes: Int
    let deadClickDelayMs: Int
    private let writerQueue = DispatchQueue(label: "swarmhub.ui-click-diagnostics", qos: .utility)
    private(set) var actionSequence: UInt64 = 0
    private var clickSequence: UInt64 = 0
    private var auditMonitor: Any?
    private var notificationTokens: [NSObjectProtocol] = []
    private var pendingClicks: [UInt64: PendingClick] = [:]
    private var latestUnpairedClickID: UInt64?
    private static let maxPendingClicks = 64
    private var recentEntries: [Entry] = []
    private static let recentLimit = 128

    private weak var attachedStore: AppStore?
    private var warmPools: [WeakWarmPool] = []
    var consistencyAuditor = UIStateConsistencyAuditor()

    /// Test hook: when true, dead-click evaluation ignores live `NSEvent.pressedMouseButtons`.
    var ignorePressedMouseButtonsForTesting = false
    /// Test hook: when true, dead-click evaluation ignores process-wide `NSApp` window count / key window churn
    /// caused by unrelated parallel tests running in the same test host process.
    var ignoreGlobalAppWindowsForTesting = false

    init(
        fileURL: URL?,
        maxFileBytes: Int = UIClickDiagnostics.defaultMaxFileBytes,
        deadClickDelayMs: Int = UIClickDiagnostics.defaultDeadClickDelayMs
    ) {
        self.fileURL = fileURL
        self.maxFileBytes = max(1024, maxFileBytes)
        self.deadClickDelayMs = max(10, deadClickDelayMs)
    }

    var recent: [Entry] { recentEntries }

    var resolvedLogURL: URL {
        fileURL ?? Self.defaultLogURL()
    }

    func clearRecentForTesting() {
        recentEntries.removeAll()
        pendingClicks.removeAll()
        latestUnpairedClickID = nil
        consistencyAuditor.reset()
    }

    func attach(store: AppStore) {
        attachedStore = store
    }

    func register(warmPool: WarmBotPoolController) {
        warmPools.removeAll { $0.controller == nil || $0.controller === warmPool }
        warmPools.append(WeakWarmPool(controller: warmPool))
    }

    func unregister(warmPool: WarmBotPoolController) {
        warmPools.removeAll { $0.controller == nil || $0.controller === warmPool }
    }

    // MARK: - Session & Finder Access

    func recordSessionStart(buildInfo: AppBuildInfo = .current()) {
        var fields: [String: String] = [
            "app_version": Self.sanitizeShort(buildInfo.version, limit: 32),
            "macos_version": Self.sanitizeShort(ProcessInfo.processInfo.operatingSystemVersionString, limit: 64),
            "log_path": resolvedLogURL.path,
            "pid": String(ProcessInfo.processInfo.processIdentifier)
        ]
        var buildParts: [String] = []
        if let build = buildInfo.build, !build.isEmpty { buildParts.append(build) }
        if let sha = buildInfo.shortSHA, !sha.isEmpty {
            buildParts.append(sha + (buildInfo.dirty ? "-dirty" : ""))
        }
        if !buildParts.isEmpty {
            fields["build"] = buildParts.joined(separator: ":")
        }
        append(kind: "session_start", fields: fields)
    }

    @discardableResult
    func ensureLogFileExists() -> URL {
        let url = resolvedLogURL
        let fm = FileManager.default
        let dir = url.deletingLastPathComponent()
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
        if !fm.fileExists(atPath: url.path) {
            fm.createFile(atPath: url.path, contents: nil)
        }
        return url
    }

    func revealLogInFinder() {
        flush()
        let url = ensureLogFileExists()
        ExternalLink.revealInFinder(url)
    }

    // MARK: - Discrete Event Recording

    func recordUIAction(
        action: String,
        source: String,
        botID: UUID? = nil,
        botName: String? = nil,
        target: String? = nil,
        details: [String: String] = [:]
    ) {
        actionSequence &+= 1
        var fields = Self.sanitizeDetails(details)
        fields["action"] = Self.sanitizeShort(action, limit: 64)
        fields["source"] = Self.sanitizeShort(source, limit: 64)
        fields["seq"] = String(actionSequence)
        if let botID { fields["bot_id"] = botID.uuidString }
        if let botName, !botName.isEmpty { fields["bot_name"] = Self.sanitizeShort(botName, limit: 48) }
        if let target, !target.isEmpty { fields["target"] = Self.sanitizeShort(target, limit: 64) }
        append(kind: "ui_action", fields: fields)
    }

    func recordActionDropped(
        action: String,
        source: String,
        reason: String,
        botID: UUID? = nil,
        botName: String? = nil,
        details: [String: String] = [:]
    ) {
        var fields = Self.sanitizeDetails(details)
        fields["action"] = Self.sanitizeShort(action, limit: 64)
        fields["source"] = Self.sanitizeShort(source, limit: 64)
        fields["reason"] = Self.sanitizeShort(reason, limit: 96)
        if let botID { fields["bot_id"] = botID.uuidString }
        if let botName, !botName.isEmpty { fields["bot_name"] = Self.sanitizeShort(botName, limit: 48) }
        append(kind: "action_dropped", fields: fields)
    }

    func recordUIError(
        domain: String,
        error: String,
        action: String? = nil,
        botID: UUID? = nil,
        botName: String? = nil,
        userVisible: Bool = false,
        details: [String: String] = [:]
    ) {
        var fields = Self.sanitizeDetails(details)
        fields["domain"] = Self.sanitizeShort(domain, limit: 48)
        fields["error"] = Self.sanitizeError(error)
        fields["user_visible"] = userVisible ? "true" : "false"
        if let action, !action.isEmpty { fields["action"] = Self.sanitizeShort(action, limit: 64) }
        if let botID { fields["bot_id"] = botID.uuidString }
        if let botName, !botName.isEmpty { fields["bot_name"] = Self.sanitizeShort(botName, limit: 48) }
        append(kind: "ui_error", fields: fields)
    }

    func recordChromeAction(
        action: String,
        source: String,
        botID: UUID? = nil,
        botName: String? = nil,
        beforeVisible: Bool? = nil,
        afterVisible: Bool? = nil,
        showInfo: Bool? = nil,
        compact: Bool? = nil,
        compactPane: String? = nil,
        windowWidth: CGFloat? = nil,
        inspectorWidth: CGFloat? = nil,
        inspectorCollapsed: Bool? = nil,
        staleEnvMismatch: Bool = false,
        note: String? = nil
    ) {
        actionSequence &+= 1
        var fields: [String: String] = [
            "action": Self.sanitizeShort(action, limit: 64),
            "source": Self.sanitizeShort(source, limit: 64),
            "seq": String(actionSequence)
        ]
        if let botID { fields["bot_id"] = botID.uuidString }
        if let botName, !botName.isEmpty { fields["bot_name"] = Self.sanitizeShort(botName, limit: 48) }
        if let beforeVisible { fields["before_visible"] = beforeVisible ? "true" : "false" }
        if let afterVisible { fields["after_visible"] = afterVisible ? "true" : "false" }
        if let beforeVisible, let afterVisible, beforeVisible == afterVisible {
            fields["no_op"] = "true"
        }
        if let showInfo { fields["show_info"] = showInfo ? "true" : "false" }
        if let compact { fields["compact"] = compact ? "true" : "false" }
        if let compactPane { fields["compact_pane"] = compactPane }
        if let windowWidth { fields["window_width"] = Self.fmt(windowWidth) }
        if let inspectorWidth { fields["inspector_width"] = Self.fmt(inspectorWidth) }
        if let inspectorCollapsed { fields["inspector_collapsed"] = inspectorCollapsed ? "true" : "false" }
        if staleEnvMismatch { fields["stale_env_mismatch"] = "true" }
        if let note, !note.isEmpty { fields["note"] = Self.sanitizeShort(note, limit: 96) }
        append(kind: "chrome_action", fields: fields)
    }

    func recordSwallowedClick(
        monitor: String,
        eventType: String,
        location: NSPoint,
        hitView: NSView?,
        modifiers: NSEvent.ModifierFlags,
        reason: String
    ) {
        if let clickID = latestUnpairedClickID,
           let pending = pendingClicks[clickID],
           !pending.evaluated {
            pending.swallowedBy = "\(monitor):\(reason)"
        }
        var fields: [String: String] = [
            "monitor": Self.sanitizeShort(monitor, limit: 48),
            "event": Self.sanitizeShort(eventType, limit: 48),
            "x": Self.fmt(location.x),
            "y": Self.fmt(location.y),
            "reason": Self.sanitizeShort(reason, limit: 64)
        ]
        if let hitView {
            fields["hit_class"] = NSStringFromClass(type(of: hitView))
        }
        let mods = Self.describeModifiers(modifiers)
        if !mods.isEmpty { fields["modifiers"] = mods }
        append(kind: "swallowed_click", fields: fields)
    }

    func recordDragStripClick(
        decision: String,
        location: NSPoint,
        yFromTop: CGFloat,
        systemZone: CGFloat,
        clickCount: Int,
        overlappedProbe: String? = nil,
        overlappedControl: String? = nil
    ) {
        var fields: [String: String] = [
            "decision": Self.sanitizeShort(decision, limit: 48),
            "x": Self.fmt(location.x),
            "y": Self.fmt(location.y),
            "y_from_top": Self.fmt(yFromTop),
            "system_zone": Self.fmt(systemZone),
            "click_count": String(clickCount)
        ]
        if let overlappedProbe { fields["overlapped_probe"] = overlappedProbe }
        if let overlappedControl { fields["overlapped_control"] = overlappedControl }
        append(kind: "drag_strip_click", fields: fields)
    }

    func recordWarmPoolAnomaly(_ anomaly: String, details: [String: String] = [:]) {
        var fields = Self.sanitizeDetails(details)
        fields["anomaly"] = Self.sanitizeShort(anomaly, limit: 64)
        append(kind: "warm_pool_anomaly", fields: fields)
    }

    func recordStateContradiction(_ finding: UIStateConsistencyAuditor.Finding) {
        var fields = Self.sanitizeDetails(finding.details)
        fields["reason"] = Self.sanitizeShort(finding.reason, limit: 96)
        fields["elapsed_s"] = String(format: "%.1f", max(0, finding.elapsedSeconds))
        if let botID = finding.botID { fields["bot_id"] = botID.uuidString }
        if let botName = finding.botName, !botName.isEmpty {
            fields["bot_name"] = Self.sanitizeShort(botName, limit: 48)
        }
        append(kind: finding.kind.rawValue, fields: fields)
    }

    @discardableResult
    func auditBotStanding(
        _ snapshot: UIStateConsistencyAuditor.BotStandingSnapshot,
        now: Date = Date()
    ) -> UIStateConsistencyAuditor.Finding? {
        guard let finding = consistencyAuditor.evaluateStanding(snapshot, now: now) else { return nil }
        recordStateContradiction(finding)
        return finding
    }

    @discardableResult
    func auditBotStandings(
        _ snapshots: [UIStateConsistencyAuditor.BotStandingSnapshot],
        now: Date = Date()
    ) -> [UIStateConsistencyAuditor.Finding] {
        let findings = consistencyAuditor.evaluateStandings(snapshots, now: now)
        for finding in findings {
            recordStateContradiction(finding)
        }
        return findings
    }

    @discardableResult
    func auditBotUnread(
        _ snapshot: UIStateConsistencyAuditor.BotUnreadSnapshot,
        now: Date = Date()
    ) -> UIStateConsistencyAuditor.Finding? {
        guard let finding = consistencyAuditor.evaluateUnread(snapshot, now: now) else { return nil }
        recordStateContradiction(finding)
        return finding
    }

    @discardableResult
    func auditBotUnreads(
        _ snapshots: [UIStateConsistencyAuditor.BotUnreadSnapshot],
        now: Date = Date()
    ) -> [UIStateConsistencyAuditor.Finding] {
        let findings = consistencyAuditor.evaluateUnreads(snapshots, now: now)
        for finding in findings {
            recordStateContradiction(finding)
        }
        return findings
    }

    @discardableResult
    func auditBrowserBox(
        _ snapshot: UIStateConsistencyAuditor.BrowserBoxSnapshot,
        now: Date = Date()
    ) -> UIStateConsistencyAuditor.Finding? {
        guard let finding = consistencyAuditor.evaluateBrowserBox(snapshot, now: now) else { return nil }
        recordStateContradiction(finding)
        return finding
    }

    func recordDeadClick(
        probe: String?,
        location: NSPoint,
        topLeftPoint: CGPoint,
        window: NSWindow,
        hitChain: [String],
        axTarget: AccessibilityTarget? = nil,
        mouseUpReceived: Bool? = nil,
        swallowedBy: String? = nil,
        activeBotID: UUID? = nil,
        activeBotName: String? = nil,
        warmPool: WarmPoolSnapshot? = nil,
        firstResponder: String? = nil
    ) {
        var fields: [String: String] = [
            "x": Self.fmt(location.x),
            "y": Self.fmt(location.y),
            "top_x": Self.fmt(topLeftPoint.x),
            "top_y": Self.fmt(topLeftPoint.y),
            "window_width": Self.fmt(window.frame.width),
            "window_height": Self.fmt(window.frame.height),
            "window_size": "\(Self.fmt(window.frame.width))x\(Self.fmt(window.frame.height))",
            "is_key": window.isKeyWindow ? "true" : "false",
            "is_main": window.isMainWindow ? "true" : "false",
            "attached_sheet": window.attachedSheet != nil ? "true" : "false",
            "hit_chain": hitChain.prefix(8).joined(separator: " -> ")
        ]
        let title = Self.sanitizeShort(window.title, limit: 48)
        if !title.isEmpty { fields["window_title"] = title }
        if let probe, !probe.isEmpty { fields["probe"] = probe }
        if let axTarget {
            fields["ax_role"] = axTarget.role
            if let subrole = axTarget.subrole, !subrole.isEmpty { fields["ax_subrole"] = subrole }
            if let label = axTarget.label, !label.isEmpty { fields["ax_label"] = label }
            if let identifier = axTarget.identifier, !identifier.isEmpty { fields["ax_identifier"] = identifier }
            if let enabled = axTarget.enabled { fields["ax_enabled"] = enabled ? "true" : "false" }
        }
        if let mouseUpReceived { fields["mouse_up_received"] = mouseUpReceived ? "true" : "false" }
        if let swallowedBy, !swallowedBy.isEmpty { fields["swallowed_by"] = swallowedBy }
        if let activeBotID { fields["active_bot"] = activeBotID.uuidString }
        if let activeBotName, !activeBotName.isEmpty { fields["active_bot_name"] = activeBotName }
        if let warmPool {
            if let hitSlotBotID = warmPool.hitSlotBotID { fields["hit_slot_bot"] = hitSlotBotID.uuidString }
            if let hitSlotKind = warmPool.hitSlotKind { fields["hit_slot_kind"] = hitSlotKind }
            fields["visible_slots"] = "chat:\(warmPool.visibleChatSlotCount),inspector:\(warmPool.visibleInspectorSlotCount)"
            if let chatID = warmPool.activeChatBotID { fields["active_chat_slot"] = chatID.uuidString }
            if let inspID = warmPool.activeInspectorBotID { fields["active_inspector_slot"] = inspID.uuidString }
            if warmPool.hitSlotFrozen { fields["hit_slot_frozen"] = "true" }
            if warmPool.hitSlotHidden { fields["hit_slot_hidden"] = "true" }
            if warmPool.hitSlotMismatch { fields["hit_slot_mismatch"] = "true" }
        }
        if let firstResponder, !firstResponder.isEmpty { fields["first_responder"] = firstResponder }
        append(kind: "dead_click", fields: fields)
    }

    // MARK: - Window-Wide Click Audit

    /// Compatibility alias for `installClickAudit()`.
    func installHeaderClickAudit() {
        installClickAudit()
    }

    /// Compatibility alias for `removeClickAudit()`.
    func removeHeaderClickAudit() {
        removeClickAudit()
    }

    /// Read-only, non-swallowing window-wide audit monitor for discrete clicks
    /// (`leftMouseDown`, `leftMouseUp`, `rightMouseDown`). Never monitors scroll or drag loops.
    func installClickAudit() {
        guard auditMonitor == nil else { return }
        auditMonitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .leftMouseUp, .rightMouseDown]) { [weak self] event in
            self?.auditMouseEvent(event)
            return event
        }
        let center = NotificationCenter.default
        let uiActivityNotifications: [Notification.Name] = [
            NSMenu.didBeginTrackingNotification,
            NSPopover.willShowNotification,
            NSWindow.willBeginSheetNotification,
            NSWindow.didBecomeKeyNotification
        ]
        notificationTokens = uiActivityNotifications.map { name in
            center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.noteExternalUIActivity()
                }
            }
        }
    }

    func removeClickAudit() {
        if let auditMonitor {
            NSEvent.removeMonitor(auditMonitor)
            self.auditMonitor = nil
        }
        let center = NotificationCenter.default
        for token in notificationTokens {
            center.removeObserver(token)
        }
        notificationTokens.removeAll()
        pendingClicks.removeAll()
        latestUnpairedClickID = nil
    }

    /// Notes that AppKit opened a native menu, popover, sheet, or key window so the
    /// triggering click is never misclassified as a dead click.
    func noteExternalUIActivity() {
        actionSequence &+= 1
    }

    func auditHeaderMouseDown(_ event: NSEvent) {
        auditMouseEvent(event)
    }

    func auditMouseEvent(_ event: NSEvent, in explicitWindow: NSWindow? = nil) {
        guard let window = explicitWindow ?? event.window else { return }
        switch event.type {
        case .leftMouseDown:
            handleLeftMouseDown(event, in: window)
        case .leftMouseUp:
            handleLeftMouseUp(event, in: window)
        case .rightMouseDown:
            handleRightMouseDown(event, in: window)
        default:
            break
        }
    }

    private func handleLeftMouseDown(_ event: NSEvent, in window: NSWindow) {
        let location = event.locationInWindow
        let yFromTop = window.frame.height - location.y
        let topLeft = CGPoint(x: location.x, y: yFromTop)
        let (hitView, hitChain) = Self.inspectHit(in: window, at: location)
        let axTarget = Self.accessibilityTarget(in: window, at: location)
        let frames = ChromeProbes.frames(in: window)
        let matchedProbe = Self.matchedProbe(at: topLeft, in: frames)
        let isControlHit = Self.isInteractiveAppKitView(hitView)
        let isInteractiveProbe = matchedProbe.map { Self.interactiveButtonProbes.contains($0) } == true
        let isInteractive = isControlHit || (axTarget?.isInteractive == true) || isInteractiveProbe

        let activeBot = attachedStore?.workspaceSelection.untrackedSelectedBot
        let warmPoolSnap = warmPoolSnapshot(for: window, hitView: hitView, activeBotID: activeBot?.id)
        let firstResponderName = window.firstResponder.map { NSStringFromClass(type(of: $0)) } ?? "nil"
        let modifiers = Self.describeModifiers(event.modifierFlags)

        if let snap = warmPoolSnap {
            if snap.visibleChatSlotCount > 1 || snap.visibleInspectorSlotCount > 1 {
                recordWarmPoolAnomaly(
                    "multiple_visible_pool_slots_on_click",
                    details: [
                        "visible_chat_slots": String(snap.visibleChatSlotCount),
                        "visible_inspector_slots": String(snap.visibleInspectorSlotCount),
                        "active_chat_slot": snap.activeChatBotID?.uuidString ?? "none",
                        "active_inspector_slot": snap.activeInspectorBotID?.uuidString ?? "none"
                    ]
                )
            }
            if snap.hitSlotMismatch || snap.hitSlotFrozen || snap.hitSlotHidden {
                recordWarmPoolAnomaly(
                    "click_on_mismatched_or_inactive_slot",
                    details: [
                        "hit_slot_bot": snap.hitSlotBotID?.uuidString ?? "none",
                        "hit_slot_kind": snap.hitSlotKind ?? "unknown",
                        "hit_slot_frozen": snap.hitSlotFrozen ? "true" : "false",
                        "hit_slot_hidden": snap.hitSlotHidden ? "true" : "false",
                        "active_bot": activeBot?.id.uuidString ?? "none",
                        "active_chat_slot": snap.activeChatBotID?.uuidString ?? "none",
                        "active_inspector_slot": snap.activeInspectorBotID?.uuidString ?? "none"
                    ]
                )
            }
        }

        let baseline = captureStateSnapshot(in: window)
        clickSequence &+= 1
        let pending = PendingClick(
            id: clickSequence,
            createdAt: Date(),
            location: location,
            topLeft: topLeft,
            window: window,
            clickCount: event.clickCount,
            modifiers: modifiers,
            firstResponder: firstResponderName,
            hitChain: hitChain,
            axTarget: axTarget,
            probe: matchedProbe,
            isInteractive: isInteractive,
            activeBotID: activeBot?.id,
            activeBotName: activeBot.map { Self.sanitizeShort($0.name, limit: 48) },
            warmPool: warmPoolSnap,
            seqBefore: actionSequence,
            baseline: baseline
        )
        if isInteractive || (warmPoolSnap?.hitSlotMismatch == true) {
            recordClickSummary(eventType: "leftMouseDown", pending: pending)
        }

        // The interaction log also wants the clicks that hit nothing; this log never writes those.
        pending.interactionPane = interactionHooks?.pane(window, topLeft, frames)
        guard isInteractive || pending.interactionPane != nil else { return }

        while pendingClicks.count >= Self.maxPendingClicks, let oldestID = pendingClicks.keys.min() {
            pendingClicks.removeValue(forKey: oldestID)
        }
        pendingClicks[pending.id] = pending
        latestUnpairedClickID = pending.id

        let delayMs = deadClickDelayMs
        let clickID = pending.id
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(delayMs)) { [weak self] in
            self?.evaluatePendingClick(id: clickID)
        }
    }

    private func handleLeftMouseUp(_ event: NSEvent, in window: NSWindow) {
        guard let clickID = latestUnpairedClickID,
              let pending = pendingClicks[clickID],
              pending.window === window else { return }
        pending.mouseUpReceived = true
        pending.dragged = hypot(event.locationInWindow.x - pending.location.x, event.locationInWindow.y - pending.location.y) > 4
        latestUnpairedClickID = nil
    }

    private func handleRightMouseDown(_ event: NSEvent, in window: NSWindow) {
        let location = event.locationInWindow
        let yFromTop = window.frame.height - location.y
        let topLeft = CGPoint(x: location.x, y: yFromTop)
        let (hitView, hitChain) = Self.inspectHit(in: window, at: location)
        let axTarget = Self.accessibilityTarget(in: window, at: location)
        let matchedProbe = Self.matchedProbe(at: topLeft, in: ChromeProbes.frames(in: window))
        let isInteractive = Self.isInteractiveAppKitView(hitView)
            || (axTarget?.isInteractive == true)
            || (matchedProbe.map { Self.interactiveButtonProbes.contains($0) } == true)
        guard isInteractive else { return }

        let activeBot = attachedStore?.workspaceSelection.untrackedSelectedBot
        let warmPoolSnap = warmPoolSnapshot(for: window, hitView: hitView, activeBotID: activeBot?.id)
        let firstResponderName = window.firstResponder.map { NSStringFromClass(type(of: $0)) } ?? "nil"
        clickSequence &+= 1
        let summary = PendingClick(
            id: clickSequence,
            createdAt: Date(),
            location: location,
            topLeft: topLeft,
            window: window,
            clickCount: event.clickCount,
            modifiers: Self.describeModifiers(event.modifierFlags),
            firstResponder: firstResponderName,
            hitChain: hitChain,
            axTarget: axTarget,
            probe: matchedProbe,
            isInteractive: true,
            activeBotID: activeBot?.id,
            activeBotName: activeBot.map { Self.sanitizeShort($0.name, limit: 48) },
            warmPool: warmPoolSnap,
            seqBefore: actionSequence,
            baseline: captureStateSnapshot(in: window)
        )
        recordClickSummary(eventType: "rightMouseDown", pending: summary)
    }

    private func recordClickSummary(eventType: String, pending: PendingClick) {
        var fields: [String: String] = [
            "event": eventType,
            "x": Self.fmt(pending.location.x),
            "y": Self.fmt(pending.location.y),
            "top_x": Self.fmt(pending.topLeft.x),
            "top_y": Self.fmt(pending.topLeft.y),
            "click_count": String(pending.clickCount),
            "is_key": pending.isKey ? "true" : "false",
            "is_main": pending.isMain ? "true" : "false",
            "attached_sheet": pending.attachedSheet ? "true" : "false",
            "first_responder": pending.firstResponder,
            "hit_chain": pending.hitChain.prefix(8).joined(separator: " -> ")
        ]
        if !pending.windowTitle.isEmpty { fields["window_title"] = pending.windowTitle }
        if !pending.modifiers.isEmpty { fields["modifiers"] = pending.modifiers }
        if pending.modalWindow { fields["modal_window"] = "true" }
        if let probe = pending.probe { fields["probe"] = probe }
        if let ax = pending.axTarget {
            fields["ax_role"] = ax.role
            if let subrole = ax.subrole, !subrole.isEmpty { fields["ax_subrole"] = subrole }
            if let label = ax.label, !label.isEmpty { fields["ax_label"] = label }
            if let identifier = ax.identifier, !identifier.isEmpty { fields["ax_identifier"] = identifier }
            if let enabled = ax.enabled { fields["ax_enabled"] = enabled ? "true" : "false" }
        }
        if let botID = pending.activeBotID { fields["active_bot"] = botID.uuidString }
        if let botName = pending.activeBotName, !botName.isEmpty { fields["active_bot_name"] = botName }
        if let wp = pending.warmPool {
            if let hitBot = wp.hitSlotBotID { fields["hit_slot_bot"] = hitBot.uuidString }
            if let hitKind = wp.hitSlotKind { fields["hit_slot_kind"] = hitKind }
            fields["visible_slots"] = "chat:\(wp.visibleChatSlotCount),inspector:\(wp.visibleInspectorSlotCount)"
            if wp.hitSlotMismatch { fields["hit_slot_mismatch"] = "true" }
        }
        append(kind: "click", fields: fields)
    }

    private func evaluatePendingClick(id: UInt64) {
        if latestUnpairedClickID == id {
            latestUnpairedClickID = nil
        }
        guard let pending = pendingClicks.removeValue(forKey: id), !pending.evaluated else { return }
        pending.evaluated = true
        guard let window = pending.window else { return }
        // Ignore held drags where the primary mouse button is still down.
        if !ignorePressedMouseButtonsForTesting, (NSEvent.pressedMouseButtons & 1) != 0 {
            return
        }
        // Any explicit UI action, menu, popover, sheet, or key-window transition bumped actionSequence.
        // Also skip if observable AppKit/store state changed (responder, sheet, child window, selection, chrome).
        let changed = actionSequence != pending.seqBefore || hasStateChanged(since: pending.baseline, in: window)
        if let pane = pending.interactionPane {
            interactionHooks?.finished(ClickOutcome(
                date: pending.createdAt, topLeft: pending.topLeft, windowSize: pending.windowSize, pane: pane,
                identifier: pending.axTarget?.identifier, probe: pending.probe, role: pending.axTarget?.role,
                isInteractive: pending.isInteractive, isText: pending.axTarget.map { Self.textInputAXRoles.contains($0.role) } ?? false,
                windowWasKey: pending.isKey, dragged: pending.dragged, swallowed: pending.swallowedBy != nil, changedSomething: changed
            ))
        }
        guard !changed, pending.isInteractive else { return }
        recordDeadClick(
            probe: pending.probe,
            location: pending.location,
            topLeftPoint: pending.topLeft,
            window: window,
            hitChain: pending.hitChain,
            axTarget: pending.axTarget,
            mouseUpReceived: pending.mouseUpReceived,
            swallowedBy: pending.swallowedBy,
            activeBotID: pending.activeBotID,
            activeBotName: pending.activeBotName,
            warmPool: pending.warmPool,
            firstResponder: pending.firstResponder
        )
    }

    private func captureStateSnapshot(in window: NSWindow) -> WindowStateSnapshot {
        let sel = attachedStore?.workspaceSelection
        return WindowStateSnapshot(
            firstResponderID: window.firstResponder.map(ObjectIdentifier.init),
            attachedSheetID: window.attachedSheet.map(ObjectIdentifier.init),
            childWindowCount: window.childWindows?.count ?? 0,
            visibleWindowCount: NSApp?.windows.filter(\.isVisible).count ?? 0,
            keyWindowID: NSApp?.keyWindow.map(ObjectIdentifier.init),
            activeBotID: sel?.untrackedSelectedBot?.id,
            activeGroupID: sel?.untrackedSelectedGroup?.id,
            place: sel?.untrackedPlace,
            infoTab: sel?.untrackedInfoTab,
            showInfoChoice: attachedStore?.inspectorVisibilityChoice,
            showOnlyAttention: sel?.untrackedShowOnlyAttention,
            sidebarHidden: attachedStore?.sidebarHidden,
            compactPane: attachedStore?.compactPane
        )
    }

    private func hasStateChanged(since baseline: WindowStateSnapshot, in window: NSWindow) -> Bool {
        let now = captureStateSnapshot(in: window)
        let globalWindowChanged = !ignoreGlobalAppWindowsForTesting
            && (now.visibleWindowCount != baseline.visibleWindowCount
                || now.keyWindowID != baseline.keyWindowID)
        return now.firstResponderID != baseline.firstResponderID
            || now.attachedSheetID != baseline.attachedSheetID
            || now.childWindowCount != baseline.childWindowCount
            || globalWindowChanged
            || now.activeBotID != baseline.activeBotID
            || now.activeGroupID != baseline.activeGroupID
            || now.place != baseline.place
            || now.infoTab != baseline.infoTab
            || now.showInfoChoice != baseline.showInfoChoice
            || now.showOnlyAttention != baseline.showOnlyAttention
            || now.sidebarHidden != baseline.sidebarHidden
            || now.compactPane != baseline.compactPane
    }

    private func warmPoolSnapshot(for window: NSWindow, hitView: NSView?, activeBotID: UUID?) -> WarmPoolSnapshot? {
        warmPools.removeAll { $0.controller == nil }
        let pool = warmPools.compactMap(\.controller).first {
            $0.chatContainer.window === window || $0.inspectorContainer.window === window
        }
        let enclosingHost = Self.enclosingPoolableHost(of: hitView)
        guard pool != nil || enclosingHost != nil else { return nil }

        let activeChat = pool?.activeChatBotID
        let activeInspector = pool?.activeInspectorBotID
        let visibleChatCount = pool?.chatContainer.subviews.filter { !$0.isHidden }.count ?? 0
        let visibleInspectorCount = pool?.inspectorContainer.subviews.filter { !$0.isHidden }.count ?? 0
        let hitKind: String? = enclosingHost.map { $0.slotKind == .chat ? "chat" : "inspector" }
        let expectedForHit: UUID? = switch enclosingHost?.slotKind {
        case .chat?: activeChat ?? activeBotID
        case .inspector?: activeInspector ?? activeBotID
        case nil: nil
        }
        let mismatch: Bool = if let hostBot = enclosingHost?.slotBotID, let expected = expectedForHit {
            hostBot != expected
        } else {
            false
        }

        return WarmPoolSnapshot(
            activeChatBotID: activeChat,
            activeInspectorBotID: activeInspector,
            visibleChatSlotCount: visibleChatCount,
            visibleInspectorSlotCount: visibleInspectorCount,
            hitSlotBotID: enclosingHost?.slotBotID,
            hitSlotKind: hitKind,
            hitSlotFrozen: enclosingHost?.isSlotFrozen ?? false,
            hitSlotHidden: enclosingHost?.isHiddenOrHasHiddenAncestor ?? false,
            hitSlotMismatch: mismatch
        )
    }

    // MARK: - AppKit & Accessibility Inspection

    static func enclosingPoolableHost(of view: NSView?) -> PoolableHostingView? {
        var current = view
        while let node = current {
            if let host = node as? PoolableHostingView { return host }
            current = node.superview
        }
        return nil
    }

    static func isInteractiveAppKitView(_ view: NSView?) -> Bool {
        var current = view
        for _ in 0..<4 {
            guard let node = current else { break }
            if node is NSButton || node is NSPopUpButton || node is NSSegmentedControl
                || node is NSSlider || node is NSStepper || node is NSDatePicker {
                return true
            }
            if let field = node as? NSTextField, field.isEditable || field.isSelectable {
                return field.isEditable
            }
            current = node.superview
        }
        return false
    }

    static func isInteractiveAccessibilityTarget(in window: NSWindow, at locationInWindow: NSPoint) -> Bool {
        guard let target = accessibilityTarget(in: window, at: locationInWindow) else { return false }
        return target.isInteractive || textInputAXRoles.contains(target.role)
    }

    static func accessibilityTarget(in window: NSWindow, at locationInWindow: NSPoint) -> AccessibilityTarget? {
        let screenPoint = window.convertPoint(toScreen: locationInWindow)
        guard let leaf = window.accessibilityHitTest(screenPoint) else { return nil }

        // SwiftUI buttons frequently hit-test to a child AXStaticText/AXImage; walk up to 4 ancestors
        // to find the enclosing interactive accessibility element (AXButton, AXTab, AXLink, etc.).
        var candidate: Any = leaf
        var best: NSAccessibilityProtocol? = leaf as? NSAccessibilityProtocol
        for _ in 0..<5 {
            guard let proto = candidate as? NSAccessibilityProtocol else { break }
            let role = proto.accessibilityRole()?.rawValue ?? ""
            if interactiveAXRoles.contains(role) || textInputAXRoles.contains(role) {
                best = proto
                break
            }
            if best == nil, !role.isEmpty {
                best = proto
            }
            guard let parent = proto.accessibilityParent() else { break }
            if (parent as AnyObject) === window { break }
            candidate = parent
        }

        guard let element = best else { return nil }
        let role = element.accessibilityRole()?.rawValue ?? ""
        guard !role.isEmpty else { return nil }
        let subrole = element.accessibilitySubrole()?.rawValue
        let elementID = element.accessibilityIdentifier()
        let rawID = (elementID?.isEmpty == false ? elementID : nil)
            ?? (element as? NSCell)?.controlView?.accessibilityIdentifier()
        let identifier = rawID.flatMap { $0.isEmpty ? nil : sanitizeShort($0, limit: 64) }
        let isInteractive = interactiveAXRoles.contains(role)

        // Never log chat message prose or text field contents: only read short control labels on
        // interactive controls or elements with an explicit title/label (never AXValue).
        var label: String?
        if isInteractive {
            let title = element.accessibilityTitle()
            let desc = element.accessibilityLabel()
            let chosen = (title?.isEmpty == false ? title : nil) ?? (desc?.isEmpty == false ? desc : nil)
            if let chosen {
                label = sanitizeShort(chosen, limit: 48)
            }
        }
        let enabled = element.isAccessibilityEnabled()
        return AccessibilityTarget(
            role: role,
            subrole: subrole,
            label: label,
            identifier: identifier,
            enabled: enabled,
            isInteractive: isInteractive
        )
    }

    private static func inspectHit(in window: NSWindow, at locationInWindow: NSPoint) -> (NSView?, [String]) {
        guard let root = window.contentView?.superview ?? window.contentView,
              let hit = root.hitTest(locationInWindow) else { return (nil, []) }
        var chain: [String] = []
        var current: NSView? = hit
        while let view = current, chain.count < 8 {
            var token = NSStringFromClass(type(of: view))
            var flags: [String] = []
            if view.isHidden { flags.append("hidden") }
            if view.alphaValue <= 0.01 { flags.append("alpha=0") }
            if view.bounds.isEmpty { flags.append("zeroFrame") }
            if let host = view as? PoolableHostingView, host.isSlotFrozen {
                flags.append("frozen")
            }
            if !flags.isEmpty {
                token += "[\(flags.joined(separator: ","))]"
            }
            chain.append(token)
            if view === root { break }
            current = view.superview
        }
        return (hit, chain)
    }

    private static func matchedProbe(at topLeft: CGPoint, in frames: [String: CGRect]) -> String? {
        // Prefer specific interactive button probes over coarse container probes like `chat_header` or `sidebar_list`.
        if let buttonMatch = frames.keys
            .filter({ interactiveButtonProbes.contains($0) && frames[$0]?.contains(topLeft) == true })
            .sorted()
            .first {
            return buttonMatch
        }
        return frames.keys
            .filter { frames[$0]?.contains(topLeft) == true }
            .sorted { (frames[$0]?.area ?? .infinity) < (frames[$1]?.area ?? .infinity) }
            .first
    }

    // MARK: - Persistence & Rotation

    /// Synchronously drains pending background writes (for deterministic unit tests).
    func flush() {
        writerQueue.sync {}
    }

    private func append(kind: String, fields: [String: String]) {
        let entry = Entry(
            timestamp: ISO8601DateFormatter.uiDiagnostics.string(from: Date()),
            kind: kind,
            fields: fields
        )
        recentEntries.append(entry)
        if recentEntries.count > Self.recentLimit {
            recentEntries.removeFirst(recentEntries.count - Self.recentLimit)
        }
        guard let url = fileURL else { return }
        let limit = maxFileBytes
        guard let data = Self.encodeLine(entry) else { return }
        writerQueue.async {
            Self.writeLine(data, to: url, maxFileBytes: limit)
        }
    }

    private nonisolated static func encodeLine(_ entry: Entry) -> Data? {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        guard var data = try? encoder.encode(entry) else { return nil }
        data.append(0x0A)
        return data
    }

    private nonisolated static func writeLine(_ data: Data, to url: URL, maxFileBytes: Int) {
        let fm = FileManager.default
        let dir = url.deletingLastPathComponent()
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)

        if let attrs = try? fm.attributesOfItem(atPath: url.path),
           let size = attrs[.size] as? NSNumber,
           size.intValue + data.count > maxFileBytes {
            let rotated = url.deletingLastPathComponent().appendingPathComponent(url.lastPathComponent + ".1")
            try? fm.removeItem(at: rotated)
            try? fm.moveItem(at: url, to: rotated)
        }

        if !fm.fileExists(atPath: url.path) {
            fm.createFile(atPath: url.path, contents: nil)
        }
        guard let handle = try? FileHandle(forWritingTo: url) else { return }
        defer { try? handle.close() }
        _ = try? handle.seekToEnd()
        try? handle.write(contentsOf: data)
    }

    // MARK: - Sanitization Helpers

    static func sanitizeShort(_ raw: String, limit: Int) -> String {
        let singleLine = raw
            .replacingOccurrences(of: "\r\n", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
            .replacingOccurrences(of: "\r", with: " ")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let redacted = redactSecrets(in: singleLine)
        guard redacted.count > limit else { return redacted }
        return String(redacted.prefix(max(1, limit - 1))) + "…"
    }

    static func sanitizeError(_ raw: String) -> String {
        sanitizeShort(raw, limit: 240)
    }

    private static func sanitizeDetails(_ details: [String: String]) -> [String: String] {
        var cleaned: [String: String] = [:]
        cleaned.reserveCapacity(details.count)
        for (key, value) in details {
            cleaned[sanitizeShort(key, limit: 48)] = sanitizeShort(value, limit: 160)
        }
        return cleaned
    }

    private nonisolated static let secretRedactionRegexes: [NSRegularExpression] = [
        "Bearer\\s+[A-Za-z0-9._\\-+/=]{12,}",
        "gh[pousr]_[A-Za-z0-9]{20,}",
        "github_pat_[A-Za-z0-9_]{20,}",
        "sk-[A-Za-z0-9_\\-]{20,}",
        "xox[abprs]-[A-Za-z0-9\\-]{10,}",
        "AKIA[0-9A-Z]{16}"
    ].compactMap { try? NSRegularExpression(pattern: $0) }

    /// Strips obvious token/key patterns so diagnostic logs never persist credentials even if
    /// an error string unexpectedly embeds one.
    private static func redactSecrets(in text: String) -> String {
        guard !text.isEmpty else { return text }
        var output = text
        for regex in secretRedactionRegexes {
            let range = NSRange(output.startIndex..<output.endIndex, in: output)
            output = regex.stringByReplacingMatches(in: output, range: range, withTemplate: "[REDACTED]")
        }
        return output
    }

    private static func fmt(_ value: CGFloat) -> String {
        String(format: "%.1f", Double(value))
    }

    private static func describeModifiers(_ flags: NSEvent.ModifierFlags) -> String {
        var parts: [String] = []
        if flags.contains(.command) { parts.append("cmd") }
        if flags.contains(.shift) { parts.append("shift") }
        if flags.contains(.option) { parts.append("opt") }
        if flags.contains(.control) { parts.append("ctrl") }
        return parts.joined(separator: "+")
    }
}

private extension CGRect {
    var area: CGFloat { width * height }
}

private extension ISO8601DateFormatter {
    nonisolated(unsafe) static let uiDiagnostics: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()
}
