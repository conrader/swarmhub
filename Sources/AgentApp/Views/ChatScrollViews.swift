import AppKit
import QuartzCore
import SwiftUI

/// Size the rows around the destination before scrolling. A lazy stack estimates the height
/// of unmeasured rich-text rows, which can leave a restored offset outside the actual rows.
/// A chat opens in place: its page is mounted and scrolled to its destination before the first frame is drawn.
@MainActor final class ChatViewport: ObservableObject {
    static let pageSize = 120
    static let maxWindowSize = 360
    static let loadBatch = 80
    static let minOpeningRows = 60
    static let initialTailMin = 3
    static let initialTailCap = 5
    static let openingExpandBatch = 4
    static let openingUpgradeBatch = 4
    static let scrollMountBatch = 2
    static let maxMountedWindow = 32
    static let minMountedKeepBeyondViewport = 10
    static let visibleUpgradeBuffer = 2
    static let hiddenDemoteTailWindow = 12
    static let minKeepBeyondViewport = 120
    /// Upper bound on older-history page fetches when locating a target message so pagination never loops infinitely.
    static let maxTargetPaginationPages = 20
    typealias OlderHistoryPageLoader = @MainActor (_ conversation: UUID, _ pageIndex: Int) async -> Bool
    nonisolated static let bottomTolerance: CGFloat = 12
    static func prefetchMargin(for viewportHeight: CGFloat) -> CGFloat {
        max(viewportHeight * 1.5, 1000)
    }

    struct PendingAnchor {
        let rowID: UUID
        var oldMinY: CGFloat
        /// A newly mounted row whose presence in `frames.rows` proves the updated range has laid out.
        let expectedRowID: UUID
        /// All newly mounted rows in this batch whose layout completion we wait for in AppKit mode.
        let expectedRowIDs: [UUID]
        /// An evicted row (when trimming beyond `maxWindowSize`) whose absence confirms old rows left layout.
        let evictedRowID: UUID?
        /// All evicted rows in this batch whose teardown we wait for in AppKit mode.
        let evictedRowIDs: [UUID]
        /// Last observed clip-view vertical coordinate (`minY` if flipped, `-maxY` if unflipped)
        /// so user scroll deltas update `oldMinY` without reading layout-shifted row frames.
        var lastClipCoord: CGFloat? = nil
        /// Last observed document-view height to distinguish AppKit shrink-clamping from user scroll.
        var lastDocHeight: CGFloat? = nil
        /// Cumulative compensation applied across incremental layout passes for this operation.
        var appliedDelta: CGFloat = 0
        let createdAt: Date = .now

        init(
            rowID: UUID,
            oldMinY: CGFloat,
            expectedRowID: UUID,
            expectedRowIDs: [UUID] = [],
            evictedRowID: UUID? = nil,
            evictedRowIDs: [UUID] = [],
            lastClipCoord: CGFloat? = nil,
            lastDocHeight: CGFloat? = nil,
            appliedDelta: CGFloat = 0
        ) {
            self.rowID = rowID
            self.oldMinY = oldMinY
            self.expectedRowID = expectedRowID
            self.expectedRowIDs = expectedRowIDs
            self.evictedRowID = evictedRowID
            self.evictedRowIDs = evictedRowIDs
            self.lastClipCoord = lastClipCoord
            self.lastDocHeight = lastDocHeight
            self.appliedDelta = appliedDelta
        }
    }

    struct SettlingAnchor {
        let rowID: UUID
        var targetMinY: CGFloat
        var lastClipCoord: CGFloat
        var lastDocHeight: CGFloat
        var appliedDelta: CGFloat
        var expiresAt: Date
    }
    private static let pendingAnchorTimeout: TimeInterval = 1.5
    private static let settlingAnchorDuration: TimeInterval = 0.45

    struct PositionKey: Equatable {
        let id: UUID
        let revision: Int
    }

    enum Destination: Equatable { case latest, row(UUID, UnitPoint), archive(String) }
    private(set) var archivePage: GrokHistoryPage?
    private(set) var revision = 0
    private(set) var destination: Destination = .latest
    private(set) var range = 0..<0
    /// Synchronous first-frame slice (`range` tail when opening at `.latest`, expanding smoothly to `range` right after).
    private(set) var mountedRange = 0..<0
    /// True during the first frame(s) of switching to a non-trivial chat or while fast-scrolling offscreen
    /// batches so newly mounted offscreen rows render lightweight text until scroll settles.
    @Published private(set) var deferNonTailTextViews = false
    /// Contiguous mounted slice whose rows already use full interactive `TranscriptTextView`s.
    private(set) var upgradedRange: Range<Int> = 0..<0
    /// The most recent anchor-preservation vertical delta (in viewport points), exposed for tests.
    private(set) var lastCompensationDelta: CGFloat = 0
    /// True while a smooth prepend/append is waiting for its newly mounted rows to measure and settle.
    var isPrefetchPending: Bool {
        guard let pending = pendingAnchor else { return false }
        return Date.now.timeIntervalSince(pending.createdAt) <= Self.pendingAnchorTimeout
    }
    private struct ScrollMetrics {
        var start: CGFloat = 0
        var bottom: CGFloat = 0
        var height: CGFloat = 0
        var hasSample = false

        func tailMovedOutOfView(since old: Self) -> Bool {
            guard hasSample, old.hasSample, height > 0, old.height > 0,
                  bottom > height + ChatViewport.bottomTolerance else { return false }
            return bottom - start > old.bottom - old.start + 0.5 || height < old.height - 0.5
        }
    }

    enum ScrollGeometrySource {
        case bounds
        case layout
        case deferredLayout
        case settle
    }

    let rowRegistry = ChatRowRegistry()
    private(set) var isActivelyScrolling = false
    private(set) var inLiveScroll = false
    private var conversation: UUID?
    private var historyRevision: Int?
    private var shownCountForArrived: Int?
    private var walkthroughStart: UUID?
    private var order: [UUID] = []
    private var shownRows: [ChatMessage] = []
    private var openingExpandTask: Task<Void, Never>?
    private var openingExpandToken = 0
    private(set) var isPoolActive = true
    private var interactionUpgradedIDs: Set<UUID> = []
    private var needsOpen = true
    /// The opening page is sized from estimated row heights; if the rows turn out shorter, it grows (rarely).
    private var fitting = false
    private(set) var settled = false
    private var waitingForRow: UUID?
    /// The revision whose destination is already scrolled to, in the layout that measured it.
    private var placed: Int?
    private(set) var pendingAnchor: PendingAnchor?
    private(set) var settlingAnchor: SettlingAnchor?
    private var settlingAnchorCleanupTask: Task<Void, Never>?
    private var proxy: (any ChatScrolling)?
    private weak var scrollAdjuster: (any ChatScrollOffsetAdjusting)?
    private weak var scrollObserver: ChatScrollObserverNSView?
    private weak var observedScrollView: NSScrollView?
    private var visible = ChatVisibleRows()
    private var metrics = ScrollMetrics()
    private weak var model: ChatScrollModel?
    /// A text selection held the view at the last measure.
    private var holds = false
    private var isAdjustingScroll = false
    private var scrollSettleTask: Task<Void, Never>?
    private var deferredLayoutTask: Task<Void, Never>?
    private var lastPositionSaveTime: CFTimeInterval = 0

    init() {
        rowRegistry.onRowLayout = { [weak self] id in
            self?.rowDidLayout(id)
        }
    }

    /// `rows`: the shown messages, in `order`; their text sizes the opening page.
    func show(_ id: UUID, order: [UUID], model: ChatScrollModel, rows: [ChatMessage] = [], revision: Int? = nil) {
        if conversation != id {
            resetTransientScrollState()
            self.order = order
            self.shownRows = rows
            self.historyRevision = revision
            self.shownCountForArrived = order.count
            walkthroughStart = nil
            self.model = model
            conversation = id
            _ = model.takeUnreadOpening(id)
            archivePage = nil
            destination = .latest
            placed = nil
            pendingAnchor = nil
            waitingForRow = nil
            settled = false
            holds = false
            needsOpen = true
            let preservedHeight = visible.height
            visible = ChatVisibleRows(height: preservedHeight)
            metrics = ScrollMetrics(height: preservedHeight)
            self.revision += 1
            // Always mount the tail page ending at `order.count` (`hasLater == false`) and scroll to the newest.
            // Restore any previously expanded buffer for this conversation so switching chats never drops loaded history.
            let opening = openingPage(at: nil, rows: rows, viewport: model.viewportHeight)
            range = restoredOpeningRange(base: opening, cached: model.cachedBuffer(for: id))
            let heavy = Self.hasHeavyTailContent(within: range, rows: rows)
            interactionUpgradedIDs.removeAll()
            mountedRange = heavy
                ? Self.initialTailWindow(within: range, rows: rows, viewport: model.viewportHeight)
                : max(range.lowerBound, range.upperBound - Self.maxMountedWindow)..<range.upperBound
            if !isPoolActive {
                deferNonTailTextViews = true
                upgradedRange = mountedRange.upperBound..<mountedRange.upperBound
            } else if heavy && order.count > 6 && mountedRange.count > 1 {
                deferNonTailTextViews = true
                upgradedRange = (mountedRange.upperBound - 1)..<mountedRange.upperBound
            } else if mountedRange.count > Self.visibleUpgradeBuffer * 2 + 1 {
                deferNonTailTextViews = true
                let seedCount = min(mountedRange.count, Self.visibleUpgradeBuffer * 2 + 1)
                upgradedRange = (mountedRange.upperBound - seedCount)..<mountedRange.upperBound
            } else {
                deferNonTailTextViews = false
                upgradedRange = mountedRange
            }
            fitting = range.count < Self.pageSize
            recordBuffer()
        } else {
            if let revision, revision == historyRevision, self.order.count == order.count {
                if !rows.isEmpty { self.shownRows = rows }
                return
            }
            guard self.order != order else {
                if !rows.isEmpty { self.shownRows = rows }
                if let revision { self.historyRevision = revision }
                return
            }
            self.shownRows = rows
            let wasAligned = mountedRange == range
            let prevOrder = self.order
            let oldCount = range.count
            let oldMountedCount = mountedRange.count
            let wasAtTailFollowing = mountedRange.upperBound == prevOrder.count
                && destination == .latest
                && model.follows(id)
            let first = range.first.map { prevOrder[$0] }
            let mountedFirst = mountedRange.first.map { prevOrder[$0] }
            let mountedLast = mountedRange.last.map { prevOrder[$0] }
            let upgradedFirst = upgradedRange.first.map { prevOrder[$0] }
            let upgradedLast = upgradedRange.last.map { prevOrder[$0] }
            self.order = order
            self.historyRevision = revision
            let start = first.flatMap { order.firstIndex(of: $0) } ?? min(range.lowerBound, order.count)
            // Preserve the reading page through a batch append or removal; following the tail is handled by arrived().
            range = start..<min(start + max(oldCount, Self.pageSize), order.count)
            if wasAligned && (scrollObserver == nil || range.count <= Self.maxMountedWindow) {
                mountedRange = range
            } else if wasAligned || wasAtTailFollowing {
                mountedRange = (scrollObserver == nil || range.count <= Self.maxMountedWindow)
                    ? range
                    : max(range.lowerBound, range.upperBound - Self.maxMountedWindow)..<range.upperBound
            } else {
                let rawMounted: Range<Int>
                if let mFirst = mountedFirst.flatMap({ order.firstIndex(of: $0) }),
                   let mLast = mountedLast.flatMap({ order.firstIndex(of: $0) }),
                   mFirst <= mLast {
                    rawMounted = (mFirst..<(mLast + 1)).clamped(to: range)
                } else if let mFirst = mountedFirst.flatMap({ order.firstIndex(of: $0) }) {
                    let clampedStart = max(range.lowerBound, min(mFirst, range.upperBound))
                    let span = max(1, oldMountedCount)
                    rawMounted = clampedStart..<min(range.upperBound, clampedStart + span)
                } else if let mLast = mountedLast.flatMap({ order.firstIndex(of: $0) }) {
                    let clampedEnd = max(range.lowerBound, min(mLast + 1, range.upperBound))
                    let span = max(1, oldMountedCount)
                    rawMounted = max(range.lowerBound, clampedEnd - span)..<clampedEnd
                } else {
                    let fallbackEnd = min(range.upperBound, range.lowerBound + max(oldMountedCount, Self.maxMountedWindow))
                    rawMounted = range.lowerBound..<fallbackEnd
                }
                mountedRange = (scrollObserver != nil && rawMounted.count > Self.maxMountedWindow)
                    ? rawMounted.lowerBound..<(rawMounted.lowerBound + Self.maxMountedWindow)
                    : rawMounted
            }
            if !isPoolActive {
                upgradedRange = mountedRange.upperBound..<mountedRange.upperBound
                deferNonTailTextViews = true
            } else {
                let mappedUpgraded: Range<Int>
                if let uFirst = upgradedFirst.flatMap({ order.firstIndex(of: $0) }),
                   let uLast = upgradedLast.flatMap({ order.firstIndex(of: $0) }),
                   uFirst <= uLast {
                    mappedUpgraded = (uFirst..<(uLast + 1)).clamped(to: mountedRange)
                } else {
                    mappedUpgraded = desiredVisibleUpgradedRange()
                }
                if wasAtTailFollowing, !mountedRange.isEmpty {
                    let maxSpan = Self.visibleUpgradeBuffer * 2 + 3
                    let lower = max(mountedRange.lowerBound, min(mappedUpgraded.lowerBound, mountedRange.upperBound - 1))
                    let boundedLower = max(lower, mountedRange.upperBound - maxSpan)
                    upgradedRange = boundedLower..<mountedRange.upperBound
                } else {
                    upgradedRange = mappedUpgraded
                }
                deferNonTailTextViews = upgradedRange != mountedRange
            }
            if let pending = pendingAnchor {
                let mounted = Set(mountedRange.map { order[$0] })
                if !mounted.contains(pending.rowID) || !mounted.contains(pending.expectedRowID) {
                    clearPendingAnchor()
                }
            }
            if let settling = settlingAnchor {
                let mounted = Set(mountedRange.map { order[$0] })
                if !mounted.contains(settling.rowID) {
                    clearSettlingAnchor()
                }
            }
            if walkthroughStart == nil { recordBuffer() }
        }
    }

