import AppKit
import Combine
import SwiftUI

/// The words the interaction log can use. The types are closed on purpose: an event has no field that takes a free
/// string, so message text, a file name, a bot's or a person's name cannot reach the file by mistake.
enum UIInteraction {
    enum Place: String, CaseIterable, Sendable {
        case chat, inbox, todos, board, integrations, activity, settings
        case detailsTab = "details_tab"
        /// The app quit or the log was switched off: carries the time of the last view.
        case closed
    }

    enum Pane: String, CaseIterable, Sendable {
        case sidebar, chat, composer, details, inbox, todos, board, integrations, activity, settings
        case otherWindow = "other_window"
    }

    enum Field: String, Sendable { case composer, search }
    enum TypingEnd: String, Sendable { case sent, idle, left }
    enum Direction: String, Sendable { case up, down, left, right }

    enum DeadReason: String, Sendable {
        /// Nothing under the pointer takes a click, and nothing happened.
        case noTarget = "no_target"
        /// A control was hit, and nothing the app watches changed. Less certain: some controls change only themselves.
        case noEffect = "no_effect"
    }

    /// A tab of Details or a pane of Settings, by its name in the source.
    struct Tab: Equatable, Sendable {
        let name: String
        init(_ tab: AgentInfoTab) { name = tab.stableKey }
        init(_ pane: SettingsLayout.Pane) { name = String(describing: pane) }
    }

    /// A ninth of the window, so a cluster of dead clicks can be found on the screen.
    struct Region: Equatable, Sendable {
        let name: String
        init(_ point: CGPoint, in size: CGSize) {
            func third(_ value: CGFloat, _ whole: CGFloat, _ names: [String]) -> String {
                guard whole > 0 else { return names[1] }
                return names[min(2, max(0, Int(value / whole * 3)))]
            }
            name = third(point.y, size.height, ["top", "middle", "bottom"]) + "_" + third(point.x, size.width, ["left", "center", "right"])
        }
    }

    struct Control: Equatable, Sendable {
        let name: String

        private static let roles = [
            "AXButton": "button", "AXPopUpButton": "popup", "AXCheckBox": "checkbox", "AXRadioButton": "radio", "AXMenuButton": "menu",
            "AXTab": "tab", "AXLink": "link", "AXDisclosureTriangle": "disclosure", "AXSegmentedControl": "segments", "AXSwitch": "switch",
            "AXTextField": "text_field", "AXTextArea": "text", "AXSearchField": "text_field", "AXComboBox": "text_field"
        ]

        /// The control's constant name, else its kind. An unknown identifier is dropped, not shortened: it may be private.
        @MainActor static func classify(identifier: String?, probe: String?, role: String?) -> Control {
            if let identifier, let tab = AgentInfoTab.allCases.first(where: { identifier == "inspector.tab.\($0.stableKey)" }) {
                return Control(name: "inspector.tab.\(tab.stableKey)")
            }
            if let probe, probe != "details_tabs", UIInteractionControls.probes.contains(probe) { return Control(name: probe) }
            if let identifier {
                if UIInteractionControls.identifiers.contains(identifier) { return Control(name: identifier) }
                if let family = UIInteractionControls.families.first(where: identifier.hasPrefix) {
                    let last = identifier.split(separator: ".").last.map(String.init) ?? ""
                    let action = family.hasPrefix("inspector.todos.") && UIInteractionControls.rowActions.contains(last) ? "." + last : ""
                    return Control(name: family + "*" + action)
                }
            }
            return Control(name: role.flatMap { roles[$0] } ?? "content")
        }
    }

    /// One of the app's own shortcuts. Any other key, with or without ⌘, has no value here.
    struct Shortcut: Equatable, Sendable {
        let keys: String
        let command: String

        private static let words: [String: String] = [
            ",": "comma", ".": "period", "/": "slash", "[": "left_bracket",
            String(KeyEquivalent.upArrow.character): "up", String(KeyEquivalent.downArrow.character): "down"
        ]

