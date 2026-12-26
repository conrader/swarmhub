import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

// MARK: briefs/P14.md item 6 — window chrome facts and checks on synthetic windows and view trees

@MainActor private func chromeWindow(_ mask: NSWindow.StyleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]) -> NSWindow {
    _ = NSApplication.shared
    let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 800, height: 600), styleMask: mask, backing: .buffered, defer: true)
    window.title = AppConstants.name
    window.titleVisibility = .hidden
    window.titlebarAppearsTransparent = true
    return window
}

@Test func chromeConvertsBottomLeftRectsToTopLeft() {
    let rect = ChromeGeometry.topLeft(CGRect(x: 10, y: 560, width: 30, height: 28), windowHeight: 600)
    #expect(rect == CGRect(x: 10, y: 12, width: 30, height: 28))
    #expect(ChromeGeometry.rect(ChromeGeometry.dict(rect)) == rect)
    #expect(ChromeGeometry.rect(["x": 1, "y": 2]) == nil)
}

@MainActor @Test func chromeReadsWindowFactsFromASyntheticWindow() {
    let window = chromeWindow()
    let facts = ChromeFacts.window(window, windows: [window])
    #expect(facts["title"] as? String == AppConstants.name)
    #expect(facts["title_visibility"] as? String == "hidden")
    #expect(facts["titlebar_transparent"] as? Bool == true)
    #expect((facts["style_mask"] as? [String])?.contains("fullSizeContentView") == true)
    #expect(facts["movable_by_background"] as? Bool == false)
    #expect(facts["main_window_lookup"] as? String == "none", "an invisible window is found by neither lookup")
    #expect(ChromeFacts.styleMask([.titled]) == ["titled"])
}

@MainActor @Test func chromeReadsBarAndTrafficLights() {
    let window = chromeWindow()
    let bar = ChromeFacts.bar(window)
    #expect((bar["toolbar"] as? [String: Any])?["present"] as? Bool == false)
    #expect(ChromeGeometry.number(bar["reserved_top"]) != nil)
    let lights = ChromeFacts.trafficLights(window)
    #expect(lights["count"] as? Int == 3)
    #expect(lights["any_hidden"] as? Bool == false)
    let min = ChromeGeometry.number(lights["min_x"]) ?? -1, max = ChromeGeometry.number(lights["max_x"]) ?? -1
    #expect(min >= 0 && max > min)
    let plain = chromeWindow([.borderless])
    #expect(ChromeFacts.trafficLights(plain)["any_hidden"] as? Bool == true)
}

@MainActor @Test func chromeReadsSidebarAndFullScreenMenuItems() {
    let main = NSMenu(), viewItem = NSMenuItem(title: "View", action: nil, keyEquivalent: ""), view = NSMenu(title: "View")
    viewItem.submenu = view; main.addItem(viewItem)
    let toggle = NSMenuItem(title: "Hide Sidebar", action: Selector(("toggleSidebar:")), keyEquivalent: "s")
    toggle.keyEquivalentModifierMask = [.control, .command]; toggle.isEnabled = true
    view.autoenablesItems = false
    view.addItem(toggle); view.addItem(NSMenuItem(title: "Enter Full Screen", action: Selector(("toggleFullScreen:")), keyEquivalent: "f"))
    let facts = ChromeFacts.menu(main)
    #expect(facts["enabled_sidebar_toggles"] as? Int == 1)
    #expect((facts["sidebar_toggles"] as? [[String: Any]])?.first?["key"] as? String == "⌃⌘S")
    #expect(facts["full_screen_items"] as? [String] == ["Enter Full Screen"])
    let hidden = NSMenuItem(title: "Toggle Sidebar", action: Selector(("toggleSidebar:")), keyEquivalent: ""); hidden.isHidden = true; hidden.isEnabled = true
    view.addItem(hidden)
    #expect(ChromeFacts.menu(main)["enabled_sidebar_toggles"] as? Int == 1, "a hidden item is not a toggle anyone can use")
}

@MainActor @Test func chromeSkipsAnInvisibleWindow() async {
    let report = await UISmokeChrome.collect(window: chromeWindow(), budget: .milliseconds(50), menu: nil)
    #expect(report["skipped"] as? String == "main window not visible")
    #expect(await UISmokeChrome.collect(window: nil, budget: .milliseconds(50), menu: nil)["skipped"] != nil)
}