    private static func hasHeavyTailContent(within target: Range<Int>, rows: [ChatMessage]) -> Bool {
        guard rows.count >= target.upperBound else { return false }
        let checkStart = max(target.lowerBound, target.upperBound - 20)
        for i in checkStart..<target.upperBound {
            let msg = rows[i]
            if msg.content.utf8.count > 220 || !msg.attachments.isEmpty || msg.activity != nil {
                return true
            }
        }
        return false
    }

    private static func initialTailWindow(within target: Range<Int>, rows: [ChatMessage], viewport: CGFloat) -> Range<Int> {
        guard target.count > initialTailMin else { return target }
        let minLower = max(target.lowerBound, target.upperBound - initialTailCap)
        let maxLower = max(target.lowerBound, target.upperBound - initialTailMin)
        guard rows.count >= target.upperBound else { return minLower..<target.upperBound }
        let goal = max(viewport, 700)
        var lower = target.upperBound
        var filled: CGFloat = 0
        while lower > minLower, (lower > maxLower || filled < goal) {
            lower -= 1
            filled += estimatedHeight(rows[lower])
        }
        return lower..<target.upperBound
    }

    private func restoredOpeningRange(base opening: Range<Int>, cached: ChatScrollModel.CachedBuffer?) -> Range<Int> {
        guard let cached, !order.isEmpty else { return opening }
        let anchorLower = order.firstIndex(of: cached.anchorFirstID) ?? max(0, order.count - cached.count)
        let countLower = max(0, order.count - cached.count)
        var lower = min(opening.lowerBound, min(anchorLower, countLower))
        lower = max(lower, max(0, order.count - Self.maxWindowSize))
        return lower..<order.count
    }

    private func recordBuffer() {
        guard let conversation, let firstIndex = range.first, firstIndex < order.count else { return }
        model?.rememberBuffer(conversation, firstID: order[firstIndex], count: range.count)
    }

    private func page(around index: Int, size: Int = ChatViewport.pageSize) -> Range<Int> {
        let first = walkthroughStart.flatMap { order.firstIndex(of: $0) } ?? 0
        let start = max(first, min(index - size / 2, order.count - size))
        return start..<min(order.count, start + size)
    }

    /// Enough rows to fill a generous scrollable buffer (`max(viewport * 5.0, 4000)` and at least `minOpeningRows`,
    /// capped at `pageSize`), so opening any chat immediately has 60–120 messages smoothly scrollable without seam hits.
    private func openingPage(at index: Int?, rows: [ChatMessage], viewport: CGFloat) -> Range<Int> {
        guard rows.count == order.count, !order.isEmpty else {
            let start = index.map { max(0, min($0, order.count - Self.pageSize)) } ?? max(0, order.count - Self.pageSize)
            return start..<min(order.count, start + Self.pageSize)
        }
        let target = max(viewport * 5.0, 4000)
        let minRows = min(order.count, min(Self.minOpeningRows, Self.pageSize))
        var lower = index ?? order.count, upper = lower, filled: CGFloat = 0
        while upper < order.count, upper - lower < Self.pageSize, (filled < target || upper - lower < minRows) {
            filled += Self.estimatedHeight(rows[upper]); upper += 1
        }
        while lower > 0, upper - lower < Self.pageSize, (filled < target || upper - lower < minRows) {
            lower -= 1; filled += Self.estimatedHeight(rows[lower])
        }
        return lower..<upper
    }

    /// A low estimate of a row's height from its text: it errs towards more rows rather than a view left unfilled.
    nonisolated static func estimatedHeight(_ message: ChatMessage) -> CGFloat {
        var lines = 0
        var length = 0
        for byte in message.content.utf8 {
            if byte == UInt8(ascii: "\n") {
                lines += 1 + length / 110; length = 0
                if lines > 200 { break }
            } else { length += 1 }
        }
        lines += 1 + length / 110
        return CGFloat(lines) * 15 + 16 + (message.attachments.isEmpty ? 0 : 120)
    }

    func isTextViewDeferred(at index: Int, id: UUID? = nil, lastShownIndex: Int?) -> Bool {
        guard isPoolActive else { return true }
        if let id, interactionUpgradedIDs.contains(id) { return false }
        guard deferNonTailTextViews else { return false }
        if let lastShownIndex, index == lastShownIndex, mountedRange.contains(index) {
            return false
        }
        return !upgradedRange.contains(index)
    }

    func isRowDeferred(_ id: UUID) -> Bool {
        guard isPoolActive else { return true }
        guard let index = order.firstIndex(of: id) else { return false }
        let lastShownIndex = order.isEmpty ? nil : order.count - 1
        return isTextViewDeferred(at: index, id: id, lastShownIndex: lastShownIndex)
    }

    /// Immediately upgrades a clicked deferred row (plus visible buffer) so link opening and text selection
    /// succeed on the very first click without installing per-row hover responders.
    @discardableResult
    func upgradeRowForInteraction(_ id: UUID) -> Bool {
        guard isPoolActive, let index = order.firstIndex(of: id), mountedRange.contains(index) else { return false }
        let wasDeferred = isRowDeferred(id)
        let target = desiredVisibleUpgradedRange()
        let desiredLower = min(target.lowerBound, max(mountedRange.lowerBound, index - Self.visibleUpgradeBuffer))
        let desiredUpper = max(target.upperBound, min(mountedRange.upperBound, index + 1 + Self.visibleUpgradeBuffer))
        let nextUpgraded = desiredLower..<desiredUpper
        guard wasDeferred || upgradedRange != nextUpgraded else { return false }
        interactionUpgradedIDs.insert(id)
        beginHeightSettlingAnchor(within: mountedRange)
        objectWillChange.send()
        upgradedRange = nextUpgraded
        deferNonTailTextViews = upgradedRange != mountedRange
        return true
    }

    /// Target contiguous slice of `mountedRange` that should hold interactive `TranscriptTextView`s:
    /// strictly the visible clip-rect rows plus `visibleUpgradeBuffer` (+/- 2 rows), never all mounted rows.
    func desiredVisibleUpgradedRange() -> Range<Int> {
        let mounted = mountedRange.clamped(to: 0..<order.count)
        guard isPoolActive, !mounted.isEmpty else {
            return mounted.upperBound..<mounted.upperBound
        }
        if let vis = visibleIndexRange() {
            let lower = max(mounted.lowerBound, vis.lowerBound - Self.visibleUpgradeBuffer)
            let upper = min(mounted.upperBound, vis.upperBound + 1 + Self.visibleUpgradeBuffer)
            if lower < upper { return lower..<upper }
        }
        if case .row(let id, _) = destination, let idx = order.firstIndex(of: id), mounted.contains(idx) {
            let lower = max(mounted.lowerBound, idx - Self.visibleUpgradeBuffer)
            let upper = min(mounted.upperBound, idx + 1 + Self.visibleUpgradeBuffer)
            return lower..<upper
        }
        let tailCount = min(mounted.count, Self.visibleUpgradeBuffer * 2 + 1)
        return (mounted.upperBound - tailCount)..<mounted.upperBound
    }

    /// Upgrades rows intersecting the visible clip rect (+/- 2 buffer) and demotes offscreen rows back to `DeferredRunView`.
    func syncVisibleUpgradedRange(clearInteractions: Bool = true) {
        guard isPoolActive else { return }
        if clearInteractions { interactionUpgradedIDs.removeAll() }
        let target = desiredVisibleUpgradedRange()
        let nextDefer = target != mountedRange
        guard upgradedRange != target || deferNonTailTextViews != nextDefer else { return }
        beginHeightSettlingAnchor(within: mountedRange)
        objectWillChange.send()
        upgradedRange = target
        deferNonTailTextViews = nextDefer
    }

    private func openingMountedLowerBound() -> Int {
        max(range.lowerBound, range.upperBound - Self.maxMountedWindow)
    }

    var hasEarlier: Bool { range.lowerBound > 0 }
    var hasLater: Bool { range.upperBound < order.count }
    var hasMountedEarlier: Bool { mountedRange.lowerBound > 0 }
    var hasMountedLater: Bool { mountedRange.upperBound < order.count }

    func earlier() {
        guard hasEarlier else { return }
        _ = growEarlier()
    }

    func later() {
        guard hasLater else { return }
        _ = growLater()
    }

    /// Proactively expands the mounted message window as scrolling approaches either buffer boundary,
    /// keeping the user's current visual position anchored in place without hitting a hard seam.
    @discardableResult
    func scrollPastEdge(delta: CGFloat) -> Bool {
        guard settled, pendingAnchor == nil, visible.height > 0 else { return false }
        let margin = Self.prefetchMargin(for: visible.height)
        let canEarlier = scrollObserver != nil ? mountedRange.lowerBound > 0 : hasEarlier
        let canLater = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        if delta > 0, canEarlier, let top = visible.start, top > -margin {
            return scrollObserver != nil ? slideMountedEarlier() : growEarlier()
        }
        if delta < 0, canLater, let bottom = visible.bottom, bottom < visible.height + margin {
            return scrollObserver != nil ? slideMountedLater() : growLater()
        }
        return false
    }

    /// Processes a macOS scroll wheel / trackpad event.
    /// Returns `true` ONLY when residual trackpad momentum should be suppressed at a hard seam while
    /// a page transition or prepend is still settling; during normal scrolling and smooth early
    /// prefetch, returns `false` so native macOS inertia glides uninterrupted.
    func handleScrollWheel(delta: CGFloat, isMomentum: Bool) -> Bool {
        guard isPoolActive else { return false }
        if abs(delta) > 0.01 {
            noteScrollActivity()
            // User wheel input supersedes any already-laid-out upgrade anchor so it cannot block
            // `scrollPastEdge` or snap back against the user's scroll direction.
            if let pending = pendingAnchor, pending.expectedRowID == pending.rowID, pending.evictedRowID == nil {
                pendingAnchor = nil
            }
        }
        if shouldSuppressMomentum(delta: delta, isMomentum: isMomentum) {
            return true
        }
        _ = scrollPastEdge(delta: delta)
        return shouldSuppressMomentum(delta: delta, isMomentum: isMomentum)
    }

    /// True only for momentum wheel events arriving at a hard buffer seam while the viewport is
    /// unsettled or awaiting anchor compensation for an in-flight batch load.
    func shouldSuppressMomentum(delta: CGFloat, isMomentum: Bool) -> Bool {
        guard isPoolActive, isMomentum, visible.height > 0 else { return false }
        if let pending = pendingAnchor, Date.now.timeIntervalSince(pending.createdAt) > Self.pendingAnchorTimeout {
            pendingAnchor = nil
        }
        if let pending = pendingAnchor, pending.expectedRowID == pending.rowID, pending.evictedRowID == nil {
            pendingAnchor = nil
        }
        let awaitingLayout = !settled || pendingAnchor != nil
        guard awaitingLayout else { return false }
        let canEarlier = scrollObserver != nil ? mountedRange.lowerBound > 0 : hasEarlier
        let canLater = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        // Only suppress upward momentum at an actual top seam when earlier messages exist to mount.
        if delta > 0, canEarlier, let top = visible.start, top >= -2 {
            return true
        }
        // Only suppress downward momentum at an actual bottom seam when later messages exist to mount.
        if delta < 0, canLater, let bottom = visible.bottom, bottom <= visible.height + Self.bottomTolerance {
            return true
        }
        return false
    }

    private func rowFrame(_ id: UUID, in clipView: NSClipView?) -> CGRect? {
        if let clipView {
            return rowRegistry.frame(for: id, in: clipView)
        }
        return visible.rows[id]
    }

    private func visibleIndexRange() -> ClosedRange<Int>? {
        let clipView = scrollObserver != nil ? observedScrollView?.contentView : nil
        let height = clipView?.bounds.height ?? visible.height
        guard height > 0 else { return nil }
        if let clipView {
            let activeRange = mountedRange.clamped(to: 0..<order.count)
            guard let firstID = rowRegistry.firstVisibleRowID(in: order, range: activeRange, clipView: clipView, viewportHeight: height),
                  let firstIdx = order[activeRange].firstIndex(of: firstID) else {
                return nil
            }
            var lastIdx = firstIdx
            var i = firstIdx + 1
            while i < activeRange.upperBound {
                guard let frame = rowRegistry.frame(for: order[i], in: clipView) else { break }
                if frame.minY >= height { break }
                if frame.maxY > 0 { lastIdx = i }
                i += 1
            }
            return firstIdx...lastIdx
        }
        var firstVisible: Int?
        var lastVisible: Int?
        for i in range {
            guard let frame = visible.rows[order[i]] else { continue }
            if frame.maxY > 0 && frame.minY < height {
                if firstVisible == nil { firstVisible = i }
                lastVisible = i
            }
        }
        if let firstVisible, let lastVisible { return firstVisible...lastVisible }
        return nil
    }

