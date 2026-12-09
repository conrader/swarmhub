import AppKit
import Foundation
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
struct UIClickErrorLoggerTests {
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

    private func makeMouseEvent(
        type: NSEvent.EventType,
        location: NSPoint,
        window: NSWindow,
        modifiers: NSEvent.ModifierFlags = [],
        clickCount: Int = 1
    ) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(
            with: type,
            location: location,
            modifierFlags: modifiers,
            timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: clickCount,
            pressure: type == .leftMouseUp ? 0 : 1
        ))
    }

    // MARK: 1. Window-wide click & dead-click detection

    @Test func windowWideInteractiveClickWithoutActionLogsDeadClickAndWithActionDoesNot() async throws {
        _ = NSApplication.shared
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ui-click-dead-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let logURL = dir.appendingPathComponent("ui-diagnostics.log")
        let diagnostics = UIClickDiagnostics(fileURL: logURL, maxFileBytes: 64 * 1024, deadClickDelayMs: 40)
        diagnostics.ignorePressedMouseButtonsForTesting = true
        diagnostics.ignoreGlobalAppWindowsForTesting = true

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 600, height: 500),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.title = AppConstants.name
        window.isReleasedWhenClosed = false
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        defer {
            window.contentView = nil
            window.close()
        }

        let content = NSView(frame: NSRect(x: 0, y: 0, width: 600, height: 500))
        // Place button far below the top 60pt header strip (y = 80 => yFromTop = 420) to prove window-wide auditing.
        let button = NSButton(title: "Approve", target: nil, action: nil)
        button.setAccessibilityIdentifier("card.approve")
        button.frame = NSRect(x: 200, y: 80, width: 100, height: 28)
        content.addSubview(button)
        window.contentView = content
        window.orderFrontRegardless()

        let clickPt = button.convert(NSPoint(x: 50, y: 14), to: nil)

        func waitForDeadClick() async -> UIClickDiagnostics.Entry? {
            for _ in 0..<40 {
                if let entry = diagnostics.recent.last(where: { $0.kind == "dead_click" }) {
                    return entry
                }
                try? await Task.sleep(for: .milliseconds(15))
            }
            return diagnostics.recent.last(where: { $0.kind == "dead_click" })
        }

        // Case A: Interactive click completes (mouseDown + mouseUp) with NO action -> logs `click` + `dead_click`.
        let downA = try makeMouseEvent(type: .leftMouseDown, location: clickPt, window: window)
        let upA = try makeMouseEvent(type: .leftMouseUp, location: clickPt, window: window)
        diagnostics.auditMouseEvent(downA, in: window)
        diagnostics.auditMouseEvent(upA, in: window)

        let deadA = try #require(await waitForDeadClick())
        #expect(deadA.fields["mouse_up_received"] == "true")
        #expect(deadA.fields["ax_role"] == "AXButton")
        #expect(deadA.fields["ax_label"] == "Approve")
        #expect(deadA.fields["ax_identifier"] == "card.approve")
        #expect(deadA.fields["hit_chain"]?.contains("NSButton") == true)
        #expect(deadA.fields["window_size"] != nil)

        // Case B: Interactive click bumps `recordUIAction` -> logs `click` + `ui_action`, NO new `dead_click`.
        diagnostics.clearRecentForTesting()
        let downB = try makeMouseEvent(type: .leftMouseDown, location: clickPt, window: window)
        let upB = try makeMouseEvent(type: .leftMouseUp, location: clickPt, window: window)
        diagnostics.auditMouseEvent(downB, in: window)
        diagnostics.recordUIAction(action: "approve_card", source: "unit_test", target: "card.approve")
        diagnostics.auditMouseEvent(upB, in: window)
        try await Task.sleep(for: .milliseconds(90))

        #expect(diagnostics.recent.contains(where: { $0.kind == "click" }))
        #expect(diagnostics.recent.contains(where: { $0.kind == "ui_action" }))
        #expect(!diagnostics.recent.contains(where: { $0.kind == "dead_click" }))

        // Case C: mouseUp swallowed by monitor -> `dead_click` records `mouse_up_received == "false"` and `swallowed_by`.
        diagnostics.clearRecentForTesting()
        let downC = try makeMouseEvent(type: .leftMouseDown, location: clickPt, window: window)
        diagnostics.auditMouseEvent(downC, in: window)
        diagnostics.recordSwallowedClick(
            monitor: "MessageSelection",
            eventType: "leftMouseUp",
            location: clickPt,
            hitView: button,
            modifiers: [],
            reason: "characters_tracking_end"
        )
        let deadC = try #require(await waitForDeadClick())
        #expect(deadC.fields["mouse_up_received"] == "false")
        #expect(deadC.fields["swallowed_by"] == "MessageSelection:characters_tracking_end")
    }

    @Test func rapidInteractiveAndNonInteractiveClicksDoNotDropEarlierDeadClick() async throws {
        _ = NSApplication.shared
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ui-click-rapid-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let logURL = dir.appendingPathComponent("ui-diagnostics.log")
        let diagnostics = UIClickDiagnostics(fileURL: logURL, maxFileBytes: 64 * 1024, deadClickDelayMs: 60)
        diagnostics.ignorePressedMouseButtonsForTesting = true
        diagnostics.ignoreGlobalAppWindowsForTesting = true

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 600, height: 500),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.title = AppConstants.name
        window.isReleasedWhenClosed = false
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        defer {
            window.contentView = nil
            window.close()
        }

        let content = NSView(frame: NSRect(x: 0, y: 0, width: 600, height: 500))
        let firstButton = NSButton(title: "First", target: nil, action: nil)
        firstButton.setAccessibilityIdentifier("card.first")
        firstButton.frame = NSRect(x: 100, y: 80, width: 100, height: 28)
        let secondButton = NSButton(title: "Second", target: nil, action: nil)
        secondButton.setAccessibilityIdentifier("card.second")
        secondButton.frame = NSRect(x: 250, y: 80, width: 100, height: 28)
        content.addSubview(firstButton)
        content.addSubview(secondButton)
        window.contentView = content
        window.orderFrontRegardless()

        let firstPt = firstButton.convert(NSPoint(x: 50, y: 14), to: nil)
        let secondPt = secondButton.convert(NSPoint(x: 50, y: 14), to: nil)
        let blankPt = NSPoint(x: 30, y: 30)

        // Two rapid interactive clicks followed immediately by a non-interactive blank click within the delay window.
        diagnostics.auditMouseEvent(try makeMouseEvent(type: .leftMouseDown, location: firstPt, window: window), in: window)
        diagnostics.auditMouseEvent(try makeMouseEvent(type: .leftMouseUp, location: firstPt, window: window), in: window)
        diagnostics.auditMouseEvent(try makeMouseEvent(type: .leftMouseDown, location: secondPt, window: window), in: window)
        diagnostics.auditMouseEvent(try makeMouseEvent(type: .leftMouseUp, location: secondPt, window: window), in: window)
        diagnostics.auditMouseEvent(try makeMouseEvent(type: .leftMouseDown, location: blankPt, window: window), in: window)
        diagnostics.auditMouseEvent(try makeMouseEvent(type: .leftMouseUp, location: blankPt, window: window), in: window)

        var deadClicks: [UIClickDiagnostics.Entry] = []
        for _ in 0..<40 {
            deadClicks = diagnostics.recent.filter { $0.kind == "dead_click" }
            if deadClicks.count >= 2 { break }
            try? await Task.sleep(for: .milliseconds(15))
        }

        #expect(deadClicks.count == 2)
        #expect(deadClicks.contains(where: { $0.fields["ax_identifier"] == "card.first" }))
        #expect(deadClicks.contains(where: { $0.fields["ax_identifier"] == "card.second" }))
    }

    // MARK: 2. Session start, dropped actions, silent ui_error, redaction, JSONL schema & 2 MiB rotation

    @Test func loggerRecordsSessionStartDroppedActionsSilentErrorsRedactsSecretsAndRotates() throws {
        #expect(UIClickDiagnostics.defaultMaxFileBytes == 2 * 1024 * 1024)

        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ui-error-logger-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let logURL = dir.appendingPathComponent("ui-diagnostics.log")
        let rotatedURL = dir.appendingPathComponent("ui-diagnostics.log.1")
        let maxBytes = 2048
        let diagnostics = UIClickDiagnostics(fileURL: logURL, maxFileBytes: maxBytes)
        let botID = UUID()

        diagnostics.recordSessionStart(buildInfo: AppBuildInfo(version: "0.8.178", build: "212", sourceSHA: "abcdef1234567890", dirty: false))
        diagnostics.recordActionDropped(
            action: "composer_send",
            source: "chat_composer",
            reason: "open_conversation_mismatch",
            botID: botID,
            botName: "Orion"
        )
        let syntheticBearer = "Bearer " + "supersecretvalue1234567890"
        let syntheticApiKey = ["sk", "ant", "abcdefghijklmnopqrstuvwx"].joined(separator: "-")
        diagnostics.recordUIError(
            domain: "ci_review",
            error: "Authorization failed: \(syntheticBearer) and \(syntheticApiKey)",
            action: "mark_ci_reviewed",
            botID: botID,
            botName: "Orion",
            userVisible: false
        )
        diagnostics.flush()

        let raw = try String(contentsOf: logURL, encoding: .utf8)
        let lines = raw.split(separator: "\n")
        #expect(lines.count == 3)
        let decoder = JSONDecoder()
        let entries = try lines.map { try decoder.decode(UIClickDiagnostics.Entry.self, from: Data($0.utf8)) }
        #expect(entries.map(\.kind) == ["session_start", "action_dropped", "ui_error"])
        #expect(entries[0].fields["app_version"] == "0.8.178")
        #expect(entries[0].fields["build"] == "212:abcdef123456")
        #expect(entries[0].fields["log_path"] == logURL.path)
        #expect(entries[1].fields["reason"] == "open_conversation_mismatch")
        #expect(entries[2].fields["user_visible"] == "false")
        let loggedError = try #require(entries[2].fields["error"])
        #expect(!loggedError.contains("supersecretvalue1234567890"))
        #expect(!loggedError.contains(syntheticApiKey))
        #expect(loggedError.contains("[REDACTED]"))

        // Trigger size-capped rotation and verify active + .1 stay bounded.
        for idx in 0..<45 {
            diagnostics.recordUIError(
                domain: "rotation_test",
                error: "Synthetic silent interface error #\(idx) for rotation verification",
                action: "click_test",
                userVisible: false
            )
        }
        diagnostics.flush()

        let activeSize = try FileManager.default.attributesOfItem(atPath: logURL.path)[.size] as? Int ?? 0
        let rotatedSize = try FileManager.default.attributesOfItem(atPath: rotatedURL.path)[.size] as? Int ?? 0
        #expect(activeSize > 0 && activeSize <= maxBytes)
        #expect(rotatedSize > 0 && rotatedSize <= maxBytes)
        #expect(activeSize + rotatedSize <= maxBytes * 2)
    }

    // MARK: 3. Root-cause fix #1: Inspector stays active after docked terminal opens and closes

    @Test func inspectorReattachesCleanlyAfterDockedTerminalClosesWithoutBotSwitch() async throws {
        _ = NSApplication.shared
        let alpha = Bot(name: "Alpha", backend: .mock)
        let store = makeStore(bots: [alpha])
        store.showInfo = true
        store.open(alpha, remember: false)

        let host = NSHostingView(
            rootView: ContentView()
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
                .frame(width: 1120, height: 700)
        )
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1120, height: 700),
            styleMask: [.titled, .closable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        window.title = AppConstants.name
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        defer {
            window.contentView = nil
            window.close()
        }

        func pump(_ n: Int = 6) async {
            for _ in 0..<n {
                window.displayIfNeeded()
                window.contentView?.layoutSubtreeIfNeeded()
                CATransaction.flush()
                try? await Task.sleep(for: .milliseconds(25))
            }
        }

        func findInspectorContainer(in root: NSView) -> WarmPoolContainerNSView? {
            if let container = root as? WarmPoolContainerNSView, container.kind == .inspector {
                return container
            }
            for child in root.subviews {
                if let found = findInspectorContainer(in: child) { return found }
            }
            return nil
        }

        await pump(8)
        let contentView = try #require(window.contentView)
        let inspectorBefore = try #require(findInspectorContainer(in: contentView))
        #expect(!inspectorBefore.isHidden)

        // Open docked terminal (sets isBotInspectorActive = false -> WarmBotPool hides inspectorContainer).
        let server = store.herdrServer(for: alpha)
        let ref = HerdrClient.AgentRef(address: "s1:w1.p1", createdMs: 1)
        store.inspectorTerminal = TerminalBrowserRequest(server: server, target: LiveTerminal(agent: ref, title: alpha.name))
        await pump(6)
        #expect(inspectorBefore.isHidden)

        // Close docked terminal while staying on Alpha (no bot switch!): inspector must unhide & become active again!
        store.inspectorTerminal = nil
        await pump(8)
        let inspectorAfter = try #require(findInspectorContainer(in: contentView))
        #expect(!inspectorAfter.isHidden, "Inspector container must unhide cleanly when docked terminal closes without requiring a bot switch")
        let visibleSlots = inspectorAfter.subviews.filter { !$0.isHidden }
        #expect(visibleSlots.count == 1)
    }

    // MARK: 4. Root-cause fix #2: WindowDragView defers to registered interactive ChromeProbe even without NSControl

    @Test func windowDragViewDefersHitTestToInteractiveChromeProbeWithoutNSControl() {
        _ = NSApplication.shared
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 500, height: 300),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        defer {
            window.contentView = nil
            window.close()
        }

        let container = NSView(frame: NSRect(x: 0, y: 0, width: 500, height: 300))
        // Pure SwiftUI-style non-NSControl view backing a registered interactive button probe.
        let probeHost = NSView(frame: NSRect(x: 380, y: 256, width: 84, height: 28))
        let probeView = ChromeProbeView(frame: probeHost.bounds)
        probeHost.addSubview(probeView)
        let dragView = WindowDragView(frame: NSRect(x: 0, y: 246, width: 500, height: 54))
        container.addSubview(probeHost)
        container.addSubview(dragView)
        window.contentView = container
        probeView.probeID = "show_details"

        // Hit over the pure-SwiftUI button probe must NOT be captured by WindowDragView.
        let overProbe = container.hitTest(NSPoint(x: 422, y: 270))
        #expect(overProbe !== dragView, "WindowDragView must defer to registered interactive button probes even when there is no NSControl")

        // Blank space in the header must still hit WindowDragView.
        let overBlank = container.hitTest(NSPoint(x: 150, y: 270))
        #expect(overBlank === dragView)
    }

    // MARK: 5. Root-cause fix #3: MessageSelection ignores overlays above transcript and interactive buttons inside it

    @Test func messageSelectionDoesNotInterceptOverlayClicksOrHijackResponderOnTranscriptButton() throws {
        _ = NSApplication.shared
        let selection = MessageSelection()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        defer {
            window.contentView = nil
            window.close()
        }

        let content = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 260))
        let doc = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 260))
        let reader = MessageSelectionReader(frame: doc.bounds)
        reader.selection = selection
        doc.addSubview(reader)

        // Custom non-NSControl view exposing AXButton role (simulating a SwiftUI custom ButtonStyle inside a transcript row).
        final class FakeSwiftUIButtonView: NSView {
            override func accessibilityRole() -> NSAccessibility.Role? { .button }
            override func accessibilityTitle() -> String? { "Choice A" }
            override func isAccessibilityElement() -> Bool { true }
        }
        let swiftUIButton = FakeSwiftUIButtonView(frame: NSRect(x: 20, y: 20, width: 120, height: 30))
        doc.addSubview(swiftUIButton)

        scroll.documentView = doc
        content.addSubview(scroll)

        // Full-window overlay sitting above the transcript scroll view (like BrowserBoxExpandedOverlay).
        let overlay = NSView(frame: NSRect(x: 200, y: 0, width: 200, height: 260))
        content.addSubview(overlay)

        window.contentView = content
        selection.reader = reader

        let row = ChatMessage(role: .assistant, content: "Pick an option")
        selection.show(rows: [row], conversation: UUID(), body: { $0.content }) {
            CopiedMessage(author: "Orion", date: $0.createdAt, text: $0.content)
        }
        selection.place(row.id, reader.bounds)

        // 1. Plain click on pure-SwiftUI AXButton inside transcript must NOT hijack firstResponder to `reader`.
        window.makeFirstResponder(nil)
        let btnPt = swiftUIButton.convert(NSPoint(x: 60, y: 15), to: nil)
        let btnDown = try makeMouseEvent(type: .leftMouseDown, location: btnPt, window: window)
        #expect(selection.handle(btnDown, in: window) === btnDown)
        #expect(window.firstResponder !== reader, "MessageSelection must not hijack firstResponder when clicking a SwiftUI AXButton in the transcript")

        // 2. Cmd-click over an overlay covering the transcript must pass through (never select underlying row).
        let overlayPt = overlay.convert(NSPoint(x: 100, y: 100), to: nil)
        let cmdOverlayDown = try makeMouseEvent(type: .leftMouseDown, location: overlayPt, window: window, modifiers: .command)
        #expect(selection.handle(cmdOverlayDown, in: window) === cmdOverlayDown)
        #expect(!selection.isSelected(row.id))
    }

    // MARK: 6. Root-cause fix #4: Frozen/hidden PoolableHostingView refuses hitTest and active slot moves to front

    @Test func frozenPoolableHostingViewRefusesHitTestAndActiveSlotMovesToFront() {
        let container = WarmPoolContainerNSView(kind: .chat)
        container.frame = NSRect(x: 0, y: 0, width: 500, height: 400)

        let hostA = PoolableHostingView(botID: UUID(), kind: .chat, rootView: AnyView(Color.clear))
        hostA.frame = container.bounds
        let hostB = PoolableHostingView(botID: UUID(), kind: .chat, rootView: AnyView(Color.clear))
        hostB.frame = container.bounds

        container.addSubview(hostA)
        container.addSubview(hostB)

        // Freeze hostB (even if isHidden were momentarily false, hitTest must refuse it without log spam).
        UIClickDiagnostics.shared.clearRecentForTesting()
        hostB.isSlotFrozen = true
        hostB.isHidden = false
        let directHit = hostB.hitTest(NSPoint(x: 250, y: 200))
        #expect(directHit == nil, "Frozen PoolableHostingView.hitTest must return nil")
        let hit = container.hitTest(NSPoint(x: 250, y: 200))
        #expect(hit !== hostB, "Frozen PoolableHostingView must never absorb hits")
        #expect(
            !UIClickDiagnostics.shared.recent.contains(where: { $0.fields["anomaly"] == "hit_test_on_frozen_or_hidden_slot" }),
            "hitTest on frozen/hidden PoolableHostingView must not emit pointer-move log spam"
        )

        // Bringing hostA to front reorders subviews in place.
        container.bringToFront(hostA)
        #expect(container.subviews.last === hostA)
    }
}