        private static func keys(_ key: String, _ modifiers: EventModifiers) -> String {
            var parts = ["cmd"]
            if modifiers.contains(.control) { parts.append("ctrl") }
            if modifiers.contains(.option) { parts.append("opt") }
            if modifiers.contains(.shift) { parts.append("shift") }
            return (parts + [words[key] ?? key]).joined(separator: "_")
        }

        static let known: [String: Shortcut] = {
            var all = AppCommand.allCases.map { Shortcut(keys: keys(String($0.key.character), $0.modifiers), command: $0.rawValue) }
            all.append(Shortcut(keys: "cmd_f", command: "find"))
            all.append(Shortcut(keys: "cmd_left_bracket", command: "back"))
            return Dictionary(all.map { ($0.keys, $0) }, uniquingKeysWith: { first, _ in first })
        }()

        static func match(key: String, modifiers: EventModifiers) -> Shortcut? {
            guard modifiers.contains(.command) else { return nil }
            let key = key.lowercased()
            if modifiers == .command, key.count == 1, "123456789".contains(key) { return Shortcut(keys: "cmd_1_9", command: "openChatByNumber") }
            return known[keys(key, modifiers)]
        }
    }
}

enum UIInteractionEvent: Equatable, Sendable {
    /// `durationMs` is the time in `from`, without the time the app was in the background. `returned`: a chat-to-chat
    /// switch went back to the chat before; which chat it was is not written.
    case viewSwitch(to: UIInteraction.Place, tab: UIInteraction.Tab?, from: UIInteraction.Place?, fromTab: UIInteraction.Tab?,
                    durationMs: Int, returned: Bool)
    case click(control: UIInteraction.Control, pane: UIInteraction.Pane, region: UIInteraction.Region, dead: UIInteraction.DeadReason?)
    /// One burst. `pages` is the way scrolled in window heights, in halves; `reversals` counts changes of direction.
    case scroll(pane: UIInteraction.Pane, direction: UIInteraction.Direction, events: Int, pages: Double, reversals: Int, durationMs: Int)
    case typingSession(field: UIInteraction.Field, durationMs: Int, sent: Bool, end: UIInteraction.TypingEnd)
    case shortcut(UIInteraction.Shortcut)

    private var fields: [String: Any] {
        switch self {
        case .viewSwitch(let to, let tab, let from, let fromTab, let durationMs, let returned):
            var fields: [String: Any] = ["event": "view_switch", "to": to.rawValue, "duration_ms": durationMs]
            if let tab { fields["tab"] = tab.name }
            if let from { fields["from"] = from.rawValue }
            if let fromTab { fields["from_tab"] = fromTab.name }
            if returned { fields["returned"] = true }
            return fields
        case .click(let control, let pane, let region, let dead):
            var fields: [String: Any] = ["event": "click", "control": control.name, "pane": pane.rawValue, "region": region.name]
            if let dead { fields["dead_click"] = true; fields["reason"] = dead.rawValue }
            return fields
        case .scroll(let pane, let direction, let events, let pages, let reversals, let durationMs):
            return ["event": "scroll", "pane": pane.rawValue, "direction": direction.rawValue, "events_count": events,
                    "pages": pages, "reversals": reversals, "duration_ms": durationMs]
        case .typingSession(let field, let durationMs, let sent, let end):
            return ["event": "typing_session", "field": field.rawValue, "duration_ms": durationMs, "sent": sent, "end": end.rawValue]
        case .shortcut(let shortcut):
            return ["event": "shortcut", "keys": shortcut.keys, "command": shortcut.command]
        }
    }

    static func stamp(_ date: Date) -> String { date.formatted(Date.ISO8601FormatStyle(includingFractionalSeconds: true)) }

    /// `{"ts":"…",…}` and a newline. The time comes first, so pruning by age reads no JSON.
    func line(at date: Date) -> Data? {
        guard let body = try? JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys, .withoutEscapingSlashes]) else { return nil }
        return Data("{\"ts\":\"\(Self.stamp(date))\",".utf8) + body.dropFirst() + Data([0x0A])
    }
}