    /// Picks a row present in both the current and next ranges whose exact `minY` we preserve across layout.
    private func pickAnchor(within newRange: Range<Int>) -> (id: UUID, index: Int, minY: CGFloat)? {
        let clipView = scrollObserver != nil ? observedScrollView?.contentView : nil
        let height = clipView?.bounds.height ?? visible.height
        guard height > 0 else { return nil }
        let overlapLower = max(range.lowerBound, newRange.lowerBound)
        let overlapUpper = min(range.upperBound, newRange.upperBound)
        guard overlapLower < overlapUpper else { return nil }
        let overlap = overlapLower..<overlapUpper
        if let clipView {
            let mountedOverlap = overlap.clamped(to: mountedRange)
            if !mountedOverlap.isEmpty,
               let firstID = rowRegistry.firstVisibleRowID(in: order, range: mountedOverlap, clipView: clipView, viewportHeight: height),
               let firstIdx = order[mountedOverlap].firstIndex(of: firstID),
               let firstFrame = rowRegistry.frame(for: firstID, in: clipView) {
                // Prefer the first visible row whose top edge is inside the viewport (`minY >= 0`) so even
                // height growth of a clipped row partially scrolled off the top edge is compensated cleanly.
                if firstFrame.minY < 0 {
                    var nextIdx = firstIdx + 1
                    while nextIdx < mountedOverlap.upperBound {
                        let nextID = order[nextIdx]
                        guard let nextFrame = rowRegistry.frame(for: nextID, in: clipView) else { break }
                        if nextFrame.minY >= height { break }
                        if nextFrame.minY >= 0 {
                            return (nextID, nextIdx, nextFrame.minY)
                        }
                        nextIdx += 1
                    }
                }
                return (firstID, firstIdx, firstFrame.minY)
            }
            var best: (id: UUID, index: Int, minY: CGFloat, distance: CGFloat)?
            for i in mountedOverlap {
                let id = order[i]
                guard let frame = rowRegistry.frame(for: id, in: clipView) else { continue }
                let distance = abs(frame.minY)
                if best == nil || distance < best!.distance {
                    best = (id, i, frame.minY, distance)
                }
            }
            return best.map { ($0.id, $0.index, $0.minY) }
        }
        // Prefer the topmost currently visible row in the overlap.
        for i in overlap {
            let id = order[i]
            if let frame = visible.rows[id], frame.maxY > 0 && frame.minY < height {
                return (id, i, frame.minY)
            }
        }
        // Fallback: measured row in the overlap closest to the top of the viewport.
        var best: (id: UUID, index: Int, minY: CGFloat, distance: CGFloat)?
        for i in overlap {
            let id = order[i]
            guard let frame = visible.rows[id] else { continue }
            let distance = abs(frame.minY)
            if best == nil || distance < best!.distance {
                best = (id, i, frame.minY, distance)
            }
        }
        return best.map { ($0.id, $0.index, $0.minY) }
    }

    /// Prepends `batch` older messages in place, trimming far-away bottom rows only above `maxWindowSize`.
    @discardableResult
    private func growEarlier(batch: Int = ChatViewport.loadBatch) -> Bool {
        guard hasEarlier, pendingAnchor == nil else { return false }
        walkthroughStart = nil
        let oldRange = range
        let newLower = max(0, oldRange.lowerBound - batch)
        guard newLower < oldRange.lowerBound else { return false }

        let newUpper = trimRangeUpper(oldRange.upperBound, lower: newLower, oldMountedUpper: oldRange.lowerBound)
        let newRange = newLower..<newUpper
        guard newRange != oldRange else { return false }

        if let anchor = pickAnchor(within: newRange) {
            let evicted = newUpper < oldRange.upperBound ? order[oldRange.upperBound - 1] : nil
            let expectedIDs = Array(order[newLower..<oldRange.lowerBound])
            let evictedIDs = newUpper < oldRange.upperBound ? Array(order[newUpper..<oldRange.upperBound]) : []
            setPendingAnchor(
                rowID: anchor.id,
                oldMinY: anchor.minY,
                expectedRowID: order[newLower],
                expectedRowIDs: expectedIDs,
                evictedRowID: evicted,
                evictedRowIDs: evictedIDs
            )
        }
        objectWillChange.send()
        ChatScrollProfiler.prefetchCount &+= 1
        openingExpandTask?.cancel()
        openingExpandTask = nil
        range = newRange
        mountedRange = newRange
        let targetUpgraded = desiredVisibleUpgradedRange()
        upgradedRange = targetUpgraded
        deferNonTailTextViews = !isPoolActive || targetUpgraded != newRange
        recordBuffer()
        return true
    }

    /// Appends `batch` newer messages in place, trimming far-away top rows only above `maxWindowSize`.
    @discardableResult
    private func growLater(batch: Int = ChatViewport.loadBatch) -> Bool {
        guard hasLater, pendingAnchor == nil else { return false }
        let oldRange = range
        let newUpper = min(order.count, oldRange.upperBound + batch)
        guard newUpper > oldRange.upperBound else { return false }

        let newLower = trimRangeLower(oldRange.lowerBound, upper: newUpper, oldMountedLower: oldRange.upperBound - 1)
        let newRange = newLower..<newUpper
        guard newRange != oldRange else { return false }

        if let anchor = pickAnchor(within: newRange) {
            let evicted = newLower > oldRange.lowerBound ? order[oldRange.lowerBound] : nil
            let expectedIDs = Array(order[oldRange.upperBound..<newUpper])
            let evictedIDs = newLower > oldRange.lowerBound ? Array(order[oldRange.lowerBound..<newLower]) : []
            setPendingAnchor(
                rowID: anchor.id,
                oldMinY: anchor.minY,
                expectedRowID: order[newUpper - 1],
                expectedRowIDs: expectedIDs,
                evictedRowID: evicted,
                evictedRowIDs: evictedIDs
            )
        }
        objectWillChange.send()
        ChatScrollProfiler.prefetchCount &+= 1
        openingExpandTask?.cancel()
        openingExpandTask = nil
        range = newRange
        mountedRange = newRange
        let targetUpgraded = desiredVisibleUpgradedRange()
        upgradedRange = targetUpgraded
        deferNonTailTextViews = !isPoolActive || targetUpgraded != newRange
        recordBuffer()
        return true
    }

    /// Trims far-away upper rows when the loaded history window exceeds `maxWindowSize`.
    private func trimRangeUpper(_ upper: Int, lower: Int, oldMountedUpper: Int) -> Int {
        guard upper - lower > Self.maxWindowSize else { return upper }
        let lastVisible = visibleIndexRange()?.upperBound ?? oldMountedUpper
        let keepThrough = min(upper, lastVisible + 1 + Self.minKeepBeyondViewport)
        let targetUpper = max(lower + Self.maxWindowSize, keepThrough)
        return min(upper, targetUpper)
    }

    /// Trims far-away lower rows when the loaded history window exceeds `maxWindowSize`.
    private func trimRangeLower(_ lower: Int, upper: Int, oldMountedLower: Int) -> Int {
        guard upper - lower > Self.maxWindowSize else { return lower }
        let firstVisible = visibleIndexRange()?.lowerBound ?? oldMountedLower
        let keepFrom = max(lower, firstVisible - Self.minKeepBeyondViewport)
        let targetLower = min(upper - Self.maxWindowSize, keepFrom)
        return max(lower, targetLower)
    }

    /// Updates `range`/`mountedRange` for a bounded scroll shift while preserving upgraded text views in the overlap
    /// and recording an anchor row for pixel-exact offset compensation.
    private func commitMountedWindowSlide(
        nextRange: Range<Int>,
        newMounted: Range<Int>,
        expectedRowID: UUID,
        expectedRowIDs: [UUID],
        evictedRowID: UUID?,
        evictedRowIDs: [UUID]
    ) -> Bool {
        let oldMounted = mountedRange
        guard newMounted != oldMounted else { return false }
        if let clipView = observedScrollView?.contentView {
            _ = applySettlingAnchorFromRegistry(clipView: clipView)
        }
        if let anchor = pickAnchor(within: newMounted) {
            setPendingAnchor(
                rowID: anchor.id,
                oldMinY: anchor.minY,
                expectedRowID: expectedRowID,
                expectedRowIDs: expectedRowIDs,
                evictedRowID: evictedRowID,
                evictedRowIDs: evictedRowIDs
            )
        }
        let prevUpgraded = deferNonTailTextViews ? upgradedRange : oldMounted
        let existingLower = max(newMounted.lowerBound, oldMounted.lowerBound)
        let existingUpper = min(newMounted.upperBound, oldMounted.upperBound)
        let overlapLower = max(existingLower, prevUpgraded.lowerBound)
        let overlapUpper = min(existingUpper, prevUpgraded.upperBound)
        upgradedRange = overlapLower < overlapUpper ? overlapLower..<overlapUpper : (newMounted.upperBound..<newMounted.upperBound)
        deferNonTailTextViews = upgradedRange != newMounted

        objectWillChange.send()
        ChatScrollProfiler.prefetchCount &+= 1
        openingExpandTask?.cancel()
        openingExpandTask = nil
        range = nextRange
        mountedRange = newMounted
        recordBuffer()
        return true
    }

    /// Slides the bounded AppKit mounted window earlier in small increments while fast-scrolling,
    /// keeping total mounted NSViews O(1) and newly mounted offscreen rows on lightweight `DeferredRunView`.
    @discardableResult
    private func slideMountedEarlier(batch: Int = ChatViewport.scrollMountBatch) -> Bool {
        guard mountedRange.lowerBound > 0, pendingAnchor == nil else { return false }
        walkthroughStart = nil
        let oldMounted = mountedRange
        let newMountedLower = max(0, oldMounted.lowerBound - batch)
        guard newMountedLower < oldMounted.lowerBound else { return false }

        var nextRange = range
        if newMountedLower < nextRange.lowerBound {
            let expandedLower = max(0, min(newMountedLower, nextRange.lowerBound - Self.loadBatch))
            let expandedUpper = trimRangeUpper(nextRange.upperBound, lower: expandedLower, oldMountedUpper: oldMounted.lowerBound)
            nextRange = expandedLower..<expandedUpper
        }

        var newMountedUpper = min(oldMounted.upperBound, nextRange.upperBound)
        if newMountedUpper - newMountedLower > Self.maxMountedWindow {
            let lastVisible = visibleIndexRange()?.upperBound ?? oldMounted.lowerBound
            let keepThrough = min(newMountedUpper, lastVisible + 1 + Self.minMountedKeepBeyondViewport)
            let targetUpper = max(newMountedLower + Self.maxMountedWindow, keepThrough)
            newMountedUpper = min(newMountedUpper, targetUpper)
        }
        let newMounted = newMountedLower..<newMountedUpper
        let evicted = newMountedUpper < oldMounted.upperBound ? order[oldMounted.upperBound - 1] : nil
        let expectedIDs = Array(order[newMountedLower..<oldMounted.lowerBound])
        let evictedIDs = newMountedUpper < oldMounted.upperBound ? Array(order[newMountedUpper..<oldMounted.upperBound]) : []
        return commitMountedWindowSlide(
            nextRange: nextRange,
            newMounted: newMounted,
            expectedRowID: order[newMountedLower],
            expectedRowIDs: expectedIDs,
            evictedRowID: evicted,
            evictedRowIDs: evictedIDs
        )
    }

    /// Slides the bounded AppKit mounted window later in small increments while fast-scrolling downward.
    @discardableResult
    private func slideMountedLater(batch: Int = ChatViewport.scrollMountBatch) -> Bool {
        guard mountedRange.upperBound < order.count, pendingAnchor == nil else { return false }
        let oldMounted = mountedRange
        let newMountedUpper = min(order.count, oldMounted.upperBound + batch)
        guard newMountedUpper > oldMounted.upperBound else { return false }

        var nextRange = range
        if newMountedUpper > nextRange.upperBound {
            let expandedUpper = min(order.count, max(newMountedUpper, nextRange.upperBound + Self.loadBatch))
            let expandedLower = trimRangeLower(nextRange.lowerBound, upper: expandedUpper, oldMountedLower: oldMounted.upperBound - 1)
            nextRange = expandedLower..<expandedUpper
        }

        var newMountedLower = max(oldMounted.lowerBound, nextRange.lowerBound)
        if newMountedUpper - newMountedLower > Self.maxMountedWindow {
            let firstVisible = visibleIndexRange()?.lowerBound ?? (oldMounted.upperBound - 1)
            let keepFrom = max(newMountedLower, firstVisible - Self.minMountedKeepBeyondViewport)
            let targetLower = min(newMountedUpper - Self.maxMountedWindow, keepFrom)
            newMountedLower = max(newMountedLower, targetLower)
        }
        let newMounted = newMountedLower..<newMountedUpper
        let evicted = newMountedLower > oldMounted.lowerBound ? order[oldMounted.lowerBound] : nil
        let expectedIDs = Array(order[oldMounted.upperBound..<newMountedUpper])
        let evictedIDs = newMountedLower > oldMounted.lowerBound ? Array(order[oldMounted.lowerBound..<newMountedLower]) : []
        return commitMountedWindowSlide(
            nextRange: nextRange,
            newMounted: newMounted,
            expectedRowID: order[newMountedUpper - 1],
            expectedRowIDs: expectedIDs,
            evictedRowID: evicted,
            evictedRowIDs: evictedIDs
        )
    }