// MARK: checks

/// A gate-green fact set (the shape `UISmokeChrome.facts` writes); each test below breaks one fact.
private func greenFacts() -> [String: Any] {
    func r(_ x: Double, _ y: Double, _ w: Double, _ h: Double) -> [String: Double] { ["x": x, "y": y, "width": w, "height": h] }
    let content: [String: Any] = ["kind": "app_content", "class": "NSHostingView"]
    return [
        "window": ["title": AppConstants.name, "title_visibility": "hidden", "titlebar_transparent": true, "style_mask": ["titled", "fullSizeContentView"],
                   "is_movable": true, "movable_by_background": false, "main_window_lookup": "title"],
        "bar": ["reserved_top": 28.0, "toolbar": ["present": false, "item_frames": [[String: Any]]()]],
        "traffic_lights": ["count": 3, "any_hidden": false, "min_x": 7.0, "max_x": 61.0,
                           "frames": ["close": r(7, 7, 14, 16), "minimize": r(27, 7, 14, 16), "zoom": r(47, 7, 14, 16)]],
        "layout": ["sidebar_row": r(0, 0, 196, 28), "sidebar_list": r(0, 28, 196, 600), "chat_header": r(196, 0, 600, 54),
                   "details_header": r(796, 0, 330, 54), "hide_sidebar": r(90, 2, 24, 24), "search": r(118, 2, 24, 24), "new_bot": r(146, 2, 24, 24)],
        "hit": ["hide_sidebar": content, "search": content, "new_bot": content,
                "sidebar_row_blank": ["kind": "drag_area"], "chat_header_blank": ["kind": "system_title_zone"]],
        "menu": ["enabled_sidebar_toggles": 1, "full_screen_items": ["Enter Full Screen"]],
        "hidden_sidebar": ["show_sidebar": r(81, 15, 24, 24), "lights_max_x": 61.0, "restored": true]
    ]
}

private func with(_ path: [String], _ value: Any, in facts: [String: Any]) -> [String: Any] {
    var facts = facts
    guard let key = path.first else { return facts }
    facts[key] = path.count == 1 ? value : with(Array(path.dropFirst()), value, in: facts[key] as? [String: Any] ?? [:])
    return facts
}

@Test func chromeChecksPassOnGreenFacts() {
    let (passed, errors) = ChromeChecks.run(greenFacts())
    #expect(errors == [])
    #expect(passed.count == 12 && passed.values.allSatisfy { $0 })
}

@Test func chromeChecksTurnRedOneByOne() {
    let base = greenFacts()
    let cases: [(String, [String], Any)] = [
        ("C1", ["window", "title_visibility"], "visible"), ("C1", ["window", "title"], ""),
        ("C2", ["window", "style_mask"], ["titled"]), ("C2", ["window", "titlebar_transparent"], false),
        ("C3", ["traffic_lights", "count"], 2), ("C3", ["traffic_lights", "any_hidden"], true),
        ("C4", ["layout", "chat_header"], ["x": 196.0, "y": 52.0, "width": 600.0, "height": 54.0]),
        ("C5", ["bar", "reserved_top"], 52.0),
        ("C5", ["layout", "sidebar_list"], ["x": 0.0, "y": 10.0, "width": 196.0, "height": 600.0]),
        ("C6", ["layout", "hide_sidebar"], ["x": 63.0, "y": 2.0, "width": 24.0, "height": 24.0]),
        ("C7", ["bar", "toolbar", "item_frames"], [["class": "NSToolbarItemViewer", "frame": ["x": 140.0, "y": 0.0, "width": 42.0, "height": 52.0]]]),
        ("C8", ["hit", "new_bot"], ["kind": "chrome", "class": "NSTitlebarView"]),
        ("C8", ["hit", "search"], ["kind": "drag_area", "class": "AgentApp.WindowDragView"]),
        ("C8", ["hit", "chat_header_blank"], ["kind": "app_content"]),
        ("C9", ["window", "movable_by_background"], true),
        ("C10", ["menu", "enabled_sidebar_toggles"], 2), ("C10", ["menu", "full_screen_items"], [String]()),
        ("C11", ["hidden_sidebar", "restored"], false),
        ("C11", ["hidden_sidebar", "show_sidebar"], ["x": 50.0, "y": 15.0, "width": 24.0, "height": 24.0]),
        ("C12", ["window", "main_window_lookup"], "fallback")
    ]
    for (check, path, value) in cases {
        let (passed, errors) = ChromeChecks.run(with(path, value, in: base))
        #expect(passed.filter { !$0.value }.map(\.key) == [check], "\(path) = \(value)")
        #expect(errors.count >= 1 && errors.allSatisfy { $0.hasPrefix("chrome \(check):") }, "\(errors)")
    }
    #expect(ChromeChecks.c11(with(["hidden_sidebar"], [String: Any](), in: base)) == ["hidden sidebar not probed"])
    let lazyMenu = with(["menu", "full_screen_action"], ["enabled": true], in: with(["menu", "full_screen_items"], [String](), in: base))
    #expect(ChromeChecks.c10(lazyMenu) == [], "AppKit adds the item when the View menu opens; an enabled command counts")
}