/// Appends lines to one file on its own queue: buffered for a few seconds, readable by this user only, and never larger
/// than `maxFileBytes` or older than `maxAge`. All state is touched on `queue` only.
final class UIInteractionLogWriter: @unchecked Sendable {
    static let defaultMaxFileBytes = 10 * 1024 * 1024
    static let defaultMaxAge: TimeInterval = 30 * 24 * 3600

    let fileURL: URL
    private let maxFileBytes: Int
    private let maxAge: TimeInterval
    private let queue = DispatchQueue(label: "swarmhub.ui-interaction-log", qos: .utility)
    private var buffer = Data()
    private var flushScheduled = false
    private var lastPruned: Date?

    init(fileURL: URL, maxFileBytes: Int = defaultMaxFileBytes, maxAge: TimeInterval = defaultMaxAge) {
        self.fileURL = fileURL
        self.maxFileBytes = max(1024, maxFileBytes)
        self.maxAge = maxAge
    }

    func append(_ event: UIInteractionEvent, at date: Date) {
        queue.async { [self] in
            guard let line = event.line(at: date) else { return }
            buffer.append(line)
            if buffer.count >= 16 * 1024 {
                write(now: date)
            } else if !flushScheduled {
                flushScheduled = true
                queue.asyncAfter(deadline: .now() + .seconds(5)) { [self] in
                    flushScheduled = false
                    write(now: Date())
                }
            }
        }
    }

    /// Writes what is buffered and returns when it is in the file.
    func flush(now: Date = Date()) { queue.sync { write(now: now) } }

    /// Drops what is too old. Never creates the file, so it is safe while the log is off.
    func prune(now: Date = Date()) { queue.async { [self] in pruneFile(now: now) } }

    private func write(now: Date) {
        guard !buffer.isEmpty else { return }
        let data = buffer
        buffer = Data()
        let files = FileManager.default
        if !files.fileExists(atPath: fileURL.path) {
            try? files.createDirectory(at: fileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            files.createFile(atPath: fileURL.path, contents: nil, attributes: [.posixPermissions: 0o600])
        }
        guard let handle = try? FileHandle(forWritingTo: fileURL) else { return }
        let end = (try? handle.seekToEnd()) ?? 0
        try? handle.write(contentsOf: data)
        try? handle.close()
        let dayPassed = lastPruned.map { now.timeIntervalSince($0) > 24 * 3600 } ?? true
        if dayPassed || Int(end) + data.count > maxFileBytes { pruneFile(now: now) }
    }

    /// Keeps the lines young enough; when they are still too many, the newest half of the allowed size.
    private func pruneFile(now: Date) {
        lastPruned = now
        guard let data = try? Data(contentsOf: fileURL), !data.isEmpty else { return }
        let prefix = Data("{\"ts\":\"".utf8), oldest = Data(UIInteractionEvent.stamp(now.addingTimeInterval(-maxAge)).utf8)
        var kept = data.split(separator: 0x0A).filter { line in
            line.starts(with: prefix) && !line.dropFirst(prefix.count).prefix(oldest.count).lexicographicallyPrecedes(oldest)
        }
        if kept.reduce(0, { $0 + $1.count + 1 }) > maxFileBytes {
            var room = maxFileBytes / 2
            let newest = kept.reversed().prefix { room -= $0.count + 1; return room >= 0 }
            kept = newest.reversed()
        }
        let size = kept.reduce(0) { $0 + $1.count + 1 }
        guard size != data.count else { return }
        var result = Data(capacity: size)
        for line in kept { result.append(line); result.append(0x0A) }
        guard (try? result.write(to: fileURL, options: .atomic)) != nil else { return }
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: fileURL.path)
    }
}

/// Opt-in log of how the app's own interface is used, for finding friction: `~/Library/Application Support/SwarmHub/ui-usage.jsonl`.
/// Off by default (Settings → About → Diagnostics), only on this Mac, never sent: nothing here opens a connection.
///
/// It writes that something was clicked, opened, scrolled or typed in, never what: see `UIInteraction` for the only words
/// it has. Typing is noticed through `NSText.didChangeNotification`, whose text is not read; a key is looked at only with
/// ⌘ held, and only to find one of the app's own shortcuts. While it is off there is no monitor and no observer.
/// `scripts/ui-usage-summary.py` turns the file into proposals.
@MainActor final class UIInteractionLog: NSObject {
    static let enabledKey = "uiInteractionLogEnabled"
    static let shared = UIInteractionLog(writer: TestRunGuard.isTestRun ? nil : UIInteractionLogWriter(fileURL: defaultLogURL()))