    private func conversationTranscript(in store: AppStore, for id: UUID) -> (rows: [ChatMessage], order: [UUID], revision: Int)? {
        if let bot = store.bots.first(where: { $0.id == id }) {
            let queue = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
            return (queue.transcript, queue.order, bot.historyRevision)
        }
        if let group = store.groups.first(where: { $0.id == id }) {
            let queue = group.transcriptCache.projection(group.messages, revision: group.historyRevision)
            return (queue.transcript, queue.order, group.historyRevision)
        }
        return nil
    }

    private func resolveTargetMessageID(_ identity: ChatMessageIdentity, in store: AppStore) -> UUID? {
        if let resolved = identity.resolve(in: shownRows, order: order) {
            return resolved
        }
        if let conversation, let latest = conversationTranscript(in: store, for: conversation) {
            if latest.order != order || latest.rows.count != shownRows.count {
                show(conversation, order: latest.order, model: store.chatScroll, rows: latest.rows, revision: latest.revision)
            }
            return identity.resolve(in: latest.rows, order: latest.order)
        }
        return nil
    }

    func reveal(
        _ request: ChatMessageLocation?,
        in store: AppStore,
        loadOlderPage: OlderHistoryPageLoader? = nil
    ) async {
        guard let conversation,
              let target = request,
              target.conversation == conversation else { return }
        let startNonce = store.scrollTargetNonce
        let jumpToken = model?.pendingJumpToken(for: conversation)
        func cleanupCancelledJump() {
            guard let jumpToken else { return }
            model?.clearPendingJump(conversation, matchingToken: jumpToken)
            if self.conversation == conversation, (!settled || needsOpen), model?.hasPendingJump(conversation) != true {
                latest()
            }
        }
        switch target.row {
        case .walkthrough(let id):
            if let start = order.firstIndex(of: id) {
                walkthroughStart = id
                move(to: .latest, range: page(around: start))
            }
        case .live(let id):
            if Task.isCancelled {
                cleanupCancelledJump()
                return
            }
            let identity = target.identity ?? ChatMessageIdentity(messageID: id)
            var resolved = resolveTargetMessageID(identity, in: store)
            if resolved == nil, let loader = loadOlderPage ?? store.olderHistoryPageLoader {
                for pageIndex in 0..<Self.maxTargetPaginationPages {
                    guard !Task.isCancelled,
                          request == store.scrollTarget,
                          startNonce == store.scrollTargetNonce,
                          target.conversation == self.conversation else {
                        cleanupCancelledJump()
                        return
                    }
                    let hasMore = await loader(conversation, pageIndex)
                    guard !Task.isCancelled,
                          request == store.scrollTarget,
                          startNonce == store.scrollTargetNonce,
                          target.conversation == self.conversation else {
                        cleanupCancelledJump()
                        return
                    }
                    resolved = resolveTargetMessageID(identity, in: store)
                    if resolved != nil || !hasMore { break }
                }
            }
            if let resolved {
                let displayTarget = displayIDMap[resolved] ?? resolved
                model?.focusedMessage(conversation, message: displayTarget)
                jump(to: displayTarget)
                if target.highlight {
                    store.messageHighlight.highlight(resolved, in: conversation)
                }
            } else {
                model?.clearPendingJump(conversation, matchingToken: jumpToken)
                if !settled || needsOpen, model?.hasPendingJump(conversation) != true {
                    latest()
                }
            }
        case .imported(let key):
            let archive = store.grokHistory
            let page = await GrokHistoryPage.containing(key, cached: archive.loaded[target.conversation], url: archive.fileURL(for: target.conversation))
            guard !Task.isCancelled,
                  request == store.scrollTarget,
                  startNonce == store.scrollTargetNonce,
                  target.conversation == self.conversation else { return }
            if let page { showArchive(page) }
            else {
                latest()
                store.errorMessage = "This message is no longer in the imported history."
            }
        }
        if store.scrollTarget == request && store.scrollTargetNonce == startNonce {
            store.scrollTarget = nil
        }
    }

    func showArchive(_ page: GrokHistoryPage) {
        guard let conversation else { return }
        walkthroughStart = nil
        model?.readingArchive(conversation, key: page.key)
        move(to: .archive(page.key), range: self.page(around: 0), archive: page)
    }

    /// Maps coalesced follower message IDs to their rendered lead bubble ID so scroll/jump targets always resolve
    /// to an actually mounted row.
    var displayIDMap: [UUID: UUID] = [:]

    func jump(to message: UUID) {
        let target = displayIDMap[message] ?? message
        guard let i = order.firstIndex(of: target) else { return }
        walkthroughStart = nil
        move(to: .row(target, .center), range: page(around: i))
    }

    func latest() {
        guard let conversation else { return }
        model?.toBottom(conversation)
        let tailSize = walkthroughStart == nil ? max(Self.pageSize, min(range.count, Self.maxWindowSize)) : Self.pageSize
        move(to: .latest, range: page(around: order.count, size: tailSize))
    }

    /// The person scrolled the transcript (wheel, trackpad, scroller, keys); `delta` > 0 is towards older messages.
    func personScrolled(delta: CGFloat) {
        if let conversation { model?.personScrolled(conversation, delta: delta) }
    }

    /// The person took the scroller; true when they had already scrolled up.
    func scrollerGrabbed() -> Bool {
        guard let conversation, let model else { return false }
        let was = model.scrolledUp(conversation)
        model.personScrolled(conversation, delta: 1) // While dragged, the view is the person's: nothing pulls it down.
        return was
    }

    /// The scroller was let go; a drag that did not move the view up was not scrolling up.
    func scrollerReleased(movedUp: Bool, wasScrolledUp: Bool) {
        guard !movedUp, !wasScrolledUp, let conversation else { return }
        model?.scrollerLetGo(conversation)
    }

    private func move(to target: Destination, range: Range<Int>, archive: GrokHistoryPage? = nil) {
        objectWillChange.send()
        openingExpandTask?.cancel()
        openingExpandTask = nil
        deferredLayoutTask?.cancel()
        deferredLayoutTask = nil
        interactionUpgradedIDs.removeAll()
        needsOpen = false
        fitting = false
        settled = false
        waitingForRow = nil
        clearPendingAnchor()
        clearSettlingAnchor()
        if self.range != range || archivePage?.key != archive?.key { visible = ChatVisibleRows() }
        archivePage = archive
        destination = target
        self.range = range
        let initialMounted: Range<Int>
        if scrollObserver != nil && range.count > Self.maxMountedWindow && archive == nil {
            switch target {
            case .row(let id, _):
                let center = order.firstIndex(of: id) ?? (range.lowerBound + range.count / 2)
                let half = Self.maxMountedWindow / 2
                var lower = max(range.lowerBound, center - half)
                let upper = min(range.upperBound, lower + Self.maxMountedWindow)
                lower = max(range.lowerBound, upper - Self.maxMountedWindow)
                initialMounted = lower..<upper
            case .latest, .archive:
                initialMounted = max(range.lowerBound, range.upperBound - Self.maxMountedWindow)..<range.upperBound
            }
        } else {
            initialMounted = range
        }
        self.mountedRange = initialMounted
        let targetUpgraded = desiredVisibleUpgradedRange()
        self.upgradedRange = targetUpgraded
        self.deferNonTailTextViews = !isPoolActive || targetUpgraded != initialMounted
        revision += 1
        if walkthroughStart == nil, archive == nil { recordBuffer() }
    }

    func position(proxy: any ChatScrolling) async {
        let request = revision
        await Task.yield()
        guard !Task.isCancelled, request == revision else { return }
        if beginOpening() { return }
        // Placed in the layout that measured it: scrolling again would only repeat it a frame later.
        if placed != request { switch destination {
        case .latest:
            if let conversation, model?.hasPendingJump(conversation) == true { return }
            proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
        case let .row(message, anchor):
            // SwiftUI can start the task before the destination row has joined the scroll view.
            let rowReady = scrollObserver != nil ? rowRegistry.isLaidOut(message) : (visible.rows[message] != nil)
            guard visible.height > 0, rowReady else {
                waitingForRow = message
                return
            }
            proxy.scrollTo(message, anchor: anchor)
        case let .archive(key): proxy.scrollTo(ChatScrollAnchor.imported(key), anchor: .center)
        } }
        await Task.yield()
        guard !Task.isCancelled, request == revision, !settled else { return }
        settle()
    }

    private func isViewportAtBottom(
        registryGeometry: (clipView: NSClipView, height: CGFloat, bottom: CGFloat)?,
        focusedRow: (id: UUID, anchor: UnitPoint)?
    ) -> Bool {
        let hasUnmountedTail = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        guard !hasUnmountedTail else { return false }
        if let geom = registryGeometry {
            return geom.bottom <= geom.height + Self.bottomTolerance && geom.bottom >= 0
        }
        guard visible.height > 0 else { return false }
        let measuredBottom = visible.bottom ?? (visible.rows.count == range.count ? visible.rows.values.map(\.maxY).max() : nil)
        guard let bottom = measuredBottom, bottom <= visible.height + Self.bottomTolerance, bottom >= 0 else {
            return false
        }
        if let start = visible.start, bottom - start <= visible.height + Self.bottomTolerance {
            return true
        }
        if let focused = focusedRow, let frame = visible.rows[focused.id] {
            let projectedBottom: CGFloat = switch focused.anchor {
            case .top: bottom - frame.minY
            case .bottom: visible.height + (bottom - frame.maxY)
            default: visible.height / 2 + (bottom - frame.midY)
            }
            return projectedBottom <= visible.height + Self.bottomTolerance
        }
        return true
    }

    /// The opening scroll has been applied: what the view shows from here is the person's position.
    private func settle() {
        settled = true
        let focusedRow: (id: UUID, anchor: UnitPoint)? = if case .row(let id, let anchor) = destination { (id, anchor) } else { nil }
        let registryGeometry: (clipView: NSClipView, height: CGFloat, bottom: CGFloat)? =
            if let observer = scrollObserver, let clipView = observedScrollView?.contentView, clipView.bounds.height > 0 {
                {
                    let rectInClip = observer.convert(observer.bounds, to: clipView)
                    let vis = clipView.bounds
                    let bottom = clipView.isFlipped ? (rectInClip.maxY - vis.minY) : (vis.maxY - rectInClip.minY)
                    return (clipView, vis.height, bottom)
                }()
            } else {
                nil
            }
        let atBottom = destination == .latest || isViewportAtBottom(registryGeometry: registryGeometry, focusedRow: focusedRow)
        if atBottom, destination != .latest { destination = .latest }
        if let conversation { model?.opened(conversation, top: atBottom ? nil : focusedRow?.id, atBottom: atBottom) }
        // scrollTo takes effect in a subsequent layout. The old frames describe the previous position. At the newest,
        // rows that grew between the scroll and now (their frames were taken while unsettled) go back to the bottom.
        if let geom = registryGeometry {
            reportFromRegistry(clipView: geom.clipView, height: geom.height, bottom: geom.bottom, source: .settle)
        } else if focusedRow == nil || atBottom {
            report()
        }
        if isPoolActive, !isActivelyScrolling {
            syncVisibleUpgradedRange(clearInteractions: false)
            scheduleOpeningExpansionIfNeeded()
        }
    }

    private func beginOpening() -> Bool {
        guard needsOpen, let conversation else { return false }
        if model?.hasPendingJump(conversation) == true { return false }
        needsOpen = false
        if case .newest = model?.open(conversation, shown: order), destination != .latest {
            let tail = page(around: order.count)
            if range == tail {
                destination = .latest
                fitting = false
                placed = 0
                return false
            }
            move(to: .latest, range: tail)
            return true
        }
        return false
    }

    func measured(_ frames: ChatVisibleRows, follow: Bool = true) {
        ChatScrollProfiler.viewportMeasuredCount &+= 1
        let previous = visible
        visible = frames
        holds = !follow
        // Sent from a card, Retry or steering: the answered card collapses or a row changes in place; back to the newest.
        if returnIfSent() { return }
        // Apply pixel-exact scroll compensation as soon as a prepended/trimmed batch finishes layout.
        if applyPendingAnchor(to: frames, previous: previous) { return }
        // Both in the same layout: a scroll already in place reports no new frames to grow the page on. Heights and
        // distances between rows are what the fit reads, and the scroll does not change them.
        let placedNow = placeInLayout(frames)
        if fitOpeningPage(to: frames) || placedNow { return }
        if let waitingForRow, frames.height > 0, frames.rows[waitingForRow] != nil {
            self.waitingForRow = nil
            objectWillChange.send()
            revision += 1
        } else if follow, destination == .latest, !hasLater,
                  let conversation, model?.follows(conversation) == true,
                  frames.tailMovedOutOfView(since: previous) {
            if let proxy {
                proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
            } else if settled {
                latest()
            }
        } else if settled {
            report()
            prefetchIfNeeded(current: frames, previous: previous)
        }
    }