// MARK: drag strip

@Test func dragDecisionLeavesFullScreenAndSingleClicksInTheSystemZoneAlone() {
    #expect(WindowDragDecision.decide(isFullScreen: true, yFromTop: 40, systemZone: 28, clickCount: 1, doubleClickAction: nil) == .system)
    #expect(WindowDragDecision.decide(isFullScreen: true, yFromTop: 40, systemZone: 28, clickCount: 2, doubleClickAction: nil) == .system)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 10, systemZone: 28, clickCount: 1, doubleClickAction: nil) == .system)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 40, systemZone: 28, clickCount: 1, doubleClickAction: "Minimize") == .drag)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 40, systemZone: 28, clickCount: 2, doubleClickAction: "Minimize") == .miniaturize)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 40, systemZone: 0, clickCount: 2, doubleClickAction: nil) == .zoom)
}

/// P24 item 5: the top 28 pt of every pane header is the hidden title bar's zone; a double-click there must still act.
@Test func doubleClickInTheHiddenTitleZoneFollowsTheSetting() {
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 10, systemZone: 28, clickCount: 2, doubleClickAction: nil) == .zoom)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 10, systemZone: 28, clickCount: 2, doubleClickAction: "Maximize") == .zoom)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 10, systemZone: 28, clickCount: 2, doubleClickAction: "Minimize") == .miniaturize)
    #expect(WindowDragDecision.decide(isFullScreen: false, yFromTop: 10, systemZone: 28, clickCount: 2, doubleClickAction: "None") == .nothing)
}

@Test func doubleClickSettingIsReadFromTheGlobalDomain() {
    #expect(WindowDragDecision.doubleClickSetting(globalDomain: nil) == nil)
    #expect(WindowDragDecision.doubleClickSetting(globalDomain: [:]) == nil)
    #expect(WindowDragDecision.doubleClickSetting(globalDomain: ["AppleActionOnDoubleClick": "Minimize"]) == "Minimize")
    #expect(WindowDragDecision.doubleClickSetting(globalDomain: ["AppleActionOnDoubleClick": 1]) == nil)
    #expect(WindowDragDecision.doubleClick(WindowDragDecision.doubleClickSetting(globalDomain: [:])) == .zoom)
}

@Test func doubleClickFollowsTheSystemSetting() {
    #expect(WindowDragDecision.doubleClick(nil) == .zoom)
    #expect(WindowDragDecision.doubleClick("Maximize") == .zoom)
    #expect(WindowDragDecision.doubleClick("Minimize") == .miniaturize)
    #expect(WindowDragDecision.doubleClick("None") == .nothing)
}

// MARK: hit classification

private final class NSTitlebarContainerViewLookalike: NSView {}
private final class _NSGlassEffectLookalike: NSView {}

@Test func hitClassificationNamesPrivateChrome() {
    let drag = ChromeHit.classify(chain: ["AgentApp.WindowDragView", "NSHostingView"], inContent: true, yFromTop: 10, systemZone: 28)
    #expect(drag["kind"] as? String == "drag_area" && drag["is_drag_area"] as? Bool == true)
    let content = ChromeHit.classify(chain: ["_TtC7SwiftUI14_NSHostingView"], inContent: true, yFromTop: 10, systemZone: 28)
    #expect(content["kind"] as? String == "app_content" && content["blocked_by_chrome"] as? Bool == false)
    let zone = ChromeHit.classify(chain: ["NSTitlebarView", "NSTitlebarContainerView"], inContent: false, yFromTop: 10, systemZone: 28)
    #expect(zone["kind"] as? String == "system_title_zone" && zone["blocked_by_chrome"] as? Bool == true)
    let glass = ChromeHit.classify(chain: [NSStringFromClass(_NSGlassEffectLookalike.self)], inContent: false, yFromTop: 40, systemZone: 28)
    #expect(glass["kind"] as? String == "chrome")
    #expect(ChromeHit.classify(chain: [], inContent: false, yFromTop: 0, systemZone: 28)["kind"] as? String == "none")
}