    nonisolated static func defaultLogURL(homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser) -> URL {
        homeDirectory.appending(path: "Library/Application Support/SwarmHub/ui-usage.jsonl")
    }

    /// A pause this long ends a typing session. A message is often thought over; a search is not.
    static let idleLimits: [UIInteraction.Field: TimeInterval] = [.composer: 120, .search: 10]
    static let scrollPause: TimeInterval = 2

    /// Time spent somewhere, without the time the app was in the background.
    private struct Clock {
        private var total: TimeInterval = 0
        private var since: Date?
        init(running: Bool, at date: Date) { since = running ? date : nil }
        mutating func run(_ running: Bool, at date: Date) {
            guard running != (since != nil) else { return }
            total = elapsed(at: date)
            since = running ? date : nil
        }
        func elapsed(at date: Date) -> TimeInterval { total + (since.map { max(0, date.timeIntervalSince($0)) } ?? 0) }
    }
    private struct Stay { var place: UIInteraction.Place, tab: UIInteraction.Tab?, clock: Clock }
    private struct Typing { let field: UIInteraction.Field, started: Date; var last: Date }
    private struct Burst {
        let pane: UIInteraction.Pane, started: Date, origin: CGPoint, viewHeight: CGFloat
        weak var window: NSWindow?
        var last: Date, events = 0, reversals = 0, x: CGFloat = 0, y: CGFloat = 0, way: CGFloat = 0, sign: CGFloat = 0
    }

    let writer: UIInteractionLogWriter?
    private let now: () -> Date
    private(set) var isEnabled = false
    private weak var store: AppStore?
    private var monitor: Any?
    private var changes: Set<AnyCancellable> = []
    private var refreshPending = false
    private var active = true
    private var main: Stay?, details: Stay?
    private var chat: UUID?, chatBefore: UUID?
    private var settingsPane: SettingsLayout.Pane?
    private var typing: Typing?, typingCheck = false
    private var burst: Burst?, burstCheck = false

    init(writer: UIInteractionLogWriter?, now: @escaping () -> Date = Date.init) {
        self.writer = writer
        self.now = now
    }

    var logURL: URL { writer?.fileURL ?? Self.defaultLogURL() }

    /// Launch: starts the log when the person switched it on; otherwise only lets an old file age out.
    func start(store: AppStore) {
        self.store = store
        if store.defaults.bool(forKey: Self.enabledKey) { setEnabled(true) } else { writer?.prune() }
    }

    func setEnabled(_ enabled: Bool) {
        guard enabled != isEnabled else { return }
        if enabled {
            isEnabled = true
            active = NSApp?.isActive ?? true
            observe()
            scheduleRefresh()
        } else {
            close()
            isEnabled = false
            stopObserving()
            (main, details, chat, chatBefore) = (nil, nil, nil, nil)
        }
    }

    func revealInFinder() {
        writer?.flush()
        let folder = logURL.deletingLastPathComponent()
        ExternalLink.revealInFinder(FileManager.default.fileExists(atPath: logURL.path) ? logURL : folder)
    }

    // MARK: - Views

    /// `chatID` tells one chat from another in memory; it is not written.
    func show(_ place: UIInteraction.Place, tab: UIInteraction.Tab? = nil, chatID: UUID? = nil) {
        guard isEnabled else { return }
        let date = now(), stay = main
        let otherChat = place == .chat && chatID != nil && chat != nil && chatID != chat
        defer {
            if place == .chat, let chatID, chatID != chat { (chatBefore, chat) = (chat, chatID) }
        }
        guard stay?.place != place || stay?.tab != tab || otherChat else { return }
        endTyping(.left)
        endScroll()
        let returned = otherChat && stay?.place == .chat && chatID == chatBefore
        record(.viewSwitch(to: place, tab: tab, from: stay?.place, fromTab: stay?.tab, durationMs: Self.ms(stay?.clock.elapsed(at: date)), returned: returned), at: date)
        main = Stay(place: place, tab: tab, clock: Clock(running: active, at: date))
    }

