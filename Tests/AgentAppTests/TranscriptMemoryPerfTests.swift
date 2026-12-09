import AppKit
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
@Suite(.serialized)
struct TranscriptMemoryPerfTests {
    private final class FlippedDocView: NSView {
        override var isFlipped: Bool { true }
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
            ## \(name) Update \(i)
            Completed check **#\(i)** across `Sources/AgentApp/Views`.

            - Bullet one for row \(i)
            - Bullet two with [link \(i)](https://example.org/\(i))
            - Bullet three verifying layout

            | Col A | Col B |
            | --- | --- |
            | Val \(i) | OK |
            """
            rows.append(ChatMessage(
                role: i.isMultiple(of: 4) ? .user : .assistant,
                content: content,
                replyToID: rows.last?.id,
                turnState: .finished
            ))
        }
        return Bot(name: name, backend: .mock, messages: rows)
    }

    private func allTranscriptTextViews(in root: NSView, includeHidden: Bool = true) -> [TranscriptTextView] {
        if !includeHidden && root.isHidden { return [] }
        var found: [TranscriptTextView] = []
        if let tv = root as? TranscriptTextView { found.append(tv) }
        for child in root.subviews {
            found.append(contentsOf: allTranscriptTextViews(in: child, includeHidden: includeHidden))
        }
        return found
    }

    private func findScrollObserver(in root: NSView, includeHidden: Bool = false) -> ChatScrollObserverNSView? {
        if !includeHidden && root.isHidden { return nil }
        if let observer = root as? ChatScrollObserverNSView { return observer }
        for child in root.subviews {
            if let found = findScrollObserver(in: child, includeHidden: includeHidden) { return found }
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

    @Test func viewportUpgradesOnlyVisibleRowsPlusBufferAndDemotesOffscreenRows() throws {
        _ = NSApplication.shared
        let model = ChatScrollModel()
        let viewport = ChatViewport()
        let botID = UUID()
        let rows = (0..<120).map { i in
            ChatMessage(role: .assistant, content: "Row \(i) body text")
        }
        let order = rows.map(\.id)

        let rowHeight: CGFloat = 100
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 400))
        let doc = FlippedDocView(frame: NSRect(x: 0, y: 0, width: 420, height: CGFloat(rows.count) * rowHeight))
        scroll.documentView = doc

        let observer = ChatScrollObserverNSView(frame: doc.bounds)
        doc.addSubview(observer)
        viewport.attachScrollObserver(observer, scrollView: scroll)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 400),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = scroll
        defer {
            window.contentView = nil
            window.close()
        }

        viewport.show(botID, order: order, model: model, rows: rows)
        #expect(viewport.mountedRange.count <= ChatViewport.maxMountedWindow)
        #expect(ChatViewport.maxMountedWindow <= 32)

        // Mount anchor views for every row in mountedRange (88..<120) at 100pt intervals.
        let mounted = viewport.mountedRange
        for idx in mounted {
            let anchor = ChatRowAnchorNSView(frame: NSRect(x: 0, y: CGFloat(idx - mounted.lowerBound) * rowHeight, width: 420, height: rowHeight))
            anchor.rowID = order[idx]
            anchor.registry = viewport.rowRegistry
            doc.addSubview(anchor)
            viewport.rowRegistry.register(anchor, for: order[idx])
        }

        // Scroll to the top of mountedRange (rows 88..91 visible in 400pt viewport).
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 0))
        scroll.reflectScrolledClipView(scroll.contentView)
        viewport.syncVisibleUpgradedRange()

        let expectedTopLower = mounted.lowerBound
        let expectedTopUpper = min(mounted.upperBound, mounted.lowerBound + 4 + ChatViewport.visibleUpgradeBuffer)
        #expect(viewport.upgradedRange == expectedTopLower..<expectedTopUpper)
        #expect(viewport.deferNonTailTextViews)
        #expect(!viewport.isTextViewDeferred(at: mounted.lowerBound, id: order[mounted.lowerBound], lastShownIndex: order.count - 1))
        // Far offscreen mounted rows remain deferred (never upgraded eagerly).
        let farIndex = mounted.lowerBound + 20
        #expect(viewport.isTextViewDeferred(at: farIndex, id: order[farIndex], lastShownIndex: order.count - 1))

        // Click-to-upgrade immediately upgrades a deferred row on demand.
        #expect(viewport.isRowDeferred(order[farIndex]))
        #expect(viewport.upgradeRowForInteraction(order[farIndex]))
        #expect(!viewport.isRowDeferred(order[farIndex]))

        // Scroll to rows +16..+19 visible -> previously upgraded top rows must demote back to deferred.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 16 * rowHeight))
        scroll.reflectScrolledClipView(scroll.contentView)
        viewport.syncVisibleUpgradedRange()

        #expect(viewport.isTextViewDeferred(at: mounted.lowerBound, id: order[mounted.lowerBound], lastShownIndex: order.count - 1))
        #expect(!viewport.isTextViewDeferred(at: mounted.lowerBound + 16, id: order[mounted.lowerBound + 16], lastShownIndex: order.count - 1))
        #expect(viewport.upgradedRange.count <= 4 + ChatViewport.visibleUpgradeBuffer * 2)
    }

    @Test func warmBotPoolDemotesHiddenSlotsToZeroTextViewsAndRestoresOnReveal() async throws {
        _ = NSApplication.shared
        #expect(WarmBotPoolController.capacity == 5)

        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let botA = makeRichBot(name: "Alpha", count: 60)
        let botB = makeRichBot(name: "Beta", count: 60)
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

        // Wait for Bot A to mount and finish post-switch opening expansion.
        let deadlineA = ContinuousClock.now.advanced(by: .seconds(10))
        while ContinuousClock.now < deadlineA {
            await pumpLayout(window: window, host: host)
            if let obs = findScrollObserver(in: host),
               let vp = obs.viewport,
               vp.mountedRange.count >= min(botA.messages.count, ChatViewport.maxMountedWindow),
               !store.chatScroll.isExpanding(botA.id) {
                break
            }
            try await Task.sleep(for: .milliseconds(25))
        }

        let obsA = try #require(findScrollObserver(in: host))
        let vpA = try #require(obsA.viewport)
        let slotAHost = try #require(controller.chatContainer.subviews.first { !$0.isHidden })

        // Active slot must cap mountedRange at maxMountedWindow and keep offscreen rows deferred.
        #expect(vpA.mountedRange.count <= ChatViewport.maxMountedWindow)
        #expect(vpA.deferNonTailTextViews)
        #expect(vpA.upgradedRange.count < vpA.mountedRange.count)
        let activeTextViewsA = allTranscriptTextViews(in: slotAHost, includeHidden: true)
        #expect(!activeTextViewsA.isEmpty)
        let upgradedRowIDsA = Set(activeTextViewsA.compactMap(\.row))
        #expect(upgradedRowIDsA.count < vpA.mountedRange.count,
                "Only visible + buffer rows should allocate TranscriptTextViews (got \(upgradedRowIDsA.count) rows of \(vpA.mountedRange.count))")

        // Switch to Bot B -> Bot A becomes hidden and MUST demote to compact tail + 0 TranscriptTextViews.
        store.open(botB, remember: false)
        await pumpLayout(window: window, host: host)

        #expect(!controller.isChatActive(botA.id))
        #expect(slotAHost.isHidden)
        #expect(vpA.mountedRange.count <= ChatViewport.hiddenDemoteTailWindow)
        #expect(vpA.deferNonTailTextViews)
        #expect(vpA.upgradedRange.isEmpty)
        let hiddenTextViewsA = allTranscriptTextViews(in: slotAHost, includeHidden: true)
        #expect(hiddenTextViewsA.isEmpty, "Hidden WarmBotPool slot must demote to 0 TranscriptTextViews (found \(hiddenTextViewsA.count))")

        // Switch back to Bot A -> visible tail immediately restores TranscriptTextViews.
        store.open(botA, remember: false)
        let deadlineReturn = ContinuousClock.now.advanced(by: .seconds(5))
        var restored = false
        while ContinuousClock.now < deadlineReturn {
            await pumpLayout(window: window, host: host)
            let restoredViews = allTranscriptTextViews(in: slotAHost, includeHidden: false)
            if restoredViews.contains(where: { $0.row == .message(botA.messages.last!.id) }) {
                restored = true
                break
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(restored, "Returning to a demoted warm bot must immediately restore visible tail TranscriptTextViews")
    }

    @Test func renderedReplyAndUserTextLRUCachesBoundRetentionAndPromoteOnHit() {
        // 1. Direct LRU semantics test (capacity, recency promotion, eviction, removal).
        let lru = MessageRenderLRU<Int>(capacity: 3)
        let o1 = NSObject(), o2 = NSObject(), o3 = NSObject(), o4 = NSObject()
        let k1 = ObjectIdentifier(o1), k2 = ObjectIdentifier(o2), k3 = ObjectIdentifier(o3), k4 = ObjectIdentifier(o4)
        lru.set(1, for: k1)
        lru.set(2, for: k2)
        lru.set(3, for: k3)
        #expect(lru.count == 3)
        // Promote k1 to MRU; k2 is now LRU.
        #expect(lru.get(for: k1) == 1)
        lru.set(4, for: k4)
        #expect(lru.count == 3)
        #expect(lru.contains(k1))
        #expect(!lru.contains(k2), "Least recently used entry must be evicted")
        #expect(lru.contains(k3))
        #expect(lru.contains(k4))
        lru.remove(for: k3)
        #expect(lru.count == 2)
        #expect(!lru.contains(k3))

        // 2. ChatMessage.renderedReplyCache and userTextCache bounded at renderCacheCapacity (180).
        ChatMessage.renderedReplyCache.removeAll()
        ChatMessage.userTextCache.removeAll()
        defer {
            ChatMessage.renderedReplyCache.removeAll()
            ChatMessage.userTextCache.removeAll()
        }

        let cap = ChatMessage.renderCacheCapacity
        #expect(cap == 180)
        let total = cap + 70
        let replies = (0..<total).map { ChatMessage(role: .assistant, content: "Reply **#\($0)** with `code`") }
        let prompts = (0..<total).map { ChatMessage(role: .user, content: "Prompt #\($0)") }

        // Fill to capacity first, then touch index 0 so it becomes MRU and survives eviction.
        for i in 0..<cap {
            _ = replies[i].replyLayout
            _ = prompts[i].userText
        }
        #expect(ChatMessage.renderedReplyCache.count == cap)
        #expect(ChatMessage.userTextCache.count == cap)

        _ = replies[0].replyLayout
        _ = prompts[0].userText

        // Overflow by 70 more messages -> cache size stays strictly capped at 180, index 0 survives, index 1 is evicted.
        for i in cap..<total {
            _ = replies[i].replyLayout
            _ = prompts[i].userText
        }
        #expect(ChatMessage.renderedReplyCache.count == cap)
        #expect(ChatMessage.userTextCache.count == cap)
        #expect(ChatMessage.renderedReplyCache.contains(ObjectIdentifier(replies[0])))
        #expect(!ChatMessage.renderedReplyCache.contains(ObjectIdentifier(replies[1])))
        #expect(ChatMessage.userTextCache.contains(ObjectIdentifier(prompts[0])))
        #expect(!ChatMessage.userTextCache.contains(ObjectIdentifier(prompts[1])))

        // Mutating content drops the cached entry.
        replies[0].content = "Updated reply"
        #expect(!ChatMessage.renderedReplyCache.contains(ObjectIdentifier(replies[0])))

        // Deallocating a message cleans up its cache entry.
        var tempID: ObjectIdentifier?
        do {
            let transient = ChatMessage(role: .assistant, content: "Transient message")
            _ = transient.replyLayout
            tempID = ObjectIdentifier(transient)
            #expect(ChatMessage.renderedReplyCache.contains(tempID!))
        }
        #expect(!ChatMessage.renderedReplyCache.contains(tempID!))
    }

    @Test func messageRenderLRUDoesNotRetainCycleOnRemoveAllOrDeinit() {
        final class CachedBox {
            let label: Int
            init(_ label: Int) { self.label = label }
        }

        // 1. removeAll() must immediately release all cached objects (no prev/next retain cycle).
        let lru = MessageRenderLRU<CachedBox>(capacity: 8)
        weak var weakFirst: CachedBox?
        weak var weakMiddle: CachedBox?
        weak var weakLast: CachedBox?
        do {
            let boxes = (0..<5).map { CachedBox($0) }
            for box in boxes {
                lru.set(box, for: ObjectIdentifier(box))
            }
            weakFirst = boxes[0]
            weakMiddle = boxes[2]
            weakLast = boxes[4]
        }
        #expect(lru.count == 5)
        #expect(weakFirst != nil && weakMiddle != nil && weakLast != nil)

        lru.removeAll()
        #expect(lru.count == 0)
        #expect(weakFirst == nil, "removeAll() must break node links and release head/tail cached values")
        #expect(weakMiddle == nil, "removeAll() must release interior cached values")
        #expect(weakLast == nil, "removeAll() must release most-recently-used cached values")

        // 2. Deallocating the LRU itself must immediately release all cached objects.
        weak var deinitFirst: CachedBox?
        weak var deinitMiddle: CachedBox?
        weak var deinitLast: CachedBox?
        do {
            let transientLRU = MessageRenderLRU<CachedBox>(capacity: 8)
            let boxes = (0..<5).map { CachedBox($0) }
            for box in boxes {
                transientLRU.set(box, for: ObjectIdentifier(box))
            }
            deinitFirst = boxes[0]
            deinitMiddle = boxes[2]
            deinitLast = boxes[4]
            #expect(transientLRU.count == 5)
        }
        #expect(deinitFirst == nil, "Deallocating MessageRenderLRU must release oldest cached value")
        #expect(deinitMiddle == nil, "Deallocating MessageRenderLRU must release interior cached value")
        #expect(deinitLast == nil, "Deallocating MessageRenderLRU must release newest cached value")
    }

    @Test func heavyOpeningClampsUpgradedRangeInsideMountedRange() {
        let model = ChatScrollModel()
        let viewport = ChatViewport()
        let botID = UUID()
        let heavyBody = String(repeating: "Heavy markdown payload line for transcript perf check. ", count: 8)
        let rows = (0..<80).map { i in
            ChatMessage(role: .assistant, content: "Row \(i): \(heavyBody)")
        }
        let order = rows.map(\.id)

        // Seed a remembered earlier buffer to exercise restoredOpeningRange on heavy opening.
        model.rememberBuffer(botID, firstID: order[0], count: 60)

        viewport.show(botID, order: order, model: model, rows: rows)

        #expect(viewport.deferNonTailTextViews)
        #expect(viewport.mountedRange.count > 1)
        #expect(viewport.upgradedRange == (viewport.mountedRange.upperBound - 1)..<viewport.mountedRange.upperBound)
        #expect(viewport.upgradedRange.lowerBound >= viewport.mountedRange.lowerBound)
        #expect(viewport.upgradedRange.upperBound <= viewport.mountedRange.upperBound)
    }
}
