import AppKit
import Foundation
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
struct DeadClickAndUIClickDiagnosticsTests {
    private func makeStore(bots: [Bot]) -> AppStore {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.bots = bots
        return store
    }

    private func findPoolableHost(in root: NSView) -> PoolableHostingView? {
        if let host = root as? PoolableHostingView, !host.isHiddenOrHasHiddenAncestor {
            return host
        }
        for subview in root.subviews {
            if let found = findPoolableHost(in: subview) { return found }
        }
        return nil
    }

    private func pump(_ window: NSWindow, iterations: Int = 6) async {
        for _ in 0..<iterations {
            window.displayIfNeeded()
            window.contentView?.layoutSubtreeIfNeeded()
            CATransaction.flush()
            try? await Task.sleep(for: .milliseconds(25))
        }
    }

    // MARK: 1. Details toggle across wide, medium, compact, stale env, and collapsed split states

    @Test func detailsToggleWorksReliablyAcrossWarmBotSwitchCompactAndCollapsedStates() throws {
        let alpha = Bot(name: "Alpha", backend: .mock)
        let orion = Bot(name: "Orion", backend: .mock)
        let store = makeStore(bots: [alpha, orion])
        store.open(orion, remember: false)

        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent("ui-diag-toggle-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let diagnostics = UIClickDiagnostics(fileURL: tempDir.appendingPathComponent("ui-diagnostics.log"))

        // 1. Medium window (950 pt) with default nil choice: showsInfo is false.
        // Even if a warm-pooled SwiftUI closure carried stale fallbackVisible == true, clicking Details MUST open it!
        store.inspectorVisibilityChoice = nil
        #expect(!store.showsInfo(at: 950))
        store.toggleDetails(
            source: "show_details_button",
            windowWidth: 950,
            fallbackCompact: false,
            fallbackVisible: true,
            bot: orion,
            diagnostics: diagnostics
        )
        #expect(store.showsInfo(at: 950))
        #expect(store.showInfo == true)
        #expect(diagnostics.recent.last?.fields["stale_env_mismatch"] == "true")
        #expect(diagnostics.recent.last?.fields["no_op"] == nil)

        // 2. Clicking again at 950 pt closes Details cleanly.
        store.toggleDetails(source: "show_details_button", windowWidth: 950, bot: orion, diagnostics: diagnostics)
        #expect(!store.showsInfo(at: 950))
        #expect(store.showInfo == false)

        // 3. Compact window (800 pt) even with stale fallbackCompact == false & fallbackVisible == true:
        // must open compactPane = .details on the very first click!
        store.compactPane = nil
        store.toggleDetails(
            source: "show_details_button",
            windowWidth: 800,
            fallbackCompact: false,
            fallbackVisible: true,
            bot: orion,
            diagnostics: diagnostics
        )
        #expect(store.compactPane == .details)
        #expect(store.showsInfo(at: 800))

        // Clicking again in compact mode closes it.
        store.toggleDetails(source: "show_details_button", windowWidth: 800, bot: orion, diagnostics: diagnostics)
        #expect(store.compactPane == nil)
        #expect(!store.showsInfo(at: 800))

        // 4. Collapsed split pane while showInfo == true: clicking Details must restore it rather than closing!
        store.showInfo = true
        store.isInspectorCollapsedInSplit = true
        store.lastObservedInspectorWidth = 0
        let genBefore = store.inspectorRestoreGeneration
        store.toggleDetails(source: "show_details_button", windowWidth: 1120, bot: orion, diagnostics: diagnostics)
        #expect(store.showInfo == true)
        #expect(!store.isInspectorCollapsedInSplit)
        #expect(store.inspectorRestoreGeneration == genBefore &+ 1)
        #expect(diagnostics.recent.last?.fields["note"] == "restored_collapsed_inspector")
    }

    // MARK: 2. WarmBotPool inspector lifecycle across hide + bot switch + reopen

    @Test func warmBotPoolSetInspectorVisibleFalseStopsOffscreenInspectorActivationOnBotSwitch() {
        let alpha = Bot(name: "Alpha", backend: .mock)
        let orion = Bot(name: "Orion", backend: .mock)
        let store = makeStore(bots: [alpha, orion])
        store.open(alpha, remember: false)

        let controller = WarmBotPoolController()
        let env = EnvironmentValues()
        controller.chatContainer.frame = NSRect(x: 0, y: 0, width: 700, height: 600)
        controller.inspectorContainer.frame = NSRect(x: 0, y: 0, width: 280, height: 600)

        controller.driveChatFromSelection(store: store, env: env)
        controller.driveInspectorFromSelection(detailsVisible: true, store: store, env: env)
        #expect(controller.activeInspectorBotID == alpha.id)
        #expect(controller.isInspectorActive(alpha.id))
        #expect(!controller.inspectorContainer.isHidden)

        // Close Details (mirrors ContentView.onChange(of: botInspectorVisible)).
        controller.setInspectorVisible(false)
        #expect(controller.activeInspectorBotID == nil)
        #expect(!controller.isInspectorActive(alpha.id))
        #expect(controller.inspectorContainer.isHidden)

        // Switch to Orion while Details is closed: inspector MUST stay inactive & hidden!
        store.open(orion, remember: false)
        #expect(controller.activeChatBotID == orion.id)
        #expect(controller.activeInspectorBotID == nil)
        #expect(!controller.isInspectorActive(orion.id))
        #expect(controller.inspectorContainer.isHidden)

        // Now user clicks Details on Orion: inspector must activate & reveal cleanly on first attempt.
        controller.driveInspectorFromSelection(detailsVisible: true, store: store, env: env)
        #expect(controller.activeInspectorBotID == orion.id)
        #expect(controller.isInspectorActive(orion.id))
        #expect(!controller.inspectorContainer.isHidden)
        controller.tearDownAll()
    }

    // MARK: 3. Live ContentView + WarmBotPool Details button hit-testing & first-mouse click

    @Test func warmPooledDetailsButtonTogglesInspectorAndIsNotBlockedByWindowDragStrip() async throws {
        _ = NSApplication.shared
        let alpha = Bot(name: "Alpha", backend: .mock)
        let orion = Bot(name: "Orion", backend: .mock)
        let store = makeStore(bots: [alpha, orion])
        store.showInfo = false
        store.open(alpha, remember: false)

        let host = NSHostingView(
            rootView: ContentView()
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
                .frame(width: 1120, height: 700)
        )
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1120, height: 700),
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

        await pump(window, iterations: 8)
        // Warm-switch Alpha -> Orion -> Alpha -> Orion to exercise warm pool reuse.
        store.open(orion, remember: false)
        await pump(window, iterations: 6)
        store.open(alpha, remember: false)
        await pump(window, iterations: 6)
        store.open(orion, remember: false)
        await pump(window, iterations: 8)

        let contentView = try #require(window.contentView)

        // Probe must resolve to the currently visible warm-pooled bot's show_details button.
        let frames = ChromeProbes.frames(in: window)
        let detailsFrame = try #require(
            frames["show_details"],
            "ChromeProbes should track visible show_details across warm switches"
        )
        #expect(detailsFrame.width > 0 && detailsFrame.height > 0)

