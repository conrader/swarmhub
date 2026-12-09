import AppKit
import CoreGraphics
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
struct ChatScrollPoolSwitchTests {
    private struct PoolChatHarness: View {
        let controller: WarmBotPoolController
        let store: AppStore

        var body: some View {
            SelectionWarmChatPoolRepresentable(controller: controller, store: store)
                .environment(\.storeRelay, store.sharedRelay)
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
                .frame(width: 900, height: 640)
        }
    }

    private func makeRichBot(name: String, count: Int = 40) -> Bot {
        var rows: [ChatMessage] = []
        for i in 0..<count {
            rows.append(ChatMessage(
                role: i.isMultiple(of: 3) ? .user : .assistant,
                content: """
                Message \(i) for \(name):
                Line 1 of transcript content to ensure generous scrollable height.
                Line 2 of transcript content with additional detail for layout.
                Line 3 of transcript content so every row occupies multiple lines.
                """,
                replyToID: rows.last?.id,
                turnState: .finished
            ))
        }
        return Bot(name: name, backend: .mock, messages: rows)
    }

    private func findScrollObserver(in root: NSView) -> ChatScrollObserverNSView? {
        if let observer = root as? ChatScrollObserverNSView, !observer.isHiddenOrHasHiddenAncestor {
            return observer
        }
        for subview in root.subviews {
            if let found = findScrollObserver(in: subview) { return found }
        }
        return nil
    }

    private func findSelectionReader(in root: NSView) -> MessageSelectionReader? {
        if let reader = root as? MessageSelectionReader, !reader.isHiddenOrHasHiddenAncestor {
            return reader
        }
        for subview in root.subviews {
            if let found = findSelectionReader(in: subview) { return found }
        }
        return nil
    }

    private func pumpLayout(window: NSWindow, host: NSView) async {
        for _ in 0..<4 {
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            await Task.yield()
        }
    }

    private func waitUntilReady(
        window: NSWindow,
        host: NSView
    ) async throws -> (scrollView: NSScrollView, observer: ChatScrollObserverNSView, viewport: ChatViewport, selection: MessageSelection) {
        let deadline = ContinuousClock.now.advanced(by: .seconds(10))
        while ContinuousClock.now < deadline {
            await pumpLayout(window: window, host: host)
            if let observer = findScrollObserver(in: host),
               let scrollView = observer.enclosingScrollView,
               let viewport = observer.viewport,
               let reader = findSelectionReader(in: host),
               let selection = reader.selection,
               let doc = scrollView.documentView,
               doc.frame.height > scrollView.contentView.bounds.height + 100 {
                return (scrollView, observer, viewport, selection)
            }
            try await Task.sleep(for: .milliseconds(25))
        }
        Issue.record("Timed out waiting for pooled chat scroll view to lay out")
        throw CancellationError()
    }