@MainActor @Test func hitProbeWalksAFakeViewTree() {
    let window = chromeWindow()
    let frame = try! #require(window.contentView?.superview)
    let fake = NSTitlebarContainerViewLookalike(frame: NSRect(x: 0, y: 600 - 28, width: 800, height: 28))
    frame.addSubview(fake, positioned: .above, relativeTo: nil)
    let fact = ChromeHit.probe(window, at: CGPoint(x: 400, y: 10))
    #expect((fact["chain"] as? [String])?.first?.contains("TitlebarContainerViewLookalike") == true)
    #expect(fact["blocked_by_chrome"] as? Bool == true)
    #expect(ChromeHit.probe(window, at: CGPoint(x: 400, y: 300))["kind"] as? String == "app_content")
}

@MainActor @Test func doubleClickSmokeAimsAtBlankTopRowSpaceInEveryPane() {
    let frames: [String: CGRect] = ["sidebar_row": CGRect(x: 0, y: 0, width: 300, height: 36), "new_bot": CGRect(x: 260, y: 4, width: 28, height: 28),
                                    "search": CGRect(x: 230, y: 4, width: 28, height: 28), "chat_header": CGRect(x: 301, y: 0, width: 600, height: 54),
                                    "details_header": CGRect(x: 902, y: 0, width: 330, height: 54)]
    let points = UISmokeDoubleClick.points(frames: frames, lightsMaxX: 73)
    #expect(points["sidebar_row"] == CGPoint(x: 151.5, y: 10), "between the lights and the first button, inside the title zone")
    #expect(points["chat_header"] == CGPoint(x: 861, y: 10))
    #expect(points["details_header"] == CGPoint(x: 1067, y: 10))
    #expect(UISmokeDoubleClick.points(frames: [:], lightsMaxX: nil).isEmpty)
}

// MARK: UI Architecture regression gates (docs/UI_ARCHITECTURE.md)

@Test func chromeHeightParityEnforces28ptControlsAnd54ptHeaders() {
    func r(_ x: Double, _ y: Double, _ w: Double, _ h: Double) -> [String: Double] { ["x": x, "y": y, "width": w, "height": h] }
    let aligned: [String: Any] = [
        "layout": [
            "sidebar_row": r(0, 0, 236, 36),
            "meeting_recorder": r(132, 4, 28, 28),
            "hide_sidebar": r(166, 4, 28, 28),
            "new_bot": r(200, 4, 28, 28),
            "chat_header": r(236, 0, 620, 54),
            "chat_actions": r(540, 13, 110, 28),
            "chat_mission": r(658, 13, 84, 28),
            "chat_terminal": r(750, 13, 112, 28),
            "chat_details": r(870, 13, 76, 28),
            "details_header": r(856, 0, 320, 54),
            "details_tabs": r(866, 13, 266, 28),
            "details_close": r(1138, 13, 28, 28),
        ]
    ]
    #expect(ChromeChecks.heightParity(aligned).isEmpty)

    // Drifting button height (e.g. old 35pt model box or 24pt bordered recorder) must fail.
    let driftedButton = with(["layout", "chat_actions"], r(540, 10, 110, 35), in: aligned)
    #expect(ChromeChecks.heightParity(driftedButton).contains { $0.contains("chat_actions") })

    let driftedHeader = with(["layout", "details_header"], r(856, 0, 320, 48), in: aligned)
    #expect(ChromeChecks.heightParity(driftedHeader).contains { $0.contains("details_header") })
}