    private func applyPendingAnchor(to frames: ChatVisibleRows, previous: ChatVisibleRows) -> Bool {
        guard var pending = pendingAnchor, frames.height > 0 else { return false }
        if Date.now.timeIntervalSince(pending.createdAt) > Self.pendingAnchorTimeout {
            clearPendingAnchor()
            return false
        }
        let expectedPresent = frames.rows[pending.expectedRowID] != nil
        let evictedGone = pending.evictedRowID.map { frames.rows[$0] == nil } ?? true
        guard expectedPresent && evictedGone else {
            // New range has not finished mounting yet: track user scroll ONLY when total content height
            // has not changed (no intermediate layout shift has pushed rows yet).
            if let curStart = frames.start, let prevStart = previous.start,
               let curBottom = frames.bottom, let prevBottom = previous.bottom,
               abs((curBottom - curStart) - (prevBottom - prevStart)) <= 1.0,
               let currentMinY = frames.rows[pending.rowID]?.minY {
                pending.oldMinY = currentMinY
                pendingAnchor = pending
            }
            return false
        }
        clearPendingAnchor()
        guard let newMinY = frames.rows[pending.rowID]?.minY else { return false }
        let deltaY = newMinY - pending.oldMinY
        lastCompensationDelta = deltaY
        guard abs(deltaY) > 0.5 else { return false }
        if let scrollAdjuster {
            let applied = scrollAdjuster.adjustVerticalScroll(by: deltaY)
            if abs(applied) > 0.5 {
                visible.shiftVertically(by: -applied)
                return true
            }
        } else if let proxy {
            proxy.scrollTo(pending.rowID, anchor: .top)
            return true
        }
        return false
    }

    private func prefetchIfNeeded(current: ChatVisibleRows, previous: ChatVisibleRows) {
        guard settled, pendingAnchor == nil, current.height > 0, previous.height > 0 else { return }
        let margin = Self.prefetchMargin(for: current.height)
        // Scrolling upward moves content downward in viewport space (`start` increases).
        if hasEarlier,
           let start = current.start, let prevStart = previous.start,
           start > prevStart + 0.5, start > -margin,
           !(destination == .latest && !hasLater && conversation.flatMap { model?.follows($0) } == true) {
            growEarlier()
            return
        }
        // Scrolling downward moves content upward in viewport space (`bottom` decreases).
        if hasLater,
           let bottom = current.bottom, let prevBottom = previous.bottom,
           bottom < prevBottom - 0.5, bottom < current.height + margin {
            growLater()
        }
    }

    /// The estimate was high and the rows leave the view unfilled: the page grows, measured, and is scrolled to again.
    /// Rows below a row opened at the top do not move it; rows above the newest move it until it is scrolled again.
    private func fitOpeningPage(to frames: ChatVisibleRows) -> Bool {
        guard fitting, frames.height > 0, let first = range.first, let last = range.last,
              let top = frames.rows[order[first]], let bottom = frames.rows[order[last]] else { return false }
        model?.viewportHeight = frames.height
        let size = min(Self.pageSize, range.count * 2)
        let grown: Range<Int>
        if hasLater, case .row(let id, _) = destination {
            guard let row = frames.rows[id] else { return false }
            guard bottom.maxY - row.minY < frames.height else { fitting = false; return false }
            grown = range.lowerBound..<min(order.count, range.lowerBound + size)
        } else {
            guard bottom.maxY - top.minY < frames.height, range.lowerBound > 0 else { fitting = false; return false }
            grown = max(0, range.upperBound - size)..<range.upperBound
        }
        guard grown != range, range.count < Self.pageSize else { fitting = false; return false }
        objectWillChange.send()
        range = grown
        mountedRange = grown
        let targetUpgraded = desiredVisibleUpgradedRange()
        upgradedRange = targetUpgraded
        deferNonTailTextViews = !isPoolActive || targetUpgraded != grown
        recordBuffer()
        settled = false
        revision += 1
        return true
    }

    /// The scroll view this viewport positions; set while its content is built.
    func attach(_ proxy: any ChatScrolling) { self.proxy = proxy }

    /// The underlying macOS scroll view (or test stand-in) used for pixel-exact anchor preservation.
    func attachScrollAdjuster(_ adjuster: (any ChatScrollOffsetAdjusting)?) {
        self.scrollAdjuster = adjuster
    }

    func attachScrollObserver(_ observer: ChatScrollObserverNSView, scrollView: NSScrollView) {
        self.scrollObserver = observer
        self.observedScrollView = scrollView
        self.scrollAdjuster = scrollView
    }

    func rowID(atWindowPoint point: NSPoint) -> UUID? {
        rowRegistry.rowID(atWindowPoint: point, order: order, range: mountedRange.clamped(to: 0..<order.count))
    }

    func liveScrollBegan() {
        inLiveScroll = true
        isActivelyScrolling = true
        rowRegistry.isActivelyScrolling = true
        scrollSettleTask?.cancel()
        scrollSettleTask = nil
    }

    func liveScrollEnded() {
        inLiveScroll = false
        scrollSettleTask?.cancel()
        scrollSettleTask = nil
        isActivelyScrolling = false
        rowRegistry.isActivelyScrolling = false
        scrollGeometryChanged(source: .settle)
        syncVisibleUpgradedRange(clearInteractions: true)
        scheduleOpeningExpansionIfNeeded()
    }