    private func makeWheelEvent(
        deltaY: Int32,
        at windowPoint: NSPoint,
        phaseValue: Int64 = 2,
        momentumPhaseValue: Int64 = 0
    ) throws -> NSEvent {
        let cgEvent = try #require(CGEvent(
            scrollWheelEvent2Source: nil,
            units: .pixel,
            wheelCount: 1,
            wheel1: deltaY,
            wheel2: 0,
            wheel3: 0
        ))
        cgEvent.setIntegerValueField(.scrollWheelEventScrollPhase, value: phaseValue)
        cgEvent.setIntegerValueField(.scrollWheelEventMomentumPhase, value: momentumPhaseValue)
        // `NSEvent(cgEvent:)` has windowNumber == 0, so `locationInWindow` equals AppKit global display coordinates
        // derived from Quartz top-left `cg.location`, regardless of `window.frame.origin`.
        let mainHeight = CGDisplayBounds(CGMainDisplayID()).height
        cgEvent.location = CGPoint(x: windowPoint.x, y: mainHeight - windowPoint.y)
        return try #require(NSEvent(cgEvent: cgEvent))
    }

    private func scrollWithWheel(
        deltaY: Int32,
        scrollView: NSScrollView,
        selection: MessageSelection,
        window: NSWindow,
        momentumPhaseValue: Int64 = 0
    ) throws -> Bool {
        let windowPoint = scrollView.convert(NSPoint(x: scrollView.bounds.midX, y: scrollView.bounds.midY), to: nil)
        let wheel = try makeWheelEvent(
            deltaY: deltaY,
            at: windowPoint,
            phaseValue: momentumPhaseValue == 0 ? 2 : 0,
            momentumPhaseValue: momentumPhaseValue
        )
        let before = scrollView.contentView.bounds.origin.y
        let forwarded = try #require(selection.handle(wheel, in: window), "Expected scrollWheel event not to be swallowed")
        // Apply the forwarded wheel delta to the NSScrollView clip view (offscreen windows have no VBL for AppKit's
        // smooth-scroll timer), which also fires `boundsDidChangeNotification` through `ChatScrollObserverNSView`.
        scrollView.scrollWheel(with: forwarded)
        scrollView.adjustVerticalScroll(by: -forwarded.scrollingDeltaY)
        let after = scrollView.contentView.bounds.origin.y
        return abs(after - before) > 0.5
    }

    @Test func pooledScrollStateResetsOnSwitchAndAllowsScrollingOnReturn() async throws {
        _ = NSApplication.shared
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let botA = makeRichBot(name: "Alpha")
        let botB = makeRichBot(name: "Beta")
        store.bots = [botA, botB]
        store.open(botA, remember: false)

        let controller = WarmBotPoolController()
        let host = NSHostingView(rootView: PoolChatHarness(controller: controller, store: store))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 900, height: 640),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        defer {
            controller.tearDownAll()
            window.contentView = nil
            window.close()
        }

        let slotA = try await waitUntilReady(window: window, host: host)

        // Repeat A -> B -> A -> B -> A, switching away mid-live-scroll WITHOUT didEndLiveScrollNotification.
        for cycle in 0..<3 {
            // Scroll Bot A upward and leave live scroll active (simulating switch mid-gesture/momentum).
            NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: slotA.scrollView)
            #expect(slotA.viewport.inLiveScroll)
            #expect(slotA.viewport.isActivelyScrolling)

            let movedA = try scrollWithWheel(deltaY: 60, scrollView: slotA.scrollView, selection: slotA.selection, window: window)
            #expect(movedA, "Expected Bot A to scroll on cycle \(cycle)")

            // Switch to Bot B WITHOUT posting didEndLiveScrollNotification!
            store.open(botB, remember: false)
            let slotB = try await waitUntilReady(window: window, host: host)

            // Verify Bot A's transient scroll state was cleanly reset upon pool deactivation.
            #expect(!controller.isChatActive(botA.id))
            #expect(!slotA.viewport.inLiveScroll)
            #expect(!slotA.viewport.isActivelyScrolling)
            #expect(!slotA.viewport.rowRegistry.isActivelyScrolling)
            #expect(slotA.viewport.pendingAnchor == nil)

            // Scroll Bot B as well.
            NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: slotB.scrollView)
            let movedB = try scrollWithWheel(deltaY: 50, scrollView: slotB.scrollView, selection: slotB.selection, window: window)
            #expect(movedB, "Expected Bot B to scroll on cycle \(cycle)")

            // Switch back to Bot A WITHOUT posting didEndLiveScrollNotification on Bot B.
            store.open(botA, remember: false)
            _ = try await waitUntilReady(window: window, host: host)
            #expect(!slotB.viewport.inLiveScroll)
            #expect(!slotB.viewport.isActivelyScrolling)
            #expect(slotB.viewport.pendingAnchor == nil)

            // Verify Bot A can still be scrolled with real wheel events (including momentum) after returning.
            let movedBackA = try scrollWithWheel(deltaY: 45, scrollView: slotA.scrollView, selection: slotA.selection, window: window)
            #expect(movedBackA, "Expected Bot A clip origin to change after returning on cycle \(cycle)")
            let movedMomentumA = try scrollWithWheel(deltaY: 20, scrollView: slotA.scrollView, selection: slotA.selection, window: window, momentumPhaseValue: 2)
            #expect(movedMomentumA, "Expected Bot A momentum wheel event not to be swallowed after returning on cycle \(cycle)")
        }
    }

    @Test func setPoolActiveFalseClearsLiveScrollAndPendingAnchorDirectly() {
        let model = ChatScrollModel()
        let viewport = ChatViewport()
        let bot = UUID()
        let rows = (0..<80).map { i in
            ChatMessage(role: .assistant, content: "Row \(i) content")
        }
        viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)
        viewport.liveScrollBegan()
        #expect(viewport.inLiveScroll)
        #expect(viewport.isActivelyScrolling)
        #expect(viewport.rowRegistry.isActivelyScrolling)

        viewport.setPoolActive(false)
        #expect(!viewport.inLiveScroll)
        #expect(!viewport.isActivelyScrolling)
        #expect(!viewport.rowRegistry.isActivelyScrolling)
        #expect(viewport.pendingAnchor == nil)
        #expect(!viewport.shouldSuppressMomentum(delta: 20, isMomentum: true))
    }

    @Test func immediateReactivateCancellingDemoteTaskUnfreezesBeforeSyncAndClearsStalePendingAnchor() async throws {
        _ = NSApplication.shared
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let botA = makeRichBot(name: "RunStage", count: 40)
        let botB = makeRichBot(name: "PeerBot", count: 40)
        store.bots = [botA, botB]
        store.open(botA, remember: false)

        let controller = WarmBotPoolController()
        let host = NSHostingView(rootView: PoolChatHarness(controller: controller, store: store))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 900, height: 640),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        defer {
            controller.tearDownAll()
            window.contentView = nil
            window.close()
        }

        let slotA = try await waitUntilReady(window: window, host: host)
        // Let opening expansion mount > hiddenDemoteTailWindow rows so demoteForHiddenPool creates a pendingAnchor.
        let expandDeadline = ContinuousClock.now.advanced(by: .seconds(5))
        while slotA.viewport.mountedRange.count <= ChatViewport.hiddenDemoteTailWindow, ContinuousClock.now < expandDeadline {
            await pumpLayout(window: window, host: host)
            try await Task.sleep(for: .milliseconds(25))
        }
        #expect(slotA.viewport.mountedRange.count > ChatViewport.hiddenDemoteTailWindow)

        let poolHostA = try #require(
            sequence(first: slotA.scrollView as NSView, next: \.superview).first { $0 is PoolableHostingView } as? PoolableHostingView
        )
        #expect(!poolHostA.isSlotFrozen)

        // Deactivate Bot A (sets pendingAnchor + spawns demoteTask + freezes poolHostA), then IMMEDIATELY
        // reactivate Bot A on the same turn BEFORE demoteTask can flush!
        store.open(botB, remember: false)
        #expect(poolHostA.isSlotFrozen, "Deactivating A should freeze its hosting view")
        #expect(!slotA.selection.isPoolActive, "Deactivating A must synchronously deactivate its MessageSelection")
        #expect(slotA.viewport.pendingAnchor != nil, "Hidden demote of >12 rows records a pendingAnchor while demoteTask is pending")

        // Immediately return to Bot A (cancelling demoteTask).
        store.open(botA, remember: false)
        #expect(!poolHostA.isSlotFrozen, "Reactivating A must unfreeze host before viewport sync")
        #expect(slotA.selection.isPoolActive, "Reactivating A must synchronously reactivate its MessageSelection")
        #expect(slotA.viewport.pendingAnchor == nil, "Reactivating A must clear stale pendingAnchor from cancelled demoteTask")

        await pumpLayout(window: window, host: host)

        // Verify upward scrolling (both normal and momentum) works immediately with no lockup.
        let movedUp = try scrollWithWheel(deltaY: 50, scrollView: slotA.scrollView, selection: slotA.selection, window: window)
        #expect(movedUp, "Expected immediate upward scroll after cancelled demoteTask")
        let movedMomentum = try scrollWithWheel(deltaY: 24, scrollView: slotA.scrollView, selection: slotA.selection, window: window, momentumPhaseValue: 2)
        #expect(movedMomentum, "Expected upward momentum not to be suppressed after cancelled demoteTask")
    }
}