@MainActor @Test func renderedWorkspaceChromeHasZeroDuplicatesAndUniformHeights() async throws {
    let app = NSApplication.shared
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let previous = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(previous ?? false, forAttribute: enhanced) }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Atlas", title: "Lead Engineer", backend: .herdr)
    store.bots = [bot]
    store.selectedBot = bot
    store.sidebarHidden = false
    store.showInfo = true
    store.infoTab = .overview
    let server = store.herdrServer(for: bot)
    let agent = HerdrClient.Agent(address: "atlas-1", name: "Atlas", state: "running", createdMs: 1, template: "claude", status: .init(state: "idle"))
    store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: agent)

    let size = NSSize(width: 1220, height: 680)
    let root = ContentView()
        .environmentObject(store)
        .defaultAppStorage(store.defaults)
        .frame(width: size.width, height: size.height)
    let host = NSHostingView(rootView: root)
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled, .closable, .resizable, .fullSizeContentView], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    host.frame = NSRect(origin: .zero, size: size)
    defer { window.contentView = nil; window.close() }

    for _ in 0..<4 {
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(80))
    }

    // 1. Collect all visible accessibility identifiers and labels
    var idCounts: [String: Int] = [:]
    var labels: [String] = []
    var visited = Set<ObjectIdentifier>()
    func walkAX(_ node: AnyObject) {
        guard visited.insert(ObjectIdentifier(node)).inserted else { return }
        if (node as? ChromeProbeView) != nil { return }
        if let id = node.accessibilityIdentifier?(), !id.isEmpty { idCounts[id, default: 0] += 1 }
        if let label = node.accessibilityLabel?(), !label.isEmpty { labels.append(label) }
        if let title = node.accessibilityTitle?(), !title.isEmpty { labels.append(title) }
        for child in node.accessibilityChildren?() ?? [] { walkAX(child as AnyObject) }
        if let view = node as? NSView {
            for sub in view.subviews { walkAX(sub) }
        }
    }
    walkAX(host)

    #expect(idCounts["sidebar.settings"] != nil && idCounts["sidebar.workspace"] == nil)
    #expect(idCounts["sidebar.todos"] == 1)
    #expect((idCounts["chat.terminal"] ?? 0) <= 1, "at most 1 Terminal primary trigger in main window (got \(idCounts["chat.terminal"] ?? 0))")
    #expect(idCounts["meeting.recorder.activePill"] == nil, "active-recording pill must be absent when sidebar is visible and idle")
    #expect(idCounts["inspector.bot.edit"] == 1, "Overview identity header must host explicit Edit… button")
    #expect(!labels.contains("Live terminals"), "bottom-left sidebar Live terminals duplicate must be removed")
    #expect(!labels.contains("Show terminal in Details"), "bottom-right InfoPanel Terminal duplicate must be removed")
    #expect(!labels.contains(SimpleCopy.agentSettings), "bottom-right orphaned Bot Settings gear must be removed")

    // 2. Measure live ChromeProbes heights
    var settingsRows = 0
    var frames: [String: CGRect] = [:]
    func walkProbes(_ view: NSView) {
        if let probe = view as? ChromeProbeView, !probe.probeID.isEmpty, !probe.isHiddenOrHasHiddenAncestor {
            if probe.probeID == "sidebar_settings" { settingsRows += 1 }
            let rect = probe.convert(probe.bounds, to: host)
            if rect.width > 0 && rect.height > 0 { frames[probe.probeID] = rect }
        }
        view.subviews.forEach(walkProbes)
    }
    walkProbes(host)

    #expect(settingsRows == 1)
    let parityErrors = ChromeChecks.heightParity(["layout": frames.mapValues(ChromeGeometry.dict)])
    #expect(parityErrors.isEmpty, "height parity failures: \(parityErrors) (frames: \(frames.mapValues(\.size)))")
    if let sidebarRow = frames["sidebar_row"] {
        #expect(abs(sidebarRow.height - 36) <= 0.5, "sidebar_row should be 36pt, got \(sidebarRow.height)")
    }
}