    /// The tab of Details, on its own clock: it runs only while Details is on screen beside a chat.
    func showDetails(tab: UIInteraction.Tab, visible: Bool) {
        guard isEnabled else { return }
        let date = now()
        if let stay = details, stay.tab != tab {
            record(.viewSwitch(to: .detailsTab, tab: tab, from: .detailsTab, fromTab: stay.tab, durationMs: Self.ms(stay.clock.elapsed(at: date)), returned: false), at: date)
            details = nil
        }
        if details == nil { details = Stay(place: .detailsTab, tab: tab, clock: Clock(running: false, at: date)) }
        details?.clock.run(visible && active, at: date)
    }

    func noteSettingsPane(_ pane: SettingsLayout.Pane) {
        settingsPane = pane
        scheduleRefresh()
    }

    /// A choice in the app changes several values one after the other; only where it ends counts.
    private func scheduleRefresh() {
        guard isEnabled, !refreshPending else { return }
        refreshPending = true
        DispatchQueue.main.async { [weak self] in
            self?.refreshPending = false
            self?.refresh()
        }
    }

    private func refresh() {
        guard isEnabled, let store else { return }
        let selection = store.workspaceSelection
        if let window = NSApp?.keyWindow, Self.isSettings(window) {
            show(.settings, tab: settingsPane.map(UIInteraction.Tab.init))
        } else {
            show(workspacePlace, chatID: selection.untrackedSelectedGroup?.id ?? selection.untrackedSelectedBot?.id)
        }
        showDetails(tab: UIInteraction.Tab(selection.untrackedInfoTab),
                    visible: main?.place == .chat && store.showInfo && selection.untrackedSelectedGroup == nil && selection.untrackedSelectedBot != nil)
    }

    private var workspacePlace: UIInteraction.Place {
        guard let selection = store?.workspaceSelection else { return .chat }
        return switch selection.untrackedPlace {
        case .todos?: .todos
        case .messageBoard?: .board
        case .integrations?: .integrations
        case .activity?: .activity
        case nil: selection.untrackedShowOnlyAttention ? .inbox : .chat
        }
    }

    private static func isSettings(_ window: NSWindow) -> Bool {
        ChromeProbes.frame(of: "settings_root", in: window) != nil || window.identifier?.rawValue.contains("SwiftUI_Settings") == true
    }

    // MARK: - Clicks

    func pane(in window: NSWindow, at topLeft: CGPoint, frames: [String: CGRect]) -> UIInteraction.Pane {
        if Self.isSettings(window) { return .settings }
        guard window.title == AppConstants.name else { return .otherWindow }
        if let list = frames["sidebar_list"], topLeft.x <= list.maxX { return .sidebar }
        if let tabs = frames["details_tabs"], topLeft.x >= tabs.minX - 16 { return .details }
        if let input = frames["composer_input"], input.insetBy(dx: -60, dy: -12).contains(topLeft) { return .composer }
        return UIInteraction.Pane(rawValue: workspacePlace.rawValue) ?? .chat
    }

    func noteClick(_ click: UIClickDiagnostics.ClickOutcome) {
        guard isEnabled else { return }
        // A drag, a click that only brought the window forward and one another part of the app took are not dead.
        let dead: UIInteraction.DeadReason? = click.changedSomething || click.dragged || !click.windowWasKey ? nil
            : click.isInteractive ? .noEffect : click.isText || click.swallowed ? nil : .noTarget
        record(.click(control: .classify(identifier: click.identifier, probe: click.probe, role: click.role),
                      pane: click.pane, region: UIInteraction.Region(click.topLeft, in: click.windowSize), dead: dead), at: click.date)
    }

    // MARK: - Typing

    /// Text changed in `field`. The text itself is not passed.
    func noteTyping(_ field: UIInteraction.Field) {
        guard isEnabled else { return }
        let date = now()
        if typing?.field == field { typing?.last = date; return }
        endTyping(.left)
        typing = Typing(field: field, started: date, last: date)
        if !typingCheck { checkTyping(after: Self.idleLimits[field] ?? 10) }
    }

