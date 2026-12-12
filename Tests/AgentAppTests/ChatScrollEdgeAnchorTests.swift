import AppKit
import CoreGraphics
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
@Suite(.serialized)
struct ChatScrollEdgeAnchorTests {
    private final class FlippedClipView: NSClipView {
        override var isFlipped: Bool { true }
    }

    private final class FlippedDocView: NSView {
        override var isFlipped: Bool { true }
    }

    private final class RecordingProxy: ChatScrolling {
        var rowScrolls: [(UUID, UnitPoint?)] = []
        func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) {
            if let row = id as? UUID {
                rowScrolls.append((row, anchor))
            }
        }
    }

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

    private func makeRichBot(name: String, count: Int) -> Bot {
        var rows: [ChatMessage] = []
        rows.reserveCapacity(count)
        for i in 0..<count {
            let content = """
            ### \(name) message \(i)
            Detailed update **#\(i)** touching `Sources/AgentApp/Views/ChatScrollViews.swift`.

            - First observation for message \(i) with realistic wrapped text length
            - Second observation with [reference \(i)](https://example.org/msg/\(i))
            - Third observation ensuring multi-line deferred vs native text height
            """
            rows.append(ChatMessage(
                role: i.isMultiple(of: 3) ? .user : .assistant,
                content: content,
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

    private func pumpLayout(window: NSWindow, host: NSView, passes: Int = 5) async {
        for _ in 0..<passes {
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            await Task.yield()
        }
    }

    private func makeWheelEvent(deltaY: Int32, at windowPoint: NSPoint) throws -> NSEvent {
        let cgEvent = try #require(CGEvent(
            scrollWheelEvent2Source: nil,
            units: .pixel,
            wheelCount: 1,
            wheel1: deltaY,
            wheel2: 0,
            wheel3: 0
        ))
        cgEvent.setIntegerValueField(.scrollWheelEventScrollPhase, value: 2)
        cgEvent.setIntegerValueField(.scrollWheelEventMomentumPhase, value: 0)
        let mainHeight = CGDisplayBounds(CGMainDisplayID()).height
        cgEvent.location = CGPoint(x: windowPoint.x, y: mainHeight - windowPoint.y)
        return try #require(NSEvent(cgEvent: cgEvent))
    }

    /// Rebuilds the AppKit row anchor frames inside `doc` for `mountedRange` given per-row heights,
    /// supporting both flipped (`y = 0` at top) and unflipped (`y = docHeight` at top) clip/document views.
    private func layoutRows(
        order: [UUID],
        mounted: Range<Int>,
        heights: [CGFloat],
        doc: NSView,
        observer: ChatScrollObserverNSView,
        rowViews: inout [UUID: ChatRowAnchorNSView],
        registry: ChatRowRegistry,
        isFlipped: Bool,
        mountIDs: Set<UUID>? = nil,
        evictIDs: Set<UUID>? = nil
    ) {
        let totalHeight = mounted.reduce(CGFloat(0)) { $0 + heights[$1] }
        doc.frame = NSRect(x: 0, y: 0, width: doc.frame.width, height: totalHeight)
        observer.frame = doc.bounds

        // Unregister evicted rows.
        let toRemove = evictIDs ?? Set(rowViews.keys).subtracting(mounted.map { order[$0] })
        for id in toRemove {
            if let v = rowViews.removeValue(forKey: id) {
                registry.unregister(v, for: id)
                v.removeFromSuperview()
            }
        }

        // Position every mounted row (optionally delaying newly mounted rows to simulate multi-pass SwiftUI layout).
        var cursorY: CGFloat = 0
        for idx in mounted {
            let id = order[idx]
            let h = heights[idx]
            let frameY = isFlipped ? cursorY : (totalHeight - cursorY - h)
            cursorY += h
            if let mountIDs, !mountIDs.contains(id), rowViews[id] == nil {
                continue
            }
            let view: ChatRowAnchorNSView
            if let existing = rowViews[id] {
                view = existing
            } else {
                view = ChatRowAnchorNSView(frame: .zero)
                view.rowID = id
                view.registry = registry
                doc.addSubview(view)
                registry.register(view, for: id)
                rowViews[id] = view
            }
            view.frame = NSRect(x: 0, y: frameY, width: doc.frame.width, height: h)
        }
    }

    private func verifySlideUpAnchorStability(isFlipped: Bool) async throws {
        _ = NSApplication.shared
        let model = ChatScrollModel()
        let viewport = ChatViewport()
        let proxy = RecordingProxy()
        let botID = UUID()
        let count = 120
        let rows = (0..<count).map { ChatMessage(role: .assistant, content: "Message \($0)") }
        let order = rows.map(\.id)
        var heights = (0..<count).map { idx -> CGFloat in 100 + CGFloat((idx % 4) * 15) }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 500))
        if isFlipped {
            scroll.contentView = FlippedClipView(frame: scroll.bounds)
        }
        let doc: NSView = isFlipped
            ? FlippedDocView(frame: NSRect(x: 0, y: 0, width: 420, height: 3200))
            : NSView(frame: NSRect(x: 0, y: 0, width: 420, height: 3200))
        scroll.documentView = doc

        let observer = ChatScrollObserverNSView(frame: doc.bounds)
        doc.addSubview(observer)
        viewport.attach(proxy)
        viewport.attachScrollObserver(observer, scrollView: scroll)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 500),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = scroll
        defer {
            observer.tearDown()
            window.contentView = nil
            window.close()
        }

        viewport.show(botID, order: order, model: model, rows: rows)
        var rowViews: [UUID: ChatRowAnchorNSView] = [:]
        layoutRows(
            order: order,
            mounted: viewport.mountedRange,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: isFlipped
        )
        observer.syncObservation()

        // Place at bottom and settle.
        viewport.scrollGeometryChanged(source: .layout)
        try await waitUntil(timeout: .seconds(2)) { viewport.settled }
        #expect(viewport.settled)

        // Scroll up near the top of mountedRange (within prefetchMargin) and sync geometry via `.settle`
        // so we can explicitly trigger `scrollPastEdge(delta: 20)` and assert every intermediate pass.
        let initialMounted = viewport.mountedRange
        let topOffset: CGFloat = 520
        let targetOriginY = isFlipped ? topOffset : (doc.frame.height - scroll.contentView.bounds.height - topOffset)
        viewport.personScrolled(delta: 20)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: targetOriginY))
        scroll.reflectScrolledClipView(scroll.contentView)
        viewport.scrollGeometryChanged(source: .settle)

        let anchorIdx = initialMounted.lowerBound + 5
        let anchorID = order[anchorIdx]
        let minYBeforeSlide = try #require(viewport.rowRegistry.frame(for: anchorID, in: scroll.contentView)?.minY)

        // Trigger slideMountedEarlier (prepends 2 rows at top, evicts 2 rows at bottom).
        #expect(viewport.scrollPastEdge(delta: 20))
        let newMounted = viewport.mountedRange
        #expect(newMounted.lowerBound == initialMounted.lowerBound - ChatViewport.scrollMountBatch)
        #expect(viewport.pendingAnchor != nil)

        // PASS 1 (Bug #1 repro): SwiftUI shifts existing rows DOWN before the newly prepended rows finish sizing
        // AND before the evicted tail rows finish dismantling!
        layoutRows(
            order: order,
            mounted: newMounted,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: isFlipped,
            mountIDs: Set(initialMounted.map { order[$0] }), // new rows NOT mounted yet
            evictIDs: [] // evicted rows NOT dismantled yet
        )
        viewport.scrollGeometryChanged(source: .layout)

        // Also simulate a continuous user upward scroll of 24pt arriving mid-mount!
        let userScrollUp: CGFloat = 24
        scroll.adjustVerticalScroll(by: -userScrollUp)
        viewport.scrollGeometryChanged(source: .bounds)

        // PASS 2: Newly prepended rows mount AND evicted rows dismantle.
        layoutRows(
            order: order,
            mounted: newMounted,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: isFlipped
        )
        viewport.scrollGeometryChanged(source: .layout)
        #expect(viewport.pendingAnchor == nil)

        let expectedMinY = minYBeforeSlide + userScrollUp
        let minYAfterMount = try #require(viewport.rowRegistry.frame(for: anchorID, in: scroll.contentView)?.minY)
        #expect(
            abs(minYAfterMount - expectedMinY) <= 1.0,
            "isFlipped=\(isFlipped): anchor minY drifted after prepend+eviction (got \(minYAfterMount), expected \(expectedMinY))"
        )

        // PASS 3 & 4 (Bug #2 repro): DeferredRunView -> TranscriptRunView height growth above the anchor
        // across TWO subsequent layout passes (+48pt then +34pt).
        viewport.syncVisibleUpgradedRange()
        heights[newMounted.lowerBound] += 48
        layoutRows(
            order: order,
            mounted: newMounted,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: isFlipped
        )
        viewport.scrollGeometryChanged(source: .layout)

        heights[newMounted.lowerBound + 1] += 34
        layoutRows(
            order: order,
            mounted: newMounted,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: isFlipped
        )
        viewport.scrollGeometryChanged(source: .layout)

        let minYAfterUpgrade = try #require(viewport.rowRegistry.frame(for: anchorID, in: scroll.contentView)?.minY)
        #expect(
            abs(minYAfterUpgrade - expectedMinY) <= 1.0,
            "isFlipped=\(isFlipped): anchor minY drifted after multi-pass DeferredRunView->TranscriptRunView growth (got \(minYAfterUpgrade), expected \(expectedMinY))"
        )
        #expect(proxy.rowScrolls.isEmpty, "Must never fall back to proxy.scrollTo(anchor, anchor: .top) when NSScrollView is attached")
    }

    @Test func scrollingUpIntoOlderMessagesHoldsAnchorWithin1PtInFlippedClipView() async throws {
        try await verifySlideUpAnchorStability(isFlipped: true)
    }

    @Test func scrollingUpIntoOlderMessagesHoldsAnchorWithin1PtInUnflippedClipView() async throws {
        try await verifySlideUpAnchorStability(isFlipped: false)
    }

    @Test func scrollingDownIntoNewerMessagesWithTopEvictionHoldsAnchorWithin1Pt() async throws {
        _ = NSApplication.shared
        let model = ChatScrollModel()
        let viewport = ChatViewport()
        let proxy = RecordingProxy()
        let botID = UUID()
        let count = 120
        let rows = (0..<count).map { ChatMessage(role: .assistant, content: "Message \($0)") }
        let order = rows.map(\.id)
        var heights = (0..<count).map { idx -> CGFloat in 110 + CGFloat((idx % 3) * 20) }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 500))
        scroll.contentView = FlippedClipView(frame: scroll.bounds)
        let doc = FlippedDocView(frame: NSRect(x: 0, y: 0, width: 420, height: 4000))
        scroll.documentView = doc

        let observer = ChatScrollObserverNSView(frame: doc.bounds)
        doc.addSubview(observer)
        viewport.attach(proxy)
        viewport.attachScrollObserver(observer, scrollView: scroll)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 500),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = scroll
        defer {
            observer.tearDown()
            window.contentView = nil
            window.close()
        }

        // Open and jump to an earlier slice (`mountedRange = 0..<32`, with 88 unloaded newer messages below).
        viewport.show(botID, order: order, model: model, rows: rows)
        viewport.jump(to: order[10])
        var rowViews: [UUID: ChatRowAnchorNSView] = [:]
        layoutRows(
            order: order,
            mounted: viewport.mountedRange,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: true
        )
        observer.syncObservation()

        viewport.scrollGeometryChanged(source: .layout)
        await viewport.position(proxy: proxy)
        #expect(viewport.settled)
        #expect(viewport.hasMountedLater)

        // Position near the bottom of `mountedRange` without triggering prefetch during setup,
        // then explicitly trigger `scrollPastEdge(delta: -20)` to assert multi-pass top eviction.
        let initialMounted = viewport.mountedRange
        let bottomScrollY = doc.frame.height - scroll.contentView.bounds.height - 150
        scroll.contentView.postsBoundsChangedNotifications = false
        scroll.contentView.scroll(to: NSPoint(x: 0, y: bottomScrollY))
        scroll.reflectScrolledClipView(scroll.contentView)
        scroll.contentView.postsBoundsChangedNotifications = true
        viewport.scrollGeometryChanged(source: .settle)

        let anchorIdx = initialMounted.upperBound - 5
        let anchorID = order[anchorIdx]
        let minYBefore = try #require(viewport.rowRegistry.frame(for: anchorID, in: scroll.contentView)?.minY)

        // Trigger slideMountedLater (appends 2 rows at bottom, evicts 2 rows from top).
        #expect(viewport.scrollPastEdge(delta: -20))
        let newMounted = viewport.mountedRange
        #expect(newMounted.upperBound == initialMounted.upperBound + ChatViewport.scrollMountBatch)
        #expect(newMounted.lowerBound > initialMounted.lowerBound)

        // Simulate multi-pass teardown where top rows collapse BEFORE bottom rows finish sizing!
        // Make the top evicted rows taller than the appended rows so documentView shrinks.
        heights[newMounted.upperBound - 2] = 60
        heights[newMounted.upperBound - 1] = 60
        layoutRows(
            order: order,
            mounted: newMounted,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: true,
            mountIDs: Set(initialMounted.map { order[$0] }) // new bottom rows not mounted yet
        )
        viewport.scrollGeometryChanged(source: .layout)

        // Now new bottom rows finish laying out.
        layoutRows(
            order: order,
            mounted: newMounted,
            heights: heights,
            doc: doc,
            observer: observer,
            rowViews: &rowViews,
            registry: viewport.rowRegistry,
            isFlipped: true
        )
        viewport.scrollGeometryChanged(source: .layout)
        #expect(viewport.pendingAnchor == nil)

        let minYAfter = try #require(viewport.rowRegistry.frame(for: anchorID, in: scroll.contentView)?.minY)
        #expect(
            abs(minYAfter - minYBefore) <= 1.0,
            "Anchor minY teleported during downward slide with top eviction (got \(minYAfter), expected \(minYBefore))"
        )
        #expect(proxy.rowScrolls.isEmpty)
    }

    @Test func continuousMultiSlideScrollOn220MessageSwiftUITranscriptLandsSmoothlyWithoutJumping() async throws {
        _ = NSApplication.shared
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let bot = makeRichBot(name: "Jarvis", count: 220)
        store.bots = [bot]
        store.open(bot, remember: false)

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

        // Wait for initial render + opening expansion so mountedRange has its full window.
        let readyDeadline = ContinuousClock.now.advanced(by: .seconds(12))
        var resolved: (scrollView: NSScrollView, observer: ChatScrollObserverNSView, viewport: ChatViewport, selection: MessageSelection)?
        while ContinuousClock.now < readyDeadline {
            await pumpLayout(window: window, host: host)
            if let observer = findScrollObserver(in: host),
               let scrollView = observer.enclosingScrollView,
               let viewport = observer.viewport,
               let reader = findSelectionReader(in: host),
               let selection = reader.selection,
               viewport.settled,
               viewport.mountedRange.count >= ChatViewport.maxMountedWindow,
               !store.chatScroll.isExpanding(bot.id),
               let doc = scrollView.documentView,
               doc.frame.height > scrollView.contentView.bounds.height + 200 {
                resolved = (scrollView, observer, viewport, selection)
                break
            }
            try await Task.sleep(for: .milliseconds(25))
        }
        let ctx = try #require(resolved, "Timed out waiting for 220-message Jarvis transcript to settle")
        let order = bot.messages.map(\.id)
        let clipView = ctx.scrollView.contentView
        let windowPoint = ctx.scrollView.convert(NSPoint(x: ctx.scrollView.bounds.midX, y: ctx.scrollView.bounds.midY), to: nil)

        // Start a live scroll upward across multiple window slides (at least 6 slides earlier).
        let startLower = ctx.viewport.mountedRange.lowerBound
        var slidesUpObserved = 0
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: ctx.scrollView)

        for step in 0..<80 {
            let mountedBefore = ctx.viewport.mountedRange
            let firstVisibleID = ctx.viewport.rowRegistry.firstVisibleRowID(
                in: order,
                range: mountedBefore,
                clipView: clipView,
                viewportHeight: clipView.bounds.height
            )
            // Pick a visible anchor row inside the viewport (minY >= 0 when available).
            var anchorID = firstVisibleID
            if let fid = firstVisibleID,
               let fIdx = order[mountedBefore].firstIndex(of: fid),
               let fFrame = ctx.viewport.rowRegistry.frame(for: fid, in: clipView),
               fFrame.minY < 0,
               fIdx + 1 < mountedBefore.upperBound {
                anchorID = order[fIdx + 1]
            }
            let minYBefore = anchorID.flatMap { ctx.viewport.rowRegistry.frame(for: $0, in: clipView)?.minY }

            let wheelDelta: CGFloat = 140
            let event = try makeWheelEvent(deltaY: Int32(wheelDelta), at: windowPoint)
            let forwarded = ctx.selection.handle(event, in: window)
            var appliedScroll: CGFloat = 0
            if let forwarded {
                appliedScroll = ctx.scrollView.adjustVerticalScroll(by: -forwarded.scrollingDeltaY)
            }
            await pumpLayout(window: window, host: host, passes: 4)

            if ctx.viewport.mountedRange.lowerBound < mountedBefore.lowerBound {
                slidesUpObserved += 1
                if let anchorID, let minYBefore,
                   let minYAfter = ctx.viewport.rowRegistry.frame(for: anchorID, in: clipView)?.minY {
                    // Anchor should move visually downward ONLY by `-appliedScroll` (the user's wheel scroll),
                    // NOT jump by the height of the newly prepended rows!
                    let expectedMinY = minYBefore - appliedScroll
                    let drift = abs(minYAfter - expectedMinY)
                    #expect(
                        drift <= 1.0,
                        "Upward slide #\(slidesUpObserved) (step \(step)) jumped anchor by \(drift)pt (got \(minYAfter), expected \(expectedMinY))"
                    )
                }
            }
            if slidesUpObserved >= 6 { break }
        }
        #expect(slidesUpObserved >= 6, "Expected at least 6 upward mountedRange slides on 220-message chat (got \(slidesUpObserved), lowerBound \(startLower) -> \(ctx.viewport.mountedRange.lowerBound))")

        // End live scroll (triggers syncVisibleUpgradedRange DeferredRunView -> TranscriptRunView upgrade!)
        // and verify the visible anchor row holds steady after upgrading.
        let stopMounted = ctx.viewport.mountedRange
        let stopVisibleID = try #require(
            ctx.viewport.rowRegistry.firstVisibleRowID(
                in: order,
                range: stopMounted,
                clipView: clipView,
                viewportHeight: clipView.bounds.height
            )
        )
        var settleAnchorID = stopVisibleID
        if let sIdx = order[stopMounted].firstIndex(of: stopVisibleID),
           let sFrame = ctx.viewport.rowRegistry.frame(for: stopVisibleID, in: clipView),
           sFrame.minY < 0,
           sIdx + 1 < stopMounted.upperBound {
            settleAnchorID = order[sIdx + 1]
        }
        let minYBeforeUpgrade = try #require(ctx.viewport.rowRegistry.frame(for: settleAnchorID, in: clipView)?.minY)
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: ctx.scrollView)
        await pumpLayout(window: window, host: host, passes: 8)
        let minYAfterUpgrade = try #require(ctx.viewport.rowRegistry.frame(for: settleAnchorID, in: clipView)?.minY)
        #expect(
            abs(minYAfterUpgrade - minYBeforeUpgrade) <= 1.0,
            "Post-scroll DeferredRunView->TranscriptRunView upgrade shifted anchor by \(abs(minYAfterUpgrade - minYBeforeUpgrade))pt"
        )

        // Now reverse direction and scroll DOWN across multiple mountedRange slides (top eviction + bottom append).
        var slidesDownObserved = 0
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: ctx.scrollView)
        for step in 0..<80 {
            let mountedBefore = ctx.viewport.mountedRange
            let firstVisibleID = ctx.viewport.rowRegistry.firstVisibleRowID(
                in: order,
                range: mountedBefore,
                clipView: clipView,
                viewportHeight: clipView.bounds.height
            )
            var anchorID = firstVisibleID
            if let fid = firstVisibleID,
               let fIdx = order[mountedBefore].firstIndex(of: fid),
               let fFrame = ctx.viewport.rowRegistry.frame(for: fid, in: clipView),
               fFrame.minY < 0,
               fIdx + 1 < mountedBefore.upperBound {
                anchorID = order[fIdx + 1]
            }
            let minYBefore = anchorID.flatMap { ctx.viewport.rowRegistry.frame(for: $0, in: clipView)?.minY }

            let wheelDelta: CGFloat = -140
            let event = try makeWheelEvent(deltaY: Int32(wheelDelta), at: windowPoint)
            let forwarded = ctx.selection.handle(event, in: window)
            var appliedScroll: CGFloat = 0
            if let forwarded {
                appliedScroll = ctx.scrollView.adjustVerticalScroll(by: -forwarded.scrollingDeltaY)
            }
            await pumpLayout(window: window, host: host, passes: 4)

            if ctx.viewport.mountedRange.upperBound > mountedBefore.upperBound {
                slidesDownObserved += 1
                if let anchorID, let minYBefore,
                   let minYAfter = ctx.viewport.rowRegistry.frame(for: anchorID, in: clipView)?.minY {
                    let expectedMinY = minYBefore - appliedScroll
                    let drift = abs(minYAfter - expectedMinY)
                    #expect(
                        drift <= 1.0,
                        "Downward slide #\(slidesDownObserved) (step \(step)) jumped anchor by \(drift)pt (got \(minYAfter), expected \(expectedMinY))"
                    )
                }
            }
            if slidesDownObserved >= 4 { break }
        }
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: ctx.scrollView)
        #expect(slidesDownObserved >= 4, "Expected at least 4 downward mountedRange slides (got \(slidesDownObserved))")
    }
}