    private func noteScrollActivity() {
        isActivelyScrolling = true
        rowRegistry.isActivelyScrolling = true
        guard !inLiveScroll else { return }
        scrollSettleTask?.cancel()
        scrollSettleTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(140))
            guard !Task.isCancelled, let self, !self.inLiveScroll else { return }
            self.scrollSettleTask = nil
            self.isActivelyScrolling = false
            self.rowRegistry.isActivelyScrolling = false
            self.scrollGeometryChanged(source: .settle)
            self.syncVisibleUpgradedRange(clearInteractions: true)
            self.scheduleOpeningExpansionIfNeeded()
        }
    }

    private func scheduleDeferredLayoutPublish() {
        guard deferredLayoutTask == nil else { return }
        deferredLayoutTask = Task { @MainActor [weak self] in
            guard let self else { return }
            self.deferredLayoutTask = nil
            guard !Task.isCancelled else { return }
            self.scrollGeometryChanged(source: .deferredLayout)
        }
    }

    private func rowDidLayout(_ id: UUID) {
        let matchesPending = pendingAnchor.map {
            $0.rowID == id || $0.expectedRowID == id || $0.expectedRowIDs.contains(id)
        } ?? false
        let matchesSettling = settlingAnchor?.rowID == id
        if matchesPending || matchesSettling || waitingForRow == id || !settled || fitting {
            scrollGeometryChanged(source: .layout)
        }
    }

    func compensateAnchorBeforeDraw() {
        guard pendingAnchor != nil || settlingAnchor != nil,
              !isAdjustingScroll,
              let clipView = observedScrollView?.contentView,
              clipView.bounds.height > 0 else { return }
        _ = applyPendingAnchorFromRegistry(clipView: clipView)
    }

    func scrollGeometryChanged(source: ScrollGeometrySource) {
        if source == .bounds && isAdjustingScroll { return }
        guard let observer = scrollObserver,
              let scrollView = observedScrollView ?? observer.enclosingScrollView else { return }
        let clipView = scrollView.contentView
        let rectInClip = observer.convert(observer.bounds, to: clipView)
        let vis = clipView.bounds
        let height = vis.height
        guard height > 0 else { return }
        let start = clipView.isFlipped ? (rectInClip.minY - vis.minY) : (vis.maxY - rectInClip.maxY)
        let bottom = clipView.isFlipped ? (rectInClip.maxY - vis.minY) : (vis.maxY - rectInClip.minY)

        let previousMetrics = metrics
        // AppKit can clamp the clip to a shorter document before SwiftUI resizes
        // the observer. Both markers then appear to move down despite the clip
        // still being at the bottom. Wait for layout to supply matching frames.
        if source == .bounds, !inLiveScroll, previousMetrics.hasSample,
           abs(previousMetrics.bottom - previousMetrics.height) <= 1,
           start > previousMetrics.start + 0.5, bottom > height + 0.5,
           let document = scrollView.documentView,
           abs(clipView.documentVisibleRect.maxY - document.bounds.maxY) <= 1,
           document.isFlipped {
            return
        }
        metrics = ScrollMetrics(start: start, bottom: bottom, height: height, hasSample: true)
        visible.height = height
        visible.start = start
        visible.bottom = bottom
        holds = !observer.follow()

        if source == .bounds {
            if isPoolActive {
                noteScrollActivity()
                // Unpin on any genuine upward bounds translation (including discrete mouse wheels,
                // Accessibility/programmatic scrolls, or trackpad events that bypassed MessageSelection).
                // Requiring `bottom` to move down alongside `start` distinguishes user scrolling up
                // from a bottom-anchored content shrink clamping `clipView.bounds.origin.y`.
                if previousMetrics.hasSample,
                   start > previousMetrics.start + 0.5,
                   inLiveScroll || (settled && bottom > previousMetrics.bottom + 0.5) {
                    personScrolled(delta: start - previousMetrics.start)
                }
            }
        }

        // Synchronous AppKit scroll-offset compensation runs immediately even during `.layout`
        // so there is zero visual jump, while any SwiftUI ObservableObject mutations are deferred
        // to the next main-actor tick when triggered from AppKit layout/setFrameSize.
        if source == .layout {
            if applyPendingAnchorFromRegistry(clipView: clipView, source: source) { return }
            if placeInLayoutFromRegistry(height: height, bottom: bottom) { return }
            if !holds, !isActivelyScrolling, !inLiveScroll, destination == .latest,
               !(scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater),
               let conversation, model?.follows(conversation) == true,
               metrics.tailMovedOutOfView(since: previousMetrics),
               proxy != nil || observedScrollView != nil {
                scrollToBottomInAppKitOrProxy()
                return
            }
            if (conversation.flatMap { model?.returnsToNewest($0) } == true)
                || fitting
                || (waitingForRow.map { rowRegistry.isLaidOut($0) } == true)
                || settled {
                scheduleDeferredLayoutPublish()
            }
            return
        }

        if returnIfSent() { return }
        if source == .bounds {
            // Never compensate a pending anchor during user bounds scrolling (which would undo the
            // user's scroll); instead track the anchor's new viewport minY for the upcoming layout pass.
            updatePendingAnchorDuringUserScroll(clipView: clipView)
        } else if applyPendingAnchorFromRegistry(clipView: clipView, source: source) {
            return
        }
        let placedNow = placeInLayoutFromRegistry(height: height, bottom: bottom)
        if fitOpeningPageFromRegistry(clipView: clipView, height: height) || placedNow { return }
        if let waitingForRow, rowRegistry.isLaidOut(waitingForRow) {
            self.waitingForRow = nil
            objectWillChange.send()
            revision += 1
        } else if !holds, !isActivelyScrolling, !inLiveScroll, destination == .latest,
                  !(scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater),
                  let conversation, model?.follows(conversation) == true,
                  metrics.tailMovedOutOfView(since: previousMetrics) {
            if proxy != nil || observedScrollView != nil {
                scrollToBottomInAppKitOrProxy()
            } else if settled {
                latest()
            }
        } else if settled {
            reportFromRegistry(clipView: clipView, height: height, bottom: bottom, source: source)
            if source == .bounds {
                if holds, let vis = visibleIndexRange(),
                   !(upgradedRange.lowerBound <= vis.lowerBound && upgradedRange.upperBound > vis.upperBound) {
                    syncVisibleUpgradedRange(clearInteractions: false)
                }
                if previousMetrics.hasSample {
                    prefetchIfNeededMetrics(height: height, start: start, prevStart: previousMetrics.start,
                                            bottom: bottom, prevBottom: previousMetrics.bottom)
                }
            }
        }
    }

    private static func clipCoord(of clipView: NSClipView) -> CGFloat {
        clipView.isFlipped ? clipView.bounds.minY : -clipView.bounds.maxY
    }

    private static func isDocumentShrinkClamp(clipView: NSClipView, newDocHeight: CGFloat, lastDocHeight: CGFloat) -> Bool {
        guard lastDocHeight - newDocHeight > 0.5 else { return false }
        return abs(clipView.bounds.maxY - newDocHeight) <= 1.0 || clipView.bounds.origin.y <= 0.5
    }

    private func setPendingAnchor(
        rowID: UUID,
        oldMinY: CGFloat,
        expectedRowID: UUID,
        expectedRowIDs: [UUID],
        evictedRowID: UUID?,
        evictedRowIDs: [UUID]
    ) {
        clearSettlingAnchor()
        let clipView = observedScrollView?.contentView
        pendingAnchor = PendingAnchor(
            rowID: rowID,
            oldMinY: oldMinY,
            expectedRowID: expectedRowID,
            expectedRowIDs: expectedRowIDs,
            evictedRowID: evictedRowID,
            evictedRowIDs: evictedRowIDs,
            lastClipCoord: clipView.map(Self.clipCoord(of:)),
            lastDocHeight: observedScrollView?.documentView?.frame.height
        )
        if clipView != nil {
            scrollObserver?.observeAnchorRow(rowRegistry.view(for: rowID))
            scrollObserver?.needsLayout = true
        }
    }

    private func clearPendingAnchor() {
        pendingAnchor = nil
        if settlingAnchor == nil {
            scrollObserver?.clearAnchorRowObservation()
        }
    }

    private func installSettlingAnchor(
        rowID: UUID,
        targetMinY: CGFloat,
        appliedDelta: CGFloat,
        clipView: NSClipView,
        duration: TimeInterval = ChatViewport.settlingAnchorDuration
    ) {
        guard isPoolActive else {
            clearSettlingAnchor()
            return
        }
        let hasUnmountedTail = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        let followingTail = destination == .latest && !hasUnmountedTail
            && conversation.flatMap({ model?.follows($0) }) == true
        guard !followingTail else {
            clearSettlingAnchor()
            return
        }
        settlingAnchor = SettlingAnchor(
            rowID: rowID,
            targetMinY: targetMinY,
            lastClipCoord: Self.clipCoord(of: clipView),
            lastDocHeight: observedScrollView?.documentView?.frame.height ?? 0,
            appliedDelta: appliedDelta,
            expiresAt: Date.now.addingTimeInterval(duration)
        )
        scrollObserver?.observeAnchorRow(rowRegistry.view(for: rowID))
        scheduleSettlingAnchorCleanup(after: duration)
    }

    private func beginHeightSettlingAnchor(within targetRange: Range<Int>, duration: TimeInterval = ChatViewport.settlingAnchorDuration) {
        guard isPoolActive, scrollObserver != nil, pendingAnchor == nil,
              let clipView = observedScrollView?.contentView, clipView.bounds.height > 0 else { return }
        let hasUnmountedTail = mountedRange.upperBound < order.count
        let followingTail = destination == .latest && !hasUnmountedTail
            && conversation.flatMap({ model?.follows($0) }) == true
        guard !followingTail else { return }
        if var existing = settlingAnchor,
           let idx = order.firstIndex(of: existing.rowID),
           targetRange.contains(idx),
           rowRegistry.frame(for: existing.rowID, in: clipView) != nil {
            existing.expiresAt = max(existing.expiresAt, Date.now.addingTimeInterval(duration))
            settlingAnchor = existing
            scrollObserver?.observeAnchorRow(rowRegistry.view(for: existing.rowID))
            scheduleSettlingAnchorCleanup(after: duration)
            return
        }
        guard let anchor = pickAnchor(within: targetRange) else { return }
        installSettlingAnchor(
            rowID: anchor.id,
            targetMinY: anchor.minY,
            appliedDelta: 0,
            clipView: clipView,
            duration: duration
        )
    }

    private func clearSettlingAnchor() {
        settlingAnchor = nil
        settlingAnchorCleanupTask?.cancel()
        settlingAnchorCleanupTask = nil
        if pendingAnchor == nil {
            scrollObserver?.clearAnchorRowObservation()
        }
    }

    private func scheduleSettlingAnchorCleanup(after duration: TimeInterval) {
        settlingAnchorCleanupTask?.cancel()
        let ms = max(50, Int(duration * 1000) + 50)
        settlingAnchorCleanupTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(ms))
            guard !Task.isCancelled, let self else { return }
            if let settling = self.settlingAnchor, Date.now >= settling.expiresAt {
                self.clearSettlingAnchor()
            }
        }
    }

    private func applyAnchorScrollDelta(_ deltaY: CGFloat, anchorRowID: UUID, clipView: NSClipView) -> CGFloat {
        guard abs(deltaY) > 0.5 else { return 0 }
        let adjuster = scrollAdjuster ?? observedScrollView ?? clipView.enclosingScrollView
        if let adjuster {
            isAdjustingScroll = true
            let applied = adjuster.adjustVerticalScroll(by: deltaY)
            isAdjustingScroll = false
            if abs(applied) > 0.5 {
                metrics.start -= applied
                metrics.bottom -= applied
                visible.start = metrics.start
                visible.bottom = metrics.bottom
            }
            return applied
        }
        if let proxy {
            proxy.scrollTo(anchorRowID, anchor: .top)
            return deltaY
        }
        return 0
    }

    private func updatePendingAnchorDuringUserScroll(clipView: NSClipView) {
        let currentClipCoord = Self.clipCoord(of: clipView)
        let currentDocHeight = observedScrollView?.documentView?.frame.height ?? 0
        if var pending = pendingAnchor {
            if Date.now.timeIntervalSince(pending.createdAt) > Self.pendingAnchorTimeout {
                clearPendingAnchor()
            } else if pending.expectedRowID == pending.rowID, pending.evictedRowID == nil, pending.evictedRowIDs.isEmpty {
                // Clear any legacy already-laid-out upgrade anchor immediately so user scroll is never undone.
                clearPendingAnchor()
            } else {
                if let prevClip = pending.lastClipCoord {
                    let clipDelta = currentClipCoord - prevClip
                    let shrinkClamped = Self.isDocumentShrinkClamp(
                        clipView: clipView,
                        newDocHeight: currentDocHeight,
                        lastDocHeight: pending.lastDocHeight ?? currentDocHeight
                    )
                    if !shrinkClamped, abs(clipDelta) > 0.001 {
                        pending.oldMinY -= clipDelta
                    }
                }
                pending.lastClipCoord = currentClipCoord
                pending.lastDocHeight = currentDocHeight
                pendingAnchor = pending
            }
        }
        if var settling = settlingAnchor {
            if Date.now >= settling.expiresAt {
                clearSettlingAnchor()
            } else {
                let clipDelta = currentClipCoord - settling.lastClipCoord
                let shrinkClamped = Self.isDocumentShrinkClamp(
                    clipView: clipView,
                    newDocHeight: currentDocHeight,
                    lastDocHeight: settling.lastDocHeight
                )
                if !shrinkClamped, abs(clipDelta) > 0.001 {
                    settling.targetMinY -= clipDelta
                }
                settling.lastClipCoord = currentClipCoord
                settling.lastDocHeight = currentDocHeight
                settlingAnchor = settling
            }
        }
    }

    private func applySettlingAnchorFromRegistry(clipView: NSClipView) -> Bool {
        guard var settling = settlingAnchor else { return false }
        if Date.now >= settling.expiresAt {
            clearSettlingAnchor()
            return false
        }
        guard let newMinY = rowRegistry.frame(for: settling.rowID, in: clipView)?.minY else {
            clearSettlingAnchor()
            return false
        }
        let currentClipCoord = Self.clipCoord(of: clipView)
        let currentDocHeight = observedScrollView?.documentView?.frame.height ?? settling.lastDocHeight
        let clipDelta = currentClipCoord - settling.lastClipCoord
        let shrinkClamped = Self.isDocumentShrinkClamp(
            clipView: clipView,
            newDocHeight: currentDocHeight,
            lastDocHeight: settling.lastDocHeight
        )
        if !shrinkClamped, abs(clipDelta) > 0.5 {
            // Clip view moved externally without a `.bounds` event (e.g. notifications suppressed);
            // rebase `targetMinY` instead of fighting the scroll position.
            settling.targetMinY -= clipDelta
        }
        let deltaY = newMinY - settling.targetMinY
        var didAdjust = false
        if abs(deltaY) > 0.5 {
            let applied = applyAnchorScrollDelta(deltaY, anchorRowID: settling.rowID, clipView: clipView)
            if abs(applied) > 0.5 {
                settling.appliedDelta += applied
                lastCompensationDelta = settling.appliedDelta
                settling.expiresAt = max(settling.expiresAt, Date.now.addingTimeInterval(0.35))
                didAdjust = true
            }
        }
        settling.lastClipCoord = Self.clipCoord(of: clipView)
        settling.lastDocHeight = observedScrollView?.documentView?.frame.height ?? settling.lastDocHeight
        settlingAnchor = settling
        return didAdjust
    }

    private func applyPendingAnchorFromRegistry(clipView: NSClipView, source: ScrollGeometrySource = .layout) -> Bool {
        if var pending = pendingAnchor {
            if Date.now.timeIntervalSince(pending.createdAt) > Self.pendingAnchorTimeout {
                clearPendingAnchor()
                if rowRegistry.frame(for: pending.rowID, in: clipView) != nil {
                    installSettlingAnchor(
                        rowID: pending.rowID,
                        targetMinY: pending.oldMinY,
                        appliedDelta: pending.appliedDelta,
                        clipView: clipView,
                        duration: 0.3
                    )
                }
                return applySettlingAnchorFromRegistry(clipView: clipView)
            }

            // Compensate immediately if the anchor row has already shifted in layout,
            // NEVER overwriting `pending.oldMinY` while waiting for expected/evicted rows.
            var didAdjust = false
            if let newMinY = rowRegistry.frame(for: pending.rowID, in: clipView)?.minY {
                let deltaY = newMinY - pending.oldMinY
                if abs(deltaY) > 0.5 {
                    let applied = applyAnchorScrollDelta(deltaY, anchorRowID: pending.rowID, clipView: clipView)
                    if abs(applied) > 0.5 {
                        pending.appliedDelta += applied
                        lastCompensationDelta = pending.appliedDelta
                        didAdjust = true
                    }
                }
            }
            pending.lastClipCoord = Self.clipCoord(of: clipView)
            pending.lastDocHeight = observedScrollView?.documentView?.frame.height ?? pending.lastDocHeight

            let expectedPresent = pending.expectedRowIDs.isEmpty
                ? rowRegistry.isLaidOut(pending.expectedRowID)
                : pending.expectedRowIDs.allSatisfy { rowRegistry.isLaidOut($0) }
            let evictedGone = pending.evictedRowIDs.isEmpty
                ? (pending.evictedRowID.map { !rowRegistry.contains($0) } ?? true)
                : pending.evictedRowIDs.allSatisfy { !rowRegistry.contains($0) }

            guard expectedPresent && evictedGone else {
                pendingAnchor = pending
                return didAdjust
            }

            // If documentView hadn't finished growing yet and constrainBoundsRect clamped our adjustment,
            // keep `pendingAnchor` alive during `.layout` so the doc-resize pass finishes compensating.
            if source == .layout,
               let postMinY = rowRegistry.frame(for: pending.rowID, in: clipView)?.minY,
               abs(postMinY - pending.oldMinY) > 1.0 {
                pendingAnchor = pending
                scheduleDeferredLayoutPublish()
                return didAdjust
            }

            lastCompensationDelta = pending.appliedDelta
            pendingAnchor = nil
            installSettlingAnchor(
                rowID: pending.rowID,
                targetMinY: pending.oldMinY,
                appliedDelta: pending.appliedDelta,
                clipView: clipView
            )
            return didAdjust
        }
        return applySettlingAnchorFromRegistry(clipView: clipView)
    }

    private func scrollToBottomInAppKitOrProxy() {
        if let scrollView = observedScrollView, let observer = scrollObserver {
            let clip = scrollView.contentView
            let rectInClip = observer.convert(observer.bounds, to: clip)
            let vis = clip.bounds
            let bottom = clip.isFlipped ? (rectInClip.maxY - vis.minY) : (vis.maxY - rectInClip.minY)
            let delta = bottom - vis.height
            if abs(delta) > 0.5 {
                isAdjustingScroll = true
                let applied = scrollView.adjustVerticalScroll(by: delta)
                isAdjustingScroll = false
                if abs(applied) > 0.5 {
                    metrics.start -= applied
                    metrics.bottom -= applied
                    visible.start = metrics.start
                    visible.bottom = metrics.bottom
                }
            }
            return
        }
        if let proxy {
            proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
        }
    }

    private func placeInLayoutFromRegistry(height: CGFloat, bottom: CGFloat) -> Bool {
        guard !settled, placed != revision, height > 0, let scrollView = observedScrollView else { return false }
        switch destination {
        case .latest:
            if let conversation, model?.hasPendingJump(conversation) == true { return false }
            scrollToBottomInAppKitOrProxy()
        case let .row(message, anchor):
            guard let rowFrame = rowRegistry.frame(for: message, in: scrollView.contentView) else { return false }
            let targetMinY: CGFloat = switch anchor {
            case .top: 0
            case .bottom: height - rowFrame.height
            default: (height - rowFrame.height) / 2
            }
            let delta = rowFrame.minY - targetMinY
            if abs(delta) > 0.5 {
                isAdjustingScroll = true
                let applied = scrollView.adjustVerticalScroll(by: delta)
                isAdjustingScroll = false
                if abs(applied) > 0.5 {
                    metrics.start -= applied
                    metrics.bottom -= applied
                    visible.start = metrics.start
                    visible.bottom = metrics.bottom
                }
            }
        case .archive: return false
        }
        placed = revision
        let shouldSettle: Bool
        if waitingForRow != nil {
            waitingForRow = nil
            shouldSettle = true
        } else if case .latest = destination {
            shouldSettle = true
        } else {
            shouldSettle = false
        }
        if shouldSettle {
            let request = revision
            Task { @MainActor [weak self] in
                await Task.yield()
                guard let self, request == self.revision, !self.settled else { return }
                self.settle()
            }
        }
        scheduleOpeningExpansionIfNeeded()
        return true
    }

    private func fitOpeningPageFromRegistry(clipView: NSClipView, height: CGFloat) -> Bool {
        guard fitting, height > 0, let first = mountedRange.first, let last = mountedRange.last,
              let top = rowRegistry.frame(for: order[first], in: clipView),
              let bottom = rowRegistry.frame(for: order[last], in: clipView) else { return false }
        model?.viewportHeight = height
        guard mountedRange.lowerBound <= openingMountedLowerBound() else {
            if bottom.maxY - top.minY >= height { fitting = false }
            return false
        }
        let size = min(Self.pageSize, range.count * 2)
        let grown: Range<Int>
        if hasLater, case .row(let id, _) = destination {
            guard let row = rowRegistry.frame(for: id, in: clipView) else { return false }
            guard bottom.maxY - row.minY < height else { fitting = false; return false }
            grown = range.lowerBound..<min(order.count, range.lowerBound + size)
        } else {
            guard bottom.maxY - top.minY < height, range.lowerBound > 0 else { fitting = false; return false }
            grown = max(0, range.upperBound - size)..<range.upperBound
        }
        guard grown != range, range.count < Self.pageSize else { fitting = false; return false }
        objectWillChange.send()
        range = grown
        let nextMounted = scrollObserver != nil && grown.count > Self.maxMountedWindow
            ? max(grown.lowerBound, grown.upperBound - Self.maxMountedWindow)..<grown.upperBound
            : grown
        mountedRange = nextMounted
        let targetUpgraded = desiredVisibleUpgradedRange()
        upgradedRange = targetUpgraded
        deferNonTailTextViews = !isPoolActive || targetUpgraded != nextMounted
        recordBuffer()
        settled = false
        revision += 1
        return true
    }

    private func reportFromRegistry(clipView: NSClipView, height: CGFloat, bottom: CGFloat, source: ScrollGeometrySource) {
        guard let conversation, height > 0 else { return }
        if let page = archivePage,
           let focus = rowRegistry.archiveFocusFrame(in: clipView),
           focus.maxY > 0 && focus.minY < height {
            model?.readingArchive(conversation, key: page.key)
            return
        }
        let hasUnmountedTail = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        let atBottom = !hasUnmountedTail && bottom <= height + Self.bottomTolerance && bottom >= 0
        if atBottom, destination != .latest { destination = .latest }
        if atBottom, destination == .latest, model?.follows(conversation) == true {
            clearSettlingAnchor()
        }
        guard let model else { return }
        switch model.observed(conversation, atBottom: atBottom,
                              following: destination == .latest && model.follows(conversation),
                              holds: holds, hasLater: hasUnmountedTail) {
        case .record:
            if atBottom {
                if model.away[conversation] != nil || model.positions[conversation] != nil || model.scrolledUp(conversation) {
                    model.saw(conversation, top: nil, atBottom: true)
                }
            } else {
                let now = CACurrentMediaTime()
                let flippedAway = model.away[conversation] == nil
                let shouldSaveTop = flippedAway || source == .settle || (now - lastPositionSaveTime >= 0.15)
                if shouldSaveTop {
                    lastPositionSaveTime = now
                    let activeRange = mountedRange.clamped(to: 0..<order.count)
                    let top = rowRegistry.firstVisibleRowID(in: order, range: activeRange, clipView: clipView, viewportHeight: height)
                    model.saw(conversation, top: top, atBottom: false)
                }
            }
        case .scrollToBottom:
            scrollToBottomInAppKitOrProxy()
        case .newestPage: latest()
        case .hold: break
        }
    }

    private func prefetchIfNeededMetrics(height: CGFloat, start: CGFloat, prevStart: CGFloat, bottom: CGFloat, prevBottom: CGFloat) {
        guard settled, pendingAnchor == nil, height > 0 else { return }
        let margin = Self.prefetchMargin(for: height)
        let canLoadEarlier = scrollObserver != nil ? mountedRange.lowerBound > 0 : hasEarlier
        let canLoadLater = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        if canLoadEarlier, start > prevStart + 0.5, start > -margin,
           !(destination == .latest && !hasLater && conversation.flatMap { model?.follows($0) } == true) {
            if scrollObserver != nil {
                slideMountedEarlier()
            } else {
                growEarlier()
            }
            return
        }
        if canLoadLater, bottom < prevBottom - 0.5, bottom < height + margin {
            if scrollObserver != nil {
                slideMountedLater()
            } else {
                growLater()
            }
        }
    }

    /// Scrolls to the destination in the layout that first measured its row, before that layout is drawn. The
    /// opening task would otherwise scroll a frame later: the chat drew at the top of its page first, then moved.
    private func placeInLayout(_ frames: ChatVisibleRows) -> Bool {
        guard !settled, placed != revision, frames.height > 0, let proxy else { return false }
        switch destination {
        case .latest:
            if let conversation, model?.hasPendingJump(conversation) == true { return false }
            guard frames.bottom != nil else { return false }
            proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
        case let .row(message, anchor):
            guard frames.rows[message] != nil else { return false }
            proxy.scrollTo(message, anchor: anchor)
        case .archive: return false
        }
        placed = revision
        // The opening task already ran and waits for this row: the scroll is done here, so the opening settles after
        // it, as the task would have. A chat that fits the view does not scroll, and no later layout would settle it.
        if waitingForRow != nil {
            waitingForRow = nil
            let request = revision
            Task { @MainActor [weak self] in
                await Task.yield()
                guard let self, request == self.revision, !self.settled else { return }
                self.settle()
            }
        }
        scheduleOpeningExpansionIfNeeded()
        return true
    }

    private func resetTransientScrollState() {
        cancelOpeningExpansion()
        scrollSettleTask?.cancel()
        scrollSettleTask = nil
        deferredLayoutTask?.cancel()
        deferredLayoutTask = nil
        inLiveScroll = false
        isActivelyScrolling = false
        rowRegistry.isActivelyScrolling = false
        pendingAnchor = nil
        clearSettlingAnchor()
        isAdjustingScroll = false
    }

    private func resyncScrollAttachmentAndLayout() {
        if let scrollObserver {
            scrollObserver.syncObservation()
            scrollObserver.needsLayout = true
        }
        if let scrollView = observedScrollView ?? scrollObserver?.enclosingScrollView {
            scrollAdjuster = scrollView
            scrollView.contentView.needsLayout = true
            scrollView.documentView?.needsLayout = true
            scrollView.layoutSubtreeIfNeeded()
        }
        scrollGeometryChanged(source: .layout)
    }

    func setPoolActive(_ active: Bool) {
        guard isPoolActive != active else { return }
        isPoolActive = active
        if active {
            // Clear any stale transient scroll state or pendingAnchor left behind by an interrupted
            // hidden demote (e.g. deactivate -> immediate reactivate before demoteTask flushed).
            resetTransientScrollState()
            let targetUpgraded: Range<Int>
            if upgradedRange.isEmpty,
               !mountedRange.isEmpty,
               destination == .latest,
               conversation.flatMap({ model?.follows($0) }) != false {
                // Fast reveal: seed only the newest tail row synchronously so warm switches stay
                // within the single-frame latency budget, then upgrade the remaining visible buffer
                // asynchronously via scheduleOpeningExpansionIfNeeded().
                targetUpgraded = (mountedRange.upperBound - 1)..<mountedRange.upperBound
            } else {
                targetUpgraded = desiredVisibleUpgradedRange()
            }
            let nextDefer = targetUpgraded != mountedRange
            if upgradedRange != targetUpgraded || deferNonTailTextViews != nextDefer {
                objectWillChange.send()
                upgradedRange = targetUpgraded
                deferNonTailTextViews = nextDefer
            }
            resyncScrollAttachmentAndLayout()
            if placed == revision, !settled {
                settle()
            }
            scheduleOpeningExpansionIfNeeded()
        } else {
            demoteForHiddenPool()
        }
    }

    /// Shrinks a hidden pooled slot to a compact tail/visible window (~12 rows) with all text runs deferred
    /// so hidden slots hold ~0 `NSTextView`s while keeping instant visual reveal ready on switch back.
    private func demoteForHiddenPool() {
        resetTransientScrollState()
        interactionUpgradedIDs.removeAll()
        let mounted = mountedRange.clamped(to: 0..<order.count)
        let compactMounted: Range<Int>
        if mounted.count > Self.hiddenDemoteTailWindow {
            if destination == .latest, conversation.flatMap({ model?.follows($0) }) != false {
                compactMounted = (mounted.upperBound - Self.hiddenDemoteTailWindow)..<mounted.upperBound
            } else if let vis = visibleIndexRange() {
                let visCount = vis.upperBound - vis.lowerBound + 1
                let span = max(Self.hiddenDemoteTailWindow, visCount + Self.visibleUpgradeBuffer * 2)
                var lower = max(mounted.lowerBound, vis.lowerBound - Self.visibleUpgradeBuffer)
                let upper = min(mounted.upperBound, lower + span)
                lower = max(mounted.lowerBound, upper - span)
                compactMounted = lower..<upper
            } else {
                compactMounted = (mounted.upperBound - Self.hiddenDemoteTailWindow)..<mounted.upperBound
            }
        } else {
            compactMounted = mounted
        }
        let nextUpgraded = compactMounted.upperBound..<compactMounted.upperBound
        if scrollObserver != nil, compactMounted != mounted, let anchor = pickAnchor(within: compactMounted) {
            let evicted: UUID? = compactMounted.lowerBound > mounted.lowerBound
                ? order[mounted.lowerBound]
                : (compactMounted.upperBound < mounted.upperBound ? order[mounted.upperBound - 1] : nil)
            pendingAnchor = PendingAnchor(
                rowID: anchor.id,
                oldMinY: anchor.minY,
                expectedRowID: anchor.id,
                evictedRowID: evicted
            )
        }
        if mountedRange != compactMounted || upgradedRange != nextUpgraded || !deferNonTailTextViews {
            objectWillChange.send()
            mountedRange = compactMounted
            upgradedRange = nextUpgraded
            deferNonTailTextViews = true
        }
    }

    func clearPendingAnchorAfterHiddenDemote() {
        resetTransientScrollState()
    }

    func syncForPoolReveal(order: [UUID], model: ChatScrollModel, rows: [ChatMessage], revision: Int?, follow: Bool) {
        guard let conversation else { return }
        if self.order != order || self.historyRevision != revision {
            let delta = order.count - self.order.count
            show(conversation, order: order, model: model, rows: rows, revision: revision)
            if delta > 0 {
                shownCountForArrived = order.count
                arrived(delta, follow: follow)
                resyncScrollAttachmentAndLayout()
                return
            }
        }
        resyncScrollAttachmentAndLayout()
        if follow, !model.hasPendingJump(conversation), model.follows(conversation) {
            if hasLater || destination != .latest {
                latest()
            } else if visible.height > 0, visible.bottom.map({ $0 > visible.height + Self.bottomTolerance }) == true {
                scrollToBottomInAppKitOrProxy()
            }
        }
    }

    func cancelOpeningExpansion() {
        openingExpandTask?.cancel()
        openingExpandTask = nil
    }

    private func scheduleOpeningExpansionIfNeeded() {
        let needsMountExpand = mountedRange.lowerBound > openingMountedLowerBound()
        let needsTextUpgrade = upgradedRange != desiredVisibleUpgradedRange()
        guard isPoolActive, needsMountExpand || needsTextUpgrade, openingExpandTask == nil else { return }
        let targetConversation = conversation
        if let targetConversation { model?.setOpeningExpansion(true, for: targetConversation) }
        openingExpandToken &+= 1
        let token = openingExpandToken
        openingExpandTask = Task { @MainActor [weak self] in
            defer {
                if let self {
                    if let targetConversation { self.model?.setOpeningExpansion(false, for: targetConversation) }
                    if self.openingExpandToken == token {
                        self.openingExpandTask = nil
                    }
                }
            }
            // Wait briefly so rapid bot switches never allocate or tear down off-screen rows for skipped chats.
            try? await Task.sleep(for: .milliseconds(120))
            var anchorWaits = 0
            while !Task.isCancelled {
                guard let self, self.isPoolActive, self.conversation == targetConversation,
                      self.mountedRange.lowerBound > self.openingMountedLowerBound() else { break }
                // Once the user scrolls up away from the tail, yield control to on-demand
                // `slideMountedEarlier()` instead of clobbering scroll position with background batches.
                if let conv = targetConversation,
                   self.model?.scrolledUp(conv) == true || self.model?.away[conv] != nil || self.model?.hasPendingJump(conv) == true {
                    break
                }
                if self.isActivelyScrolling || self.inLiveScroll {
                    try? await Task.sleep(for: .milliseconds(30))
                    continue
                }
                if await self.waitForOpeningAnchor(maxWaits: 30, waits: &anchorWaits, clearWhenExhausted: true) { continue }
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled, self.isPoolActive, self.conversation == targetConversation else { break }
                if let conv = targetConversation,
                   self.model?.scrolledUp(conv) == true || self.model?.away[conv] != nil || self.model?.hasPendingJump(conv) == true {
                    break
                }
                if self.isActivelyScrolling || self.inLiveScroll || self.shouldDeferForOpeningAnchor() { continue }
                let oldMounted = self.mountedRange
                let targetLower = self.openingMountedLowerBound()
                let nextLower = max(targetLower, oldMounted.lowerBound - Self.openingExpandBatch)
                guard nextLower < oldMounted.lowerBound else { break }
                let newMounted = nextLower..<oldMounted.upperBound
                self.recordOpeningAnchor(within: newMounted, expectedRowID: self.order[nextLower], expectedRowIDs: Array(self.order[nextLower..<oldMounted.lowerBound]))
                let prevUpgraded = self.deferNonTailTextViews ? self.upgradedRange : oldMounted
                self.upgradedRange = prevUpgraded.clamped(to: newMounted)
                if self.upgradedRange != newMounted {
                    self.deferNonTailTextViews = true
                }
                self.objectWillChange.send()
                self.mountedRange = newMounted
            }
            anchorWaits = 0
            while !Task.isCancelled {
                guard let self, self.isPoolActive, self.conversation == targetConversation else { break }
                if self.isActivelyScrolling || self.inLiveScroll { break }
                if await self.waitForOpeningAnchor(maxWaits: 30, waits: &anchorWaits, clearWhenExhausted: true) { continue }
                break
            }
            // Upgrade strictly the visible viewport rows (+/- visibleUpgradeBuffer) and demote offscreen rows;
            // never eagerly upgrade all mounted rows.
            while !Task.isCancelled {
                guard let self, self.isPoolActive, self.conversation == targetConversation else { break }
                let target = self.desiredVisibleUpgradedRange()
                if self.upgradedRange == target {
                    let nextDefer = target != self.mountedRange
                    if self.deferNonTailTextViews != nextDefer {
                        self.objectWillChange.send()
                        self.deferNonTailTextViews = nextDefer
                    }
                    break
                }
                if self.isActivelyScrolling || self.inLiveScroll {
                    try? await Task.sleep(for: .milliseconds(30))
                    continue
                }
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled, self.isPoolActive, self.conversation == targetConversation else { break }
                if self.isActivelyScrolling || self.inLiveScroll { continue }
                if self.pendingAnchor != nil {
                    self.pendingAnchor = nil
                }
                let latestTarget = self.desiredVisibleUpgradedRange()
                let trimmed = self.upgradedRange.clamped(to: latestTarget)
                let nextUpgraded: Range<Int>
                if trimmed.isEmpty {
                    let seedUpper = min(latestTarget.upperBound, latestTarget.lowerBound + Self.openingUpgradeBatch)
                    nextUpgraded = latestTarget.lowerBound..<seedUpper
                } else if trimmed.lowerBound > latestTarget.lowerBound {
                    nextUpgraded = max(latestTarget.lowerBound, trimmed.lowerBound - Self.openingUpgradeBatch)..<trimmed.upperBound
                } else if trimmed.upperBound < latestTarget.upperBound {
                    nextUpgraded = trimmed.lowerBound..<min(latestTarget.upperBound, trimmed.upperBound + Self.openingUpgradeBatch)
                } else {
                    nextUpgraded = latestTarget
                }
                let followingTail = self.destination == .latest
                    && targetConversation.flatMap({ self.model?.follows($0) }) == true
                if !followingTail {
                    self.beginHeightSettlingAnchor(within: self.mountedRange)
                }
                self.objectWillChange.send()
                self.upgradedRange = nextUpgraded
                self.deferNonTailTextViews = nextUpgraded != self.mountedRange
            }
        }
    }

    private func shouldDeferForOpeningAnchor() -> Bool {
        guard let pending = pendingAnchor else { return false }
        if Date.now.timeIntervalSince(pending.createdAt) > Self.pendingAnchorTimeout {
            pendingAnchor = nil
            return false
        }
        return true
    }

    private func waitForOpeningAnchor(maxWaits: Int, waits: inout Int, clearWhenExhausted: Bool) async -> Bool {
        guard shouldDeferForOpeningAnchor() else {
            waits = 0
            return false
        }
        if waits < maxWaits {
            waits += 1
            try? await Task.sleep(for: .milliseconds(12))
            return true
        }
        if clearWhenExhausted {
            pendingAnchor = nil
        }
        waits = 0
        return false
    }

    private func recordOpeningAnchor(within newRange: Range<Int>, expectedRowID: UUID, expectedRowIDs: [UUID] = []) {
        guard let anchor = pickAnchor(within: newRange) else { return }
        setPendingAnchor(
            rowID: anchor.id,
            oldMinY: anchor.minY,
            expectedRowID: expectedRowID,
            expectedRowIDs: expectedRowIDs,
            evictedRowID: nil,
            evictedRowIDs: []
        )
    }

    private func report() {
        guard let conversation, visible.height > 0 else { return }
        if let page = archivePage, let focus = visible.archiveFocus, focus.maxY > 0 && focus.minY < visible.height {
            model?.readingArchive(conversation, key: page.key)
            return
        }
        let top = range.lazy.map { self.order[$0] }.first { id in
            guard let frame = visible.rows[id] else { return false }
            return frame.maxY > 0 && frame.minY < visible.height
        }
        let bottom = !hasLater && visible.bottom.map { $0 <= visible.height + Self.bottomTolerance && $0 >= 0 } == true
        // Back at the newest by hand, after a found message or a page crossing: the chat follows its newest again.
        if bottom, destination != .latest { destination = .latest }
        guard let model else { return }
        switch model.observed(conversation, atBottom: bottom, following: destination == .latest && model.follows(conversation),
                              holds: holds, hasLater: hasLater) {
        case .record: model.saw(conversation, top: top, atBottom: bottom)
        case .scrollToBottom: proxy?.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
        case .newestPage: latest()
        case .hold: break
        }
    }

    func observeShownCount(_ count: Int, for id: UUID, follow: Bool = true) {
        guard conversation == id else { return }
        let previous = shownCountForArrived ?? count
        shownCountForArrived = count
        let delta = count - previous
        if delta > 0 { arrived(delta, follow: follow) }
    }

    func arrived(_ count: Int, follow: Bool = true) {
        guard let conversation, count > 0 else { return }
        if returnIfSent() { return }
        _ = beginOpening()
        if model?.arrived(conversation, count: count) == true, follow { latest() }
    }

    /// The person sent into this chat from outside the composer (ChatScrollModel.personSent): go to the newest, even
    /// from an earlier page or with a text selection, exactly as the composer's send does.
    private func returnIfSent() -> Bool {
        guard let conversation, model?.takeSent(conversation) == true else { return false }
        latest()
        return true
    }

    func grew(proxy: any ChatScrolling) {
        let hasUnmountedTail = scrollObserver != nil ? mountedRange.upperBound < order.count : hasLater
        guard isPoolActive,
              settled,
              !isActivelyScrolling,
              !inLiveScroll,
              !isAdjustingScroll,
              !holds,
              pendingAnchor == nil,
              destination == .latest,
              !hasUnmountedTail,
              let conversation,
              model?.follows(conversation) == true else { return }
        // Prefer synchronous AppKit adjustment (which sets `isAdjustingScroll = true`) when an
        // observed scroll view is attached, avoiding async SwiftUI proxy bounds churn that would
        // falsely mark `isActivelyScrolling` during 60ms token streaming.
        if observedScrollView != nil {
            scrollToBottomInAppKitOrProxy()
        } else {
            proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
        }
    }
}