        // Hit-test across top, middle, and bottom of the Details button in the theme frame:
        // neither WindowDragView nor system titlebar chrome may intercept clicks on it.
        let themeFrame = try #require(contentView.superview)
        for fraction in [0.25, 0.5, 0.75] {
            let windowPt = NSPoint(
                x: detailsFrame.midX,
                y: window.frame.height - (detailsFrame.minY + detailsFrame.height * fraction)
            )
            let hit = themeFrame.hitTest(windowPt)
            #expect(hit != nil)
            #expect(!(hit is WindowDragView), "WindowDragView must not intercept Details button at fraction \(fraction)")
            if let hit {
                let className = NSStringFromClass(type(of: hit))
                #expect(!className.contains("Titlebar"), "System titlebar must not block Details button (\(className))")
            }
        }

        // First-mouse click in the header must be accepted even when the window is inactive.
        if let poolHost = findPoolableHost(in: contentView) {
            let buttonCenterInWindow = NSPoint(
                x: detailsFrame.midX,
                y: window.frame.height - detailsFrame.midY
            )
            let clickEvent = try #require(NSEvent.mouseEvent(
                with: .leftMouseDown,
                location: buttonCenterInWindow,
                modifierFlags: [],
                timestamp: 0,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 0,
                clickCount: 1,
                pressure: 1
            ))
            #expect(poolHost.acceptsFirstMouse(for: clickEvent))
        }

        // Clicking Details on Orion via real window mouse events toggles store.showInfo cleanly on the first click, and back off.
        let centerInWindow = NSPoint(
            x: detailsFrame.midX,
            y: window.frame.height - detailsFrame.midY
        )
        func sendClick(at point: NSPoint) throws {
            let down = try #require(NSEvent.mouseEvent(
                with: .leftMouseDown,
                location: point,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 1,
                clickCount: 1,
                pressure: 1
            ))
            let up = try #require(NSEvent.mouseEvent(
                with: .leftMouseUp,
                location: point,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 2,
                clickCount: 1,
                pressure: 0
            ))
            window.sendEvent(down)
            window.sendEvent(up)
        }

        #expect(store.showInfo == false)
        try sendClick(at: centerInWindow)
        await pump(window, iterations: 6)
        #expect(store.showInfo == true)

        let updatedFrame = try #require(ChromeProbes.frames(in: window)["show_details"])
        try sendClick(at: NSPoint(x: updatedFrame.midX, y: window.frame.height - updatedFrame.midY))
        await pump(window, iterations: 6)
        #expect(store.showInfo == false)
    }

    // MARK: 4. WindowDragView never shadows a sibling NSControl

    @Test func windowDragViewNeverShadowsSiblingNSControl() {
        let container = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 54))
        let button = NSButton(title: "Details", target: nil, action: nil)
        button.frame = NSRect(x: 310, y: 15, width: 72, height: 24)
        let dragView = WindowDragView(frame: container.bounds)
        // Worst-case subview ordering: dragView added AFTER (above) the button.
        container.addSubview(button)
        container.addSubview(dragView)

        let overButton = container.hitTest(NSPoint(x: 346, y: 27))
        #expect(overButton === button, "WindowDragView must defer hitTest to overlapping sibling NSControl")

        let overBlank = container.hitTest(NSPoint(x: 150, y: 27))
        #expect(overBlank === dragView, "Blank header space must still hit WindowDragView")
    }

    // MARK: 5. MessageSelection never swallows header NSButton clicks when tracking is stuck or hover is stale

    @Test func messageSelectionNeverSwallowsDetailsButtonClickWhenTrackingStuckOrHoverStale() throws {
        _ = NSApplication.shared
        let selection = MessageSelection()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
            styleMask: [.borderless],
            backing: .buffered,
            defer: true
        )
        window.isReleasedWhenClosed = false
        defer {
            window.contentView = nil
            window.close()
        }

        let content = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        let headerButton = NSButton(title: "Details", target: nil, action: nil)
        headerButton.frame = NSRect(x: 300, y: 260, width: 80, height: 24)
        content.addSubview(headerButton)

        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 240))
        let doc = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 240))
        let reader = MessageSelectionReader(frame: doc.bounds)
        reader.selection = selection
        doc.addSubview(reader)

        let row = ChatMessage(role: .assistant, content: "Transcript text")
        selection.show(rows: [row], conversation: UUID(), body: { $0.content }) {
            CopiedMessage(author: "Orion", date: $0.createdAt, text: $0.content)
        }
        let run = TranscriptTextView(frame: NSRect(x: 10, y: 10, width: 200, height: 24))
        run.string = row.content
        run.row = .message(row.id)
        run.selection = selection.characters
        selection.characters.attach(run)
        doc.addSubview(run)
        scroll.documentView = doc
        content.addSubview(scroll)
        window.contentView = content
        selection.reader = reader
        selection.place(row.id, reader.bounds)

        // Start character tracking inside transcript, then simulate a lost mouse-up (dragged out / switched apps)
        // AND a stale SwiftUI onHover flag (`inTranscript == true`).
        let textPoint = run.convert(NSPoint(x: 8, y: 12), to: nil)
        let textDown = try #require(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: textPoint,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 0,
            clickCount: 1,
            pressure: 1
        ))
        run.mouseDown(with: textDown)
        selection.hoverTranscript(true)
        #expect(selection.characters.tracking)

        // Now click the header "Details" NSButton!
        let buttonPoint = headerButton.convert(NSPoint(x: 40, y: 12), to: nil)
        let buttonDown = try #require(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: buttonPoint,
            modifierFlags: [],
            timestamp: 1,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: 1,
            pressure: 1
        ))
        let buttonUp = try #require(NSEvent.mouseEvent(
            with: .leftMouseUp,
            location: buttonPoint,
            modifierFlags: [],
            timestamp: 2,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 2,
            clickCount: 1,
            pressure: 0
        ))

        // Neither mouseDown nor mouseUp on the header NSButton may be swallowed!
        #expect(selection.handle(buttonDown, in: window) === buttonDown)
        #expect(!selection.characters.tracking, "leftMouseDown must reset stale character tracking before NSButton exemption")
        #expect(selection.handle(buttonUp, in: window) === buttonUp, "leftMouseUp on Details button must never be swallowed")

        // Even with stale hoverTranscript(true), Cmd-click or Shift-click on the header button must pass through.
        selection.hoverTranscript(true)
        let cmdHeaderDown = try #require(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: buttonPoint,
            modifierFlags: .command,
            timestamp: 3,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 3,
            clickCount: 1,
            pressure: 1
        ))
        #expect(selection.handle(cmdHeaderDown, in: window) === cmdHeaderDown)

        // Hidden/inactive warm-pooled MessageSelection monitor must never intercept clicks.
        selection.setPoolActive(false)
        let cmdTextDown = try #require(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: textPoint,
            modifierFlags: .command,
            timestamp: 4,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 4,
            clickCount: 1,
            pressure: 1
        ))
        #expect(selection.handle(cmdTextDown, in: window) === cmdTextDown)
    }

    // MARK: 6. UIClickDiagnostics records events cleanly and enforces bounded rotated size

    @Test func uiClickDiagnosticsRecordsEventsAndCapsFileSize() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ui-diag-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let logURL = dir.appendingPathComponent("ui-diagnostics.log")
        let rotatedURL = dir.appendingPathComponent("ui-diagnostics.log.1")
        let maxBytes = 2048
        let diagnostics = UIClickDiagnostics(fileURL: logURL, maxFileBytes: maxBytes)

        let botID = UUID()
        diagnostics.recordChromeAction(
            action: "toggle_details",
            source: "show_details_button",
            botID: botID,
            botName: "Orion",
            beforeVisible: false,
            afterVisible: true,
            showInfo: true,
            compact: false,
            compactPane: "none",
            windowWidth: 1120,
            inspectorWidth: 280,
            inspectorCollapsed: false
        )
        diagnostics.recordSwallowedClick(
            monitor: "MessageSelection",
            eventType: "leftMouseDown",
            location: NSPoint(x: 420, y: 24),
            hitView: nil,
            modifiers: [.command],
            reason: "cmd_toggle_row"
        )
        diagnostics.recordDragStripClick(
            decision: "drag",
            location: NSPoint(x: 500, y: 670),
            yFromTop: 30,
            systemZone: 28,
            clickCount: 1,
            overlappedProbe: "show_details"
        )
        diagnostics.recordWarmPoolAnomaly("unhidden_inactive_chat_slot", details: ["bot_id": botID.uuidString])
        diagnostics.flush()

        let raw = try String(contentsOf: logURL, encoding: .utf8)
        let lines = raw.split(separator: "\n")
        #expect(lines.count == 4)
        let decoder = JSONDecoder()
        let entries = try lines.map { try decoder.decode(UIClickDiagnostics.Entry.self, from: Data($0.utf8)) }
        #expect(entries.map(\.kind) == ["chrome_action", "swallowed_click", "drag_strip_click", "warm_pool_anomaly"])
        #expect(entries[0].fields["bot_name"] == "Orion")
        #expect(entries[0].fields["before_visible"] == "false")
        #expect(entries[0].fields["after_visible"] == "true")
        #expect(entries[1].fields["reason"] == "cmd_toggle_row")
        #expect(entries[2].fields["overlapped_probe"] == "show_details")

        // Write enough entries to trigger size-capped rotation and confirm bounded disk usage.
        for idx in 0..<40 {
            diagnostics.recordChromeAction(
                action: "toggle_details",
                source: "stress_\(idx)",
                botID: botID,
                botName: "Orion",
                beforeVisible: idx.isMultiple(of: 2),
                afterVisible: !idx.isMultiple(of: 2),
                windowWidth: 1120
            )
        }
        diagnostics.flush()

        let activeSize = try FileManager.default.attributesOfItem(atPath: logURL.path)[.size] as? Int ?? 0
        let rotatedSize = try FileManager.default.attributesOfItem(atPath: rotatedURL.path)[.size] as? Int ?? 0
        #expect(activeSize > 0 && activeSize <= maxBytes)
        #expect(rotatedSize > 0 && rotatedSize <= maxBytes)
        #expect(activeSize + rotatedSize <= maxBytes * 2)
    }
}
