import AppKit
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
    static let minKeepBeyondViewport = 120
    nonisolated static let bottomTolerance: CGFloat = 12
    static func prefetchMargin(for viewportHeight: CGFloat) -> CGFloat {
        max(viewportHeight * 1.5, 1000)
    }

    private struct PendingAnchor {
        let rowID: UUID
        var oldMinY: CGFloat
        /// A newly mounted row whose presence in `frames.rows` proves the updated range has laid out.
        let expectedRowID: UUID
        /// An evicted row (when trimming beyond `maxWindowSize`) whose absence confirms old rows left layout.
        let evictedRowID: UUID?
        let createdAt: Date = .now
    }
    private static let pendingAnchorTimeout: TimeInterval = 1.5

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
    /// True during the first frame(s) of switching to a non-trivial chat so off-tail rows render lightweight text until settled.
    @Published private(set) var deferNonTailTextViews = false
    /// Index boundary below which mounted rows still use lightweight `FastRunView` while upgrading incrementally.
    private(set) var upgradedLowerBound = 0
    /// The most recent anchor-preservation vertical delta (in viewport points), exposed for tests.
    private(set) var lastCompensationDelta: CGFloat = 0
    /// True while a smooth prepend/append is waiting for its newly mounted rows to measure and settle.
    var isPrefetchPending: Bool {
        guard let pending = pendingAnchor else { return false }
        return Date.now.timeIntervalSince(pending.createdAt) <= Self.pendingAnchorTimeout
    }
    private var conversation: UUID?
    private var historyRevision: Int?
    private var shownCountForArrived: Int?
    private var walkthroughStart: UUID?
    private var order: [UUID] = []
    private var openingExpandTask: Task<Void, Never>?
    private var openingExpandToken = 0
    private var isPoolActive = true
    private var needsOpen = true
    /// The opening page is sized from estimated row heights; if the rows turn out shorter, it grows (rarely).
    private var fitting = false
    private var settled = false
    private var waitingForRow: UUID?
    /// The revision whose destination is already scrolled to, in the layout that measured it.
    private var placed: Int?
    private var pendingAnchor: PendingAnchor?
    private var proxy: (any ChatScrolling)?
    private weak var scrollAdjuster: (any ChatScrollOffsetAdjusting)?
    private var visible = ChatVisibleRows()
    private weak var model: ChatScrollModel?
    /// A text selection held the view at the last measure.
    private var holds = false

    /// `rows`: the shown messages, in `order`; their text sizes the opening page.
    func show(_ id: UUID, order: [UUID], model: ChatScrollModel, rows: [ChatMessage] = [], revision: Int? = nil) {
        if conversation != id {
            openingExpandTask?.cancel()
            openingExpandTask = nil
            self.order = order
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
            self.revision += 1
            // Always mount the tail page ending at `order.count` (`hasLater == false`) and scroll to the newest.
            // Restore any previously expanded buffer for this conversation so switching chats never drops loaded history.
            let opening = openingPage(at: nil, rows: rows, viewport: model.viewportHeight)
            range = restoredOpeningRange(base: opening, cached: model.cachedBuffer(for: id))
            let heavy = Self.hasHeavyTailContent(within: range, rows: rows)
            mountedRange = heavy ? Self.initialTailWindow(within: range, rows: rows, viewport: model.viewportHeight) : range
            let shouldDefer = heavy && order.count > 6 && mountedRange.count > 1
            deferNonTailTextViews = shouldDefer
            upgradedLowerBound = shouldDefer ? max(0, order.count - 1) : 0
            fitting = range.count < Self.pageSize
            recordBuffer()
        } else {
            if let revision, revision == historyRevision, self.order.count == order.count { return }
            guard self.order != order else {
                if let revision { self.historyRevision = revision }
                return
            }
            let wasAligned = mountedRange == range
            let oldCount = range.count
            let first = range.first.map { self.order[$0] }
            let mountedFirst = mountedRange.first.map { self.order[$0] }
            self.order = order
            self.historyRevision = revision
            let start = first.flatMap { order.firstIndex(of: $0) } ?? min(range.lowerBound, order.count)
            // Preserve the reading page through a batch append or removal; following the tail is handled by arrived().
            range = start..<min(start + max(oldCount, Self.pageSize), order.count)
            if wasAligned {
                mountedRange = range
            } else {
                let mountedStart = mountedFirst.flatMap { order.firstIndex(of: $0) } ?? range.lowerBound
                let clampedStart = max(range.lowerBound, min(mountedStart, range.upperBound))
                mountedRange = clampedStart..<range.upperBound
            }
            if deferNonTailTextViews {
                upgradedLowerBound = min(upgradedLowerBound, max(0, order.count - 1))
            }
            if let pending = pendingAnchor {
                let mounted = Set(mountedRange.map { order[$0] })
                if !mounted.contains(pending.rowID) || !mounted.contains(pending.expectedRowID) {
                    pendingAnchor = nil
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

    func isTextViewDeferred(at index: Int, lastShownIndex: Int?) -> Bool {
        deferNonTailTextViews && index != lastShownIndex && index < upgradedLowerBound
    }

    var hasEarlier: Bool { range.lowerBound > 0 }
    var hasLater: Bool { range.upperBound < order.count }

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
        if delta > 0, hasEarlier, let top = visible.start, top > -margin {
            return growEarlier()
        }
        if delta < 0, hasLater, let bottom = visible.bottom, bottom < visible.height + margin {
            return growLater()
        }
        return false
    }

    /// Processes a macOS scroll wheel / trackpad event.
    /// Returns `true` ONLY when residual trackpad momentum should be suppressed at a hard seam while
    /// a page transition or prepend is still settling; during normal scrolling and smooth early
    /// prefetch, returns `false` so native macOS inertia glides uninterrupted.
    func handleScrollWheel(delta: CGFloat, isMomentum: Bool) -> Bool {
        if shouldSuppressMomentum(delta: delta, isMomentum: isMomentum) {
            return true
        }
        _ = scrollPastEdge(delta: delta)
        return shouldSuppressMomentum(delta: delta, isMomentum: isMomentum)
    }

    /// True only for momentum wheel events arriving at a hard buffer seam while the viewport is
    /// unsettled or awaiting anchor compensation for an in-flight batch load.
    func shouldSuppressMomentum(delta: CGFloat, isMomentum: Bool) -> Bool {
        guard isMomentum, visible.height > 0 else { return false }
        let awaitingLayout = !settled || pendingAnchor != nil
        guard awaitingLayout else { return false }
        if delta > 0, hasEarlier || pendingAnchor != nil, let top = visible.start, top >= -2 {
            return true
        }
        if delta < 0, hasLater || pendingAnchor != nil, let bottom = visible.bottom, bottom <= visible.height + Self.bottomTolerance {
            return true
        }
        return false
    }

    private func visibleIndexRange() -> ClosedRange<Int>? {
        guard visible.height > 0 else { return nil }
        var firstVisible: Int?
        var lastVisible: Int?
        for i in range {
            guard let frame = visible.rows[order[i]] else { continue }
            if frame.maxY > 0 && frame.minY < visible.height {
                if firstVisible == nil { firstVisible = i }
                lastVisible = i
            }
        }
        if let firstVisible, let lastVisible { return firstVisible...lastVisible }
        return nil
    }

    /// Picks a row present in both the current and next ranges whose exact `minY` we preserve across layout.
    private func pickAnchor(within newRange: Range<Int>) -> (id: UUID, index: Int, minY: CGFloat)? {
        guard visible.height > 0 else { return nil }
        let overlapLower = max(range.lowerBound, newRange.lowerBound)
        let overlapUpper = min(range.upperBound, newRange.upperBound)
        guard overlapLower < overlapUpper else { return nil }
        // Prefer the topmost currently visible row in the overlap.
        for i in overlapLower..<overlapUpper {
            let id = order[i]
            if let frame = visible.rows[id], frame.maxY > 0 && frame.minY < visible.height {
                return (id, i, frame.minY)
            }
        }
        // Fallback: measured row in the overlap closest to the top of the viewport.
        var best: (id: UUID, index: Int, minY: CGFloat, distance: CGFloat)?
        for i in overlapLower..<overlapUpper {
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

        var newUpper = oldRange.upperBound
        if newUpper - newLower > Self.maxWindowSize {
            let lastVisible = visibleIndexRange()?.upperBound ?? oldRange.lowerBound
            let keepThrough = min(oldRange.upperBound, lastVisible + 1 + Self.minKeepBeyondViewport)
            let targetUpper = max(newLower + Self.maxWindowSize, keepThrough)
            newUpper = min(oldRange.upperBound, targetUpper)
        }
        let newRange = newLower..<newUpper
        guard newRange != oldRange else { return false }

        if let anchor = pickAnchor(within: newRange) {
            let evicted = newUpper < oldRange.upperBound ? order[oldRange.upperBound - 1] : nil
            pendingAnchor = PendingAnchor(
                rowID: anchor.id,
                oldMinY: anchor.minY,
                expectedRowID: order[newLower],
                evictedRowID: evicted
            )
        }
        objectWillChange.send()
        openingExpandTask?.cancel()
        openingExpandTask = nil
        deferNonTailTextViews = false
        upgradedLowerBound = 0
        range = newRange
        mountedRange = newRange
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

        var newLower = oldRange.lowerBound
        if newUpper - newLower > Self.maxWindowSize {
            let firstVisible = visibleIndexRange()?.lowerBound ?? (oldRange.upperBound - 1)
            let keepFrom = max(oldRange.lowerBound, firstVisible - Self.minKeepBeyondViewport)
            let targetLower = min(newUpper - Self.maxWindowSize, keepFrom)
            newLower = max(oldRange.lowerBound, targetLower)
        }
        let newRange = newLower..<newUpper
        guard newRange != oldRange else { return false }

        if let anchor = pickAnchor(within: newRange) {
            let evicted = newLower > oldRange.lowerBound ? order[oldRange.lowerBound] : nil
            pendingAnchor = PendingAnchor(
                rowID: anchor.id,
                oldMinY: anchor.minY,
                expectedRowID: order[newUpper - 1],
                evictedRowID: evicted
            )
        }
        objectWillChange.send()
        openingExpandTask?.cancel()
        openingExpandTask = nil
        deferNonTailTextViews = false
        upgradedLowerBound = 0
        range = newRange
        mountedRange = newRange
        recordBuffer()
        return true
    }

    func reveal(_ request: ChatMessageLocation?, in store: AppStore) async {
        guard let conversation,
              let target = request,
              target.conversation == conversation else { return }
        switch target.row {
        case .walkthrough(let id):
            if let start = order.firstIndex(of: id) {
                walkthroughStart = id
                move(to: .latest, range: page(around: start))
            }
        case .live(let id): jump(to: id)
        case .imported(let key):
            let archive = store.grokHistory
            let page = await GrokHistoryPage.containing(key, cached: archive.loaded[target.conversation], url: archive.fileURL(for: target.conversation))
            guard !Task.isCancelled, request == store.scrollTarget, target.conversation == self.conversation else { return }
            if let page { showArchive(page) }
            else {
                latest()
                store.errorMessage = "This message is no longer in the imported history."
            }
        }
        store.scrollTarget = nil
    }

    func showArchive(_ page: GrokHistoryPage) {
        guard let conversation else { return }
        walkthroughStart = nil
        model?.readingArchive(conversation, key: page.key)
        move(to: .archive(page.key), range: self.page(around: 0), archive: page)
    }

    func jump(to message: UUID) {
        guard let i = order.firstIndex(of: message) else { return }
        walkthroughStart = nil
        move(to: .row(message, .center), range: page(around: i))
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
        deferNonTailTextViews = false
        upgradedLowerBound = 0
        needsOpen = false
        fitting = false
        settled = false
        waitingForRow = nil
        pendingAnchor = nil
        if self.range != range || archivePage?.key != archive?.key { visible = ChatVisibleRows() }
        archivePage = archive
        destination = target
        self.range = range
        self.mountedRange = range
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
        case .latest: proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
        case let .row(message, anchor):
            // SwiftUI can start the task before the destination row has joined the scroll view.
            guard visible.height > 0, visible.rows[message] != nil else {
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

    /// The opening scroll has been applied: what the view shows from here is the person's position.
    private func settle() {
        settled = true
        if let conversation { model?.opened(conversation, top: nil, atBottom: destination == .latest) }
        // scrollTo takes effect in a subsequent layout. The old frames describe the previous position. At the newest,
        // rows that grew between the scroll and now (their frames were taken while unsettled) go back to the bottom.
        report()
    }

    private func beginOpening() -> Bool {
        guard needsOpen, let conversation else { return false }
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
        let previous = visible
        visible = frames
        holds = !follow
        // Sent from a card, Retry or steering: the answered card collapses or a row changes in place; back to the newest.
        if returnIfSent() { return }
        // Apply pixel-exact scroll compensation as soon as a prepended/trimmed batch finishes layout.
        if applyPendingAnchor(to: frames) { return }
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

    private func applyPendingAnchor(to frames: ChatVisibleRows) -> Bool {
        guard var pending = pendingAnchor, frames.height > 0 else { return false }
        if Date.now.timeIntervalSince(pending.createdAt) > Self.pendingAnchorTimeout {
            pendingAnchor = nil
            return false
        }
        let expectedPresent = frames.rows[pending.expectedRowID] != nil
        let evictedGone = pending.evictedRowID.map { frames.rows[$0] == nil } ?? true
        guard expectedPresent && evictedGone else {
            // New range has not finished mounting yet; track any natural scroll movement of the anchor
            // so we preserve the latest position once the new rows appear.
            if let currentMinY = frames.rows[pending.rowID]?.minY {
                pending.oldMinY = currentMinY
                pendingAnchor = pending
            }
            return false
        }
        pendingAnchor = nil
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
        deferNonTailTextViews = false
        upgradedLowerBound = 0
        range = grown
        mountedRange = grown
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

    /// Scrolls to the destination in the layout that first measured its row, before that layout is drawn. The
    /// opening task would otherwise scroll a frame later: the chat drew at the top of its page first, then moved.
    private func placeInLayout(_ frames: ChatVisibleRows) -> Bool {
        guard !settled, placed != revision, frames.height > 0, let proxy else { return false }
        switch destination {
        case .latest:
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

    func setPoolActive(_ active: Bool) {
        guard isPoolActive != active else { return }
        isPoolActive = active
        if active {
            scheduleOpeningExpansionIfNeeded()
        } else {
            cancelOpeningExpansion()
        }
    }

    func syncForPoolReveal(order: [UUID], model: ChatScrollModel, rows: [ChatMessage], revision: Int?, follow: Bool) {
        guard let conversation else { return }
        if self.order != order || self.historyRevision != revision {
            let delta = order.count - self.order.count
            show(conversation, order: order, model: model, rows: rows, revision: revision)
            if delta > 0 {
                shownCountForArrived = order.count
                arrived(delta, follow: follow)
                return
            }
        }
        if follow, model.follows(conversation) {
            let notAtBottom = hasLater || destination != .latest
                || (visible.height > 0 && visible.bottom.map { $0 > visible.height + Self.bottomTolerance } == true)
            if notAtBottom {
                latest()
            }
        }
    }

    func cancelOpeningExpansion() {
        openingExpandTask?.cancel()
        openingExpandTask = nil
    }

    private func scheduleOpeningExpansionIfNeeded() {
        guard isPoolActive, mountedRange.lowerBound > range.lowerBound || deferNonTailTextViews, openingExpandTask == nil else { return }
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
                guard let self, self.conversation == targetConversation,
                      self.mountedRange.lowerBound > self.range.lowerBound else { break }
                if await self.waitForOpeningAnchor(maxWaits: 30, waits: &anchorWaits, clearWhenExhausted: true) { continue }
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled, self.conversation == targetConversation else { break }
                if self.shouldDeferForOpeningAnchor() { continue }
                let oldMounted = self.mountedRange
                let nextLower = max(self.range.lowerBound, oldMounted.lowerBound - Self.openingExpandBatch)
                guard nextLower < oldMounted.lowerBound else { break }
                let newMounted = nextLower..<oldMounted.upperBound
                self.recordOpeningAnchor(within: newMounted, expectedRowID: self.order[nextLower])
                self.objectWillChange.send()
                self.mountedRange = newMounted
            }
            anchorWaits = 0
            while !Task.isCancelled {
                guard let self, self.conversation == targetConversation,
                      self.deferNonTailTextViews else { break }
                if await self.waitForOpeningAnchor(maxWaits: 30, waits: &anchorWaits, clearWhenExhausted: true) { continue }
                break
            }
            while !Task.isCancelled {
                guard let self, self.conversation == targetConversation,
                      self.deferNonTailTextViews else { break }
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled, self.conversation == targetConversation else { break }
                // If the previous upgrade batch did not shift any measured row heights, clear its unconsumed
                // anchor immediately instead of stalling the 16ms frame cadence.
                if self.pendingAnchor != nil {
                    self.pendingAnchor = nil
                }
                let nextUpgrade = max(self.range.lowerBound, self.upgradedLowerBound - Self.openingUpgradeBatch)
                if let anchor = self.pickAnchor(within: self.mountedRange) {
                    self.recordOpeningAnchor(within: self.mountedRange, expectedRowID: anchor.id)
                }
                self.objectWillChange.send()
                self.upgradedLowerBound = nextUpgrade
                if nextUpgrade <= self.range.lowerBound {
                    self.deferNonTailTextViews = false
                }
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

    private func recordOpeningAnchor(within newRange: Range<Int>, expectedRowID: UUID) {
        guard let anchor = pickAnchor(within: newRange) else { return }
        pendingAnchor = PendingAnchor(
            rowID: anchor.id,
            oldMinY: anchor.minY,
            expectedRowID: expectedRowID,
            evictedRowID: nil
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
        guard settled, let conversation, model?.follows(conversation) == true else { return }
        proxy.scrollTo(ChatScrollAnchor.bottom, anchor: .bottom)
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
private struct ChatFrames: PreferenceKey {
    static let defaultValue = ChatVisibleRows()
    static func reduce(value: inout ChatVisibleRows, nextValue: () -> ChatVisibleRows) {
        let next = nextValue()
        value.rows.merge(next.rows) { _, new in new }
        if let focus = next.archiveFocus { value.archiveFocus = focus }
        if let start = next.start { value.start = start }
        if let bottom = next.bottom { value.bottom = bottom }
        value.height = max(value.height, next.height)
    }
}

extension View {
    func trackArchiveFocus(_ isFocused: Bool) -> some View {
        background {
            if isFocused {
                GeometryReader { geo in
                    Color.clear.preference(key: ChatFrames.self, value: ChatVisibleRows(archiveFocus: geo.frame(in: .named(ChatScrollAnchor.space))))
                }
            }
        }
    }

    func chatRow(_ id: UUID) -> some View {
        background { GeometryReader { geo in
            Color.clear.preference(key: ChatFrames.self, value: ChatVisibleRows(rows: [id: geo.frame(in: .named(ChatScrollAnchor.space))]))
        } }
    }

    func trackChatViewport(_ viewport: ChatViewport, follow: @escaping () -> Bool) -> some View {
        coordinateSpace(name: ChatScrollAnchor.space)
            .background { GeometryReader { geo in
                Color.clear.preference(key: ChatFrames.self, value: ChatVisibleRows(height: geo.size.height))
            } }
            .onPreferenceChange(ChatFrames.self) { viewport.measured($0, follow: follow()) }
    }
}

struct ChatTopMarker: View {
    var body: some View {
        GeometryReader { geo in
            Color.clear.preference(key: ChatFrames.self, value: ChatVisibleRows(start: geo.frame(in: .named(ChatScrollAnchor.space)).minY))
        }.frame(height: 20)
    }
}

struct ChatBottomMarker: View {
    var body: some View {
        GeometryReader { geo in
            Color.clear.preference(key: ChatFrames.self, value: ChatVisibleRows(bottom: geo.frame(in: .named(ChatScrollAnchor.space)).maxY))
        }.frame(height: 1).id(ChatScrollAnchor.bottom)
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
    @Environment(\.storeRelay) private var envRelay
    let scroll: ChatScrollModel
    let conversationID: UUID
    var hasLater: Bool = false
    let action: () -> Void
    var body: some View {
        if envRelay != nil {
            JumpToLatestLabel(scroll: scroll, conversationID: conversationID, hasLater: hasLater, action: action)
        } else {
            ObservedJumpToLatestButton(scroll: scroll, conversationID: conversationID, hasLater: hasLater, action: action)
        }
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