@MainActor @Test func attentionCanvasHeaderMatchesStandard54ptChrome() async throws {
    _ = NSApplication.shared
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.sidebarHidden = true
    store.showOnlyAttention = true

    let size = NSSize(width: 820, height: 500)
    let root = WorkspaceActivityView(attentionOnly: true)
        .environmentObject(store)
        .defaultAppStorage(store.defaults)
        .frame(width: size.width, height: size.height)
    let host = NSHostingView(rootView: root)
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    host.frame = NSRect(origin: .zero, size: size)
    defer { window.contentView = nil; window.close() }

    for _ in 0..<3 { host.layoutSubtreeIfNeeded(); try await Task.sleep(for: .milliseconds(50)) }

    var frames: [String: CGRect] = [:]
    func walkProbes(_ view: NSView) {
        if let probe = view as? ChromeProbeView, !probe.probeID.isEmpty, !probe.isHiddenOrHasHiddenAncestor {
            let rect = probe.convert(probe.bounds, to: host)
            if rect.width > 0 && rect.height > 0 { frames[probe.probeID] = rect }
        }
        view.subviews.forEach(walkProbes)
    }
    walkProbes(host)

    let header = try #require(frames["chat_header"], "Needs Attention canvas must expose standard chat_header drag strip")
    #expect(abs(header.height - 54) <= 0.5, "Needs Attention header must be 54pt, got \(header.height)")
    let showSidebar = try #require(frames["show_sidebar"], "Needs Attention must show ShowSidebarItem when sidebar is hidden")
    #expect(abs(showSidebar.height - 28) <= 0.5, "show_sidebar must be 28pt, got \(showSidebar.height)")
}

@Test func coreChromeFilesContainZeroLegacyBorderedButtonStyles() throws {
    let testsDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
    let repoRoot = testsDir.deletingLastPathComponent().deletingLastPathComponent()
    let chromeFiles = [
        "Sources/AgentApp/Views/WindowChrome.swift",
        "Sources/AgentApp/Views/SidebarView.swift",
        "Sources/AgentApp/Views/ChatView.swift",
        "Sources/AgentApp/Views/GroupChatView.swift",
        "Sources/AgentApp/Views/ComposerView.swift",
        "Sources/AgentApp/Views/InfoPanel.swift",
        "Sources/AgentApp/Views/InfoPanelTabs.swift",
        "Sources/AgentApp/Views/GroupMembersView.swift",
        "Sources/AgentApp/Views/HerdrHelperViews.swift",
        "Sources/AgentApp/Views/NativeThreadOutput.swift",
        "Sources/AgentApp/Views/WorkspaceTerminals.swift",
        "Sources/AgentApp/Views/WorkspaceActivityView.swift",
        "Sources/AgentApp/MeetingRecorder/MeetingRecorderViews.swift",
    ]
    for relativePath in chromeFiles {
        let url = repoRoot.appendingPathComponent(relativePath)
        let contents = try String(contentsOf: url, encoding: .utf8)
        #expect(!contents.contains(".buttonStyle(.bordered)"), "\(relativePath) must not use legacy .buttonStyle(.bordered)")
        #expect(!contents.contains(".buttonStyle(.borderedProminent)"), "\(relativePath) must not use legacy .buttonStyle(.borderedProminent)")
    }
}