/// What scrolls a transcript: the view's ScrollViewProxy, or a recording stand-in in tests.
@MainActor protocol ChatScrolling { func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) }
extension ScrollViewProxy: ChatScrolling {}

/// Pixel-exact vertical scroll offset adjuster backed by `NSScrollView` in the app or a mock in tests.
@MainActor protocol ChatScrollOffsetAdjusting: AnyObject {
    /// Scrolls the viewport downward by `deltaY` points (so content moves visually upward by `-deltaY`).
    /// Returns the actual applied shift in viewport points after clamping to document bounds.
    @discardableResult
    func adjustVerticalScroll(by deltaY: CGFloat) -> CGFloat
}

extension NSScrollView: ChatScrollOffsetAdjusting {
    @discardableResult
    func adjustVerticalScroll(by deltaY: CGFloat) -> CGFloat {
        guard abs(deltaY) > 0.5 else { return 0 }
        let clip = contentView
        let sign: CGFloat = clip.isFlipped ? 1 : -1
        let before = clip.bounds.origin.y
        let next = clip.constrainBoundsRect(clip.bounds.offsetBy(dx: 0, dy: sign * deltaY))
        clip.scroll(to: next.origin)
        reflectScrolledClipView(clip)
        return (next.origin.y - before) * sign
    }
}

