import AppKit
import Foundation

/// Lightweight, bounded UI click & chrome diagnostic logger writing JSON lines to
/// `~/Library/Logs/SwarmHub/ui-diagnostics.log` (capped/rotated at <= 1 MiB total).
/// Called only on discrete click / chrome-toggle / swallowed-event / warm-pool anomaly paths,
/// never on hot scroll or render loops.
@MainActor final class UIClickDiagnostics {
    static let defaultMaxFileBytes = 512 * 1024 // 512 KiB active + <=512 KiB backup (.1) <= 1 MiB total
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

    let fileURL: URL?
    let maxFileBytes: Int
    private let writerQueue = DispatchQueue(label: "swarmhub.ui-click-diagnostics", qos: .utility)
    private(set) var actionSequence: UInt64 = 0
    private var auditMonitor: Any?
    private var recentEntries: [Entry] = []
    private static let recentLimit = 64

    init(fileURL: URL?, maxFileBytes: Int = UIClickDiagnostics.defaultMaxFileBytes) {
        self.fileURL = fileURL
        self.maxFileBytes = max(1024, maxFileBytes)
    }

    var recent: [Entry] { recentEntries }

    func clearRecentForTesting() {
        recentEntries.removeAll()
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
            "action": action,
            "source": source,
            "seq": String(actionSequence)
        ]
        if let botID { fields["bot_id"] = botID.uuidString }
        if let botName, !botName.isEmpty { fields["bot_name"] = botName }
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
        if let note, !note.isEmpty { fields["note"] = note }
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
        var fields: [String: String] = [
            "monitor": monitor,
            "event": eventType,
            "x": Self.fmt(location.x),
            "y": Self.fmt(location.y),
            "reason": reason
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
            "decision": decision,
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
        var fields = details
        fields["anomaly"] = anomaly
        append(kind: "warm_pool_anomaly", fields: fields)
    }

    func recordDeadClick(
        probe: String,
        location: NSPoint,
        topLeftPoint: CGPoint,
        window: NSWindow,
        hitChain: [String]
    ) {
        let fields: [String: String] = [
            "probe": probe,
            "x": Self.fmt(location.x),
            "y": Self.fmt(location.y),
            "top_x": Self.fmt(topLeftPoint.x),
            "top_y": Self.fmt(topLeftPoint.y),
            "window_width": Self.fmt(window.frame.width),
            "window_height": Self.fmt(window.frame.height),
            "is_key": window.isKeyWindow ? "true" : "false",
            "is_main": window.isMainWindow ? "true" : "false",
            "hit_chain": hitChain.prefix(6).joined(separator: " -> ")
        ]
        append(kind: "dead_click", fields: fields)
    }

    /// Read-only, non-swallowing audit monitor for discrete left clicks inside the top chrome strip
    /// (`yFromTop <= 60`). If a click lands inside a registered chrome button probe (such as
    /// `show_details` or `close_details`) and `actionSequence` does not advance shortly after,
    /// logs a `dead_click` entry with the full AppKit hit-test chain.
    func installHeaderClickAudit() {
        guard auditMonitor == nil else { return }
        auditMonitor = NSEvent.addLocalMonitorForEvents(matching: .leftMouseDown) { [weak self] event in
            self?.auditHeaderMouseDown(event)
            return event
        }
    }

    func removeHeaderClickAudit() {
        if let auditMonitor {
            NSEvent.removeMonitor(auditMonitor)
            self.auditMonitor = nil
        }
    }

    func auditHeaderMouseDown(_ event: NSEvent) {
        guard event.type == .leftMouseDown,
              let window = event.window else { return }
        let yFromTop = window.frame.height - event.locationInWindow.y
        guard yFromTop >= 0, yFromTop <= 60 else { return }
        let topLeft = CGPoint(x: event.locationInWindow.x, y: yFromTop)
        let trackedProbes = ["show_details", "close_details", "hide_sidebar", "show_sidebar"]
        let frames = ChromeProbes.frames(in: window)
        guard let matchedProbe = trackedProbes.first(where: { frames[$0]?.contains(topLeft) == true }) else {
            return
        }
        let seqBefore = actionSequence
        let hitChain = Self.hitChain(in: window, at: event.locationInWindow)
        let location = event.locationInWindow
        // Check after the click's mouse-up / action dispatch window (350 ms) so normal press-and-release
        // clicks have completed without false positives; ignore held drags.
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(350)) { [weak self, weak window] in
            guard let self, let window else { return }
            guard (NSEvent.pressedMouseButtons & 1) == 0 else { return }
            guard self.actionSequence == seqBefore else { return }
            self.recordDeadClick(
                probe: matchedProbe,
                location: location,
                topLeftPoint: topLeft,
                window: window,
                hitChain: hitChain
            )
        }
    }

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

    private static func hitChain(in window: NSWindow, at locationInWindow: NSPoint) -> [String] {
        guard let frame = window.contentView?.superview,
              let hit = frame.hitTest(locationInWindow) else { return [] }
        var chain: [String] = []
        var current: NSView? = hit
        while let view = current, view !== frame {
            chain.append(NSStringFromClass(type(of: view)))
            current = view.superview
        }
        return chain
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

private extension ISO8601DateFormatter {
    nonisolated(unsafe) static let uiDiagnostics: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()
}