@MainActor @Test func warmPooledHeadersAlignToWindowTopEdgeWithHiddenTitlebar() async throws {
    _ = NSApplication.shared
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let alpha = Bot(name: "Alpha", title: "Engineer", backend: .mock)
    let orion = Bot(name: "Orion", title: "Reviewer", backend: .mock)
    store.bots = [alpha, orion]
    store.sidebarHidden = false
    store.showInfo = true
    store.infoTab = .overview
    store.open(alpha, remember: false)

    // 1. Direct WarmBotPool hosts in a hidden-titlebar .fullSizeContentView window:
    //    PoolableHostingView must not inherit a 28-32pt top safe-area inset from the window.
    let poolController = WarmBotPoolController()
    let poolSize = NSSize(width: 1000, height: 640)
    struct PoolHarness: View {
        @ObservedObject var store: AppStore
        let controller: WarmBotPoolController
        var body: some View {
            HStack(spacing: 0) {
                SelectionWarmChatPoolRepresentable(controller: controller, store: store, detailsVisible: store.showInfo, compact: false)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                if store.showInfo {
                    SelectionWarmInspectorPoolRepresentable(controller: controller, store: store, detailsVisible: store.showInfo)
                        .frame(width: ChromeMetrics.infoWidth.ideal)
                        .frame(maxHeight: .infinity)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .ignoresSafeArea(.container, edges: .top)
        }
    }
    let poolHost = NSHostingView(
        rootView: PoolHarness(store: store, controller: poolController)
            .environmentObject(store)
            .defaultAppStorage(store.defaults)
            .frame(width: poolSize.width, height: poolSize.height)
    )
    poolHost.safeAreaRegions = []
    let poolWindow = NSWindow(
        contentRect: NSRect(origin: .zero, size: poolSize),
        styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
        backing: .buffered,
        defer: false
    )
    poolWindow.title = AppConstants.name
    poolWindow.titleVisibility = .hidden
    poolWindow.titlebarAppearsTransparent = true
    poolWindow.isReleasedWhenClosed = false
    poolWindow.contentView = poolHost
    poolWindow.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    poolWindow.orderFrontRegardless()
    defer {
        poolController.tearDownAll()
        poolWindow.contentView = nil
        poolWindow.close()
    }

    func pump(_ window: NSWindow, _ host: NSView, iterations: Int = 6) async {
        for _ in 0..<iterations {
            host.layoutSubtreeIfNeeded()
            window.layoutIfNeeded()
            try? await Task.sleep(for: .milliseconds(50))
        }
    }

    func assertPoolTopZero(context: String, expectDetails: Bool = true) throws {
        let frames = ChromeProbes.frames(in: poolWindow)
        let chatHeader = try #require(frames["chat_header"], "\(context): chat_header missing")
        #expect(abs(chatHeader.minY) <= 0.5, "\(context): chat_header starts at y=\(chatHeader.minY), expected 0")
        #expect(abs(chatHeader.height - 54) <= 0.5, "\(context): chat_header height=\(chatHeader.height), expected 54")
        if expectDetails {
            let detailsHeader = try #require(frames["details_header"], "\(context): details_header missing")
            #expect(abs(detailsHeader.minY) <= 0.5, "\(context): details_header starts at y=\(detailsHeader.minY), expected 0")
            #expect(abs(detailsHeader.height - 54) <= 0.5, "\(context): details_header height=\(detailsHeader.height), expected 54")
        }
    }

    await pump(poolWindow, poolHost, iterations: 8)
    try assertPoolTopZero(context: "pool initial Alpha")

    store.open(orion, remember: false)
    await pump(poolWindow, poolHost)
    try assertPoolTopZero(context: "pool switched to Orion")

    store.open(alpha, remember: false)
    await pump(poolWindow, poolHost)
    try assertPoolTopZero(context: "pool switched back to Alpha")

    store.showInfo = false
    await pump(poolWindow, poolHost, iterations: 5)
    try assertPoolTopZero(context: "pool inspector hidden", expectDetails: false)

    store.showInfo = true
    await pump(poolWindow, poolHost)
    try assertPoolTopZero(context: "pool inspector reopened")

    // 2. Full ContentView in a hidden-titlebar .fullSizeContentView window:
    //    sidebar_row, chat_header, and details_header must share the exact same top edge.
    let size = NSSize(width: 1220, height: 680)
    let host = NSHostingView(
        rootView: ContentView()
            .environmentObject(store)
            .defaultAppStorage(store.defaults)
            .frame(width: size.width, height: size.height)
    )
    host.safeAreaRegions = []
    let window = NSWindow(
        contentRect: NSRect(origin: .zero, size: size),
        styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
        backing: .buffered,
        defer: false
    )
    window.title = AppConstants.name
    window.titleVisibility = .hidden
    window.titlebarAppearsTransparent = true
    window.isReleasedWhenClosed = false
    window.contentView = host
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer {
        window.contentView = nil
        window.close()
    }

    await pump(window, host, iterations: 8)
    let frames = ChromeProbes.frames(in: window)
    let sidebarRow = try #require(frames["sidebar_row"], "ContentView: sidebar_row missing")
    let chatHeader = try #require(frames["chat_header"], "ContentView: chat_header missing")
    let detailsHeader = try #require(frames["details_header"], "ContentView: details_header missing")
    #expect(abs(chatHeader.minY - sidebarRow.minY) <= 0.5, "chat_header minY=\(chatHeader.minY) must match sidebar_row minY=\(sidebarRow.minY)")
    #expect(abs(detailsHeader.minY - sidebarRow.minY) <= 0.5, "details_header minY=\(detailsHeader.minY) must match sidebar_row minY=\(sidebarRow.minY)")
    #expect(abs(chatHeader.height - 54) <= 0.5, "chat_header height=\(chatHeader.height), expected 54")
    #expect(abs(detailsHeader.height - 54) <= 0.5, "details_header height=\(detailsHeader.height), expected 54")
}