enum ChatScrollAnchor: Hashable { case imported(String); static let bottom = "bottom"; static let space = "chatScrollViewport" }

struct ChatVisibleRows: Equatable {
    var rows: [UUID: CGRect] = [:]
    var archiveFocus: CGRect?
    var start: CGFloat?
    var bottom: CGFloat?
    var height: CGFloat = 0

    mutating func shiftVertically(by dy: CGFloat) {
        guard dy != 0 else { return }
        if let start { self.start = start + dy }
        if let bottom { self.bottom = bottom + dy }
        if let archiveFocus { self.archiveFocus = archiveFocus.offsetBy(dx: 0, dy: dy) }
        for (id, rect) in rows {
            rows[id] = rect.offsetBy(dx: 0, dy: dy)
        }
    }

    func tailMovedOutOfView(since old: Self) -> Bool {
        guard height > 0, old.height > 0, let bottom, let start, let oldStart = old.start, let oldBottom = old.bottom,
              bottom > height + ChatViewport.bottomTolerance else { return false }
        // A wheel or scrollbar move translates both markers together. Text, media and
        // tool rows change their separation; opening composer controls shrinks the viewport.
        return bottom - start > oldBottom - oldStart + 0.5 || height < old.height - 0.5
    }
}
@MainActor enum ChatScrollProfiler {
    nonisolated(unsafe) static var chatFramesReduceCount = 0
    static var viewportMeasuredCount = 0
    static var chatViewBodyCount = 0
    static var sidebarViewBodyCount = 0
    static var messageRowBodyCount = 0
    static var selectableRowBodyCount = 0
    static var prefetchCount = 0

    static func reset() {
        chatFramesReduceCount = 0
        viewportMeasuredCount = 0
        chatViewBodyCount = 0
        sidebarViewBodyCount = 0
        messageRowBodyCount = 0
        selectableRowBodyCount = 0
        prefetchCount = 0
    }
}

private struct ArchiveFocusModifier: ViewModifier {
    @Environment(\.chatRowRegistry) private var registry
    let isFocused: Bool

    func body(content: Content) -> some View {
        content.background {
            if isFocused {
                ChatRowAnchorView(archiveFocus: true, registry: registry)
            }
        }
    }
}

private struct ChatRowModifier: ViewModifier {
    @Environment(\.chatRowRegistry) private var registry
    let id: UUID

    func body(content: Content) -> some View {
        content.background {
            ChatRowAnchorView(id: id, registry: registry)
        }
    }
}

extension View {
    func trackArchiveFocus(_ isFocused: Bool) -> some View {
        modifier(ArchiveFocusModifier(isFocused: isFocused))
    }

    func chatRow(_ id: UUID) -> some View {
        modifier(ChatRowModifier(id: id))
    }

    func trackChatContent(_ viewport: ChatViewport, follow: @escaping () -> Bool) -> some View {
        background {
            ChatScrollObserverView(viewport: viewport, follow: follow)
        }
        .environment(\.chatRowRegistry, viewport.rowRegistry)
    }

    func trackChatViewport(_ viewport: ChatViewport, follow: @escaping () -> Bool) -> some View {
        self
    }
}

struct ChatTopMarker: View {
    var body: some View {
        Color.clear.frame(height: 20)
    }
}

struct ChatBottomMarker: View {
    var body: some View {
        Color.clear.frame(height: 1).id(ChatScrollAnchor.bottom)
    }
}

struct HistoryPageButton: View {
    let earlier: Bool
    let action: () -> Void
    var body: some View {
        Button(earlier ? "Earlier messages" : "Later messages", systemImage: earlier ? "chevron.up" : "chevron.down", action: action)
            .controlSize(.small).padding(.vertical, 8)
    }
}

struct JumpToLatestButton: View {
    @Environment(\.pooledHostActive) private var envHostActive
    @Environment(\.pooledHostActiveBox) private var activeBox
    let scroll: ChatScrollModel
    let conversationID: UUID
    var hasLater: Bool = false
    var viewport: ChatViewport? = nil
    let action: () -> Void
    var body: some View {
        if activeBox?.isActive ?? envHostActive {
            if let viewport {
                ObservedViewportJumpToLatestButton(scroll: scroll, conversationID: conversationID, viewport: viewport, action: action)
            } else {
                ObservedJumpToLatestButton(scroll: scroll, conversationID: conversationID, hasLater: hasLater, action: action)
            }
        }
    }
}

/// Observes `scroll` and `viewport.hasLater` inside the button itself so neither hidden pool slots nor the enclosing chat view re-render.
private struct ObservedViewportJumpToLatestButton: View {
    @ObservedObject var scroll: ChatScrollModel
    let conversationID: UUID
    @ObservedObject var viewport: ChatViewport
    let action: () -> Void
    var body: some View {
        JumpToLatestLabel(scroll: scroll, conversationID: conversationID, hasLater: viewport.hasLater, action: action)
    }
}

private struct ObservedJumpToLatestButton: View {
    @ObservedObject var scroll: ChatScrollModel
    let conversationID: UUID
    let hasLater: Bool
    let action: () -> Void
    var body: some View {
        JumpToLatestLabel(scroll: scroll, conversationID: conversationID, hasLater: hasLater, action: action)
    }
}

private struct JumpToLatestLabel: View {
    let scroll: ChatScrollModel
    let conversationID: UUID
    let hasLater: Bool
    let action: () -> Void
    var body: some View {
        if let label = scroll.jumpLabel(conversationID) ?? (hasLater ? "Jump to latest" : nil) {
            Button(action: action) {
                ViewThatFits(in: .horizontal) {
                    Label(label, systemImage: "arrow.down").fixedSize()
                    Image(systemName: "arrow.down")
                }
            }
            .buttonStyle(.bordered).controlSize(.small)
            .accessibilityLabel("Jump to latest message")
            .accessibilityValue(Text(verbatim: label))
            .help("Jump to latest message")
        }
    }
}

/// Owns a `ChatViewport` across view updates without subscribing the enclosing chat view's body to scroll changes.
@MainActor final class ChatViewportBox: ObservableObject {
    let viewport = ChatViewport()
}

/// Observes only the active streaming tail message so incremental token growth auto-follows the bottom
/// (respecting `ChatPin`) without re-evaluating `ChatView`, `GroupChatView`, or unrelated transcript rows.
struct StreamingTailScrollFollower: View {
    @ObservedObject var message: ChatMessage
    let isActive: Bool
    let canFollow: () -> Bool
    let viewport: ChatViewport
    let proxy: ScrollViewProxy

    var body: some View {
        let revision = message.contentRevision
        Color.clear
            .frame(width: 0, height: 0)
            .onChange(of: revision) { _, _ in
                guard isActive, canFollow() else { return }
                viewport.grew(proxy: proxy)
            }
    }
}