    func noteComposerSent() {
        guard isEnabled else { return }
        if typing?.field == .composer { endTyping(.sent) } else {
            // The pause before sending was longer than a session, or the text was put there for the person.
            record(.typingSession(field: .composer, durationMs: 0, sent: true, end: .sent), at: now())
        }
    }

    /// One timer for a session, not one for a key: it looks when the last change was and waits for the rest.
    private func checkTyping(after delay: TimeInterval) {
        typingCheck = true
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self else { return }
            typingCheck = false
            guard let typing else { return }
            let rest = (Self.idleLimits[typing.field] ?? 10) - now().timeIntervalSince(typing.last)
            if rest > 0.05 { checkTyping(after: rest) } else { endTyping(.idle) }
        }
    }

    private func endTyping(_ end: UIInteraction.TypingEnd) {
        guard let session = typing else { return }
        typing = nil
        // Half seconds: long enough to say "a minute", too coarse to say how somebody types.
        let duration = Int((session.last.timeIntervalSince(session.started) * 2).rounded()) * 500
        record(.typingSession(field: session.field, durationMs: duration, sent: end == .sent, end: end), at: now())
    }

    @objc private func textDidChange(_ note: Notification) {
        guard let view = note.object as? NSText, let window = view.window,
              let input = ChromeProbes.frame(of: "composer_input", in: window), let own = ChromeGeometry.frame(of: view),
              input.insetBy(dx: -4, dy: -4).contains(CGPoint(x: own.midX, y: own.midY)) else { return }
        noteTyping(.composer)
    }

    // MARK: - Scrolling

    /// Runs for every wheel event, so it only adds up numbers. The pane is looked up when a burst starts or the pointer moved.
    func noteScroll(x: CGFloat, y: CGFloat, at point: CGPoint, in window: NSWindow?, height: CGFloat, pane: () -> UIInteraction.Pane) {
        guard isEnabled, x != 0 || y != 0 else { return }
        let date = now()
        if let current = burst, date.timeIntervalSince(current.last) >= Self.scrollPause || current.window !== window
            || abs(point.x - current.origin.x) > 60 || abs(point.y - current.origin.y) > 60 { endScroll() }
        if burst == nil { burst = Burst(pane: pane(), started: date, origin: point, viewHeight: height, window: window, last: date) }
        burst?.last = date
        burst?.events += 1
        burst?.x += x
        burst?.y += y
        burst?.way += abs(y)
        if abs(y) >= 1 {
            let sign: CGFloat = y > 0 ? 1 : -1
            if let before = burst?.sign, before != 0, before != sign { burst?.reversals += 1 }
            burst?.sign = sign
        }
        if !burstCheck { checkScroll(after: Self.scrollPause) }
    }

    private func checkScroll(after delay: TimeInterval) {
        burstCheck = true
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self else { return }
            burstCheck = false
            guard let burst else { return }
            let rest = Self.scrollPause - now().timeIntervalSince(burst.last)
            if rest > 0.05 { checkScroll(after: rest) } else { endScroll() }
        }
    }

    private func endScroll() {
        guard let burst else { return }
        self.burst = nil
        let direction: UIInteraction.Direction = abs(burst.y) >= abs(burst.x) || burst.way > abs(burst.x)
            ? (burst.y > 0 ? .up : .down) : (burst.x > 0 ? .left : .right)
        let pages = burst.viewHeight > 0 ? (Double(burst.way / burst.viewHeight) * 2).rounded() / 2 : 0
        record(.scroll(pane: burst.pane, direction: direction, events: burst.events, pages: pages, reversals: burst.reversals,
                       durationMs: Self.ms(burst.last.timeIntervalSince(burst.started))), at: burst.last)
    }

    // MARK: - Shortcuts

    func noteShortcut(key: String, modifiers: EventModifiers) {
        guard isEnabled, let shortcut = UIInteraction.Shortcut.match(key: key, modifiers: modifiers) else { return }
        record(.shortcut(shortcut), at: now())
    }

    // MARK: - Watching the app

    private func observe() {
        // In a test run the events come from the test, not from the machine's mouse and keyboard.
        if !TestRunGuard.isTestRun {
            monitor = NSEvent.addLocalMonitorForEvents(matching: [.scrollWheel, .keyDown]) { [weak self] event in
                self?.watch(event)
                return event
            }
        }
        UIClickDiagnostics.shared.interactionHooks = .init(
            pane: { [weak self] window, point, frames in self?.pane(in: window, at: point, frames: frames) ?? .otherWindow },
            finished: { [weak self] in self?.noteClick($0) }
        )
        if let store {
            store.workspaceSelection.didChangePublisher.sink { [weak self] in self?.scheduleRefresh() }.store(in: &changes)
            store.$inspectorVisibilityChoice.sink { [weak self] _ in self?.scheduleRefresh() }.store(in: &changes)
        }
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(textDidChange), name: NSText.didChangeNotification, object: nil)
        center.addObserver(self, selector: #selector(keyWindowChanged), name: NSWindow.didBecomeKeyNotification, object: nil)
        center.addObserver(self, selector: #selector(activityChanged), name: NSApplication.didBecomeActiveNotification, object: nil)
        center.addObserver(self, selector: #selector(activityChanged), name: NSApplication.didResignActiveNotification, object: nil)
        center.addObserver(self, selector: #selector(appQuits), name: NSApplication.willTerminateNotification, object: nil)
    }

    private func stopObserving() {
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        UIClickDiagnostics.shared.interactionHooks = nil
        changes.removeAll()
        NotificationCenter.default.removeObserver(self)
    }

    private func watch(_ event: NSEvent) {
        if event.type == .scrollWheel {
            guard let window = event.window else { return }
            let point = CGPoint(x: event.locationInWindow.x, y: window.frame.height - event.locationInWindow.y)
            // A wheel with steps reports lines, a trackpad points.
            let scale: CGFloat = event.hasPreciseScrollingDeltas ? 1 : 10
            noteScroll(x: event.scrollingDeltaX * scale, y: event.scrollingDeltaY * scale, at: point, in: window, height: window.frame.height) {
                pane(in: window, at: point, frames: ChromeProbes.frames(in: window))
            }
        } else if event.modifierFlags.contains(.command), !event.isARepeat, let key = event.charactersIgnoringModifiers {
            var modifiers: EventModifiers = .command
            if event.modifierFlags.contains(.shift) { modifiers.insert(.shift) }
            if event.modifierFlags.contains(.option) { modifiers.insert(.option) }
            if event.modifierFlags.contains(.control) { modifiers.insert(.control) }
            noteShortcut(key: key, modifiers: modifiers)
        }
    }

    @objc private func keyWindowChanged() { scheduleRefresh() }
    @objc private func appQuits() { setEnabled(false) }
    @objc private func activityChanged(_ note: Notification) { setActive(note.name == NSApplication.didBecomeActiveNotification) }

    func setActive(_ active: Bool) {
        self.active = active
        let date = now()
        main?.clock.run(active, at: date)
        if active { scheduleRefresh() } else {
            details?.clock.run(false, at: date)
            endScroll()
        }
    }

    /// The last views get their time, and everything is in the file when this returns.
    private func close() {
        endTyping(.left)
        endScroll()
        let date = now()
        for stay in [main, details].compactMap(\.self) {
            record(.viewSwitch(to: .closed, tab: nil, from: stay.place, fromTab: stay.tab, durationMs: Self.ms(stay.clock.elapsed(at: date)), returned: false), at: date)
        }
        writer?.flush(now: date)
    }

    private func record(_ event: UIInteractionEvent, at date: Date) {
        guard isEnabled else { return }
        writer?.append(event, at: date)
    }

    private static func ms(_ time: TimeInterval?) -> Int { Int(((time ?? 0) * 1000).rounded()) }
}

extension View {
    /// Tells the interaction log that a search field is being typed in. `text` is only compared, never passed on.
    func logsSearchTyping(_ text: String) -> some View {
        onChange(of: text) { UIInteractionLog.shared.noteTyping(.search) }
    }
}
