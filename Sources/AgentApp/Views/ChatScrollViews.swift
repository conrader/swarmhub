import SwiftUI

/// Size the rows around the destination before scrolling. A lazy stack estimates the height
/// of unmeasured rich-text rows, which can leave a restored offset outside the actual rows.
/// A chat opens in place: its page is mounted and scrolled to its destination before the first frame is drawn.
@MainActor final class ChatViewport: ObservableObject {
    static let pageSize = 24
    enum Destination: Equatable { case latest, row(UUID, UnitPoint), archive(String) }
    private(set) var archivePage: GrokHistoryPage?
    private(set) var revision = 0
    private(set) var destination: Destination = .latest
    private(set) var range = 0..<0
    private var conversation: UUID?
    private var walkthroughStart: UUID?
    private var restoringArchive: String?
    private var order: [UUID] = []
    private var needsOpen = true
    /// The opening page is sized from estimated row heights; if the rows turn out shorter, it grows (rarely).
    private var fitting = false
    private var settled = false
    private var waitingForRow: UUID?
    private var unreadOpening: UUID?
    /// The revision whose destination is already scrolled to, in the layout that measured it.
    private var placed: Int?
    private var proxy: (any ChatScrolling)?
    private var visible = ChatVisibleRows()
    private weak var model: ChatScrollModel?
    /// A text selection held the view at the last measure.
    private var holds = false

    /// `rows`: the shown messages, in `order`; their text sizes the opening page.
    func show(_ id: UUID, order: [UUID], model: ChatScrollModel, rows: [ChatMessage] = []) {
        if conversation != id {
            self.order = order
            walkthroughStart = nil
            self.model = model
            conversation = id
            // Unread replies open at the first of them; else the saved position, else the newest. Both are found by
            // walking back from the newest row: unread replies and recent positions sit near the end of long chats.
            // An unread reply that is not shown opens at the nearest earlier row.
            // A pending send (e.g. answering an approval from Needs Attention) takes precedence over an unread
            // opening anchor or saved scroll position: open directly at the newest page.
            let pendingSend = model.hasPendingSend(id)
            let takenUnread = model.takeUnreadOpening(id)
            let unread = pendingSend ? nil : takenUnread.flatMap { opening in
                order.lastIndex(of: opening.id)
                    ?? (rows.count == order.count ? rows.lastIndex { $0.transcriptDate <= opening.date } : nil)
            }
            unreadOpening = unread.map { order[$0] }
            restoringArchive = pendingSend ? nil : (unread == nil ? model.archivePositions[id] : nil)
            let saved = pendingSend ? nil : (unread ?? model.positions[id].flatMap { order.lastIndex(of: $0) })
            destination = saved.map { .row(order[$0], .top) } ?? .latest
            placed = nil
            needsOpen = true
            // The rows that fill the view, laid out once and scrolled to in that same layout (placeInLayout): the
            // first frame is in place. A row opens at the top, so its page starts with it; the newest ends the page.
            fitting = restoringArchive == nil
            range = fitting ? openingPage(at: saved, rows: rows, viewport: model.viewportHeight)
                : page(around: saved ?? order.count)
        } else if self.order != order {
            let oldCount = range.count
            let first = range.first.map { self.order[$0] }
            self.order = order
            let start = first.flatMap { order.firstIndex(of: $0) } ?? min(range.lowerBound, order.count)
            // Preserve the reading page through a batch append or removal; following the tail is handled by arrived().
            range = start..<min(start + max(oldCount, Self.pageSize), order.count)
        }
    }

    private func page(around index: Int, size: Int = ChatViewport.pageSize) -> Range<Int> {
        let first = walkthroughStart.flatMap { order.firstIndex(of: $0) } ?? 0
        let start = max(first, min(index - size / 2, order.count - size))
        return start..<min(order.count, start + size)
    }

    /// Enough rows to fill the view one and a half times over by their estimated heights, at most a page: from the
    /// row that opens at the top downwards (then upwards at the end of the chat), or upwards from the newest. Only
    /// these rows are laid out; earlier ones join as the person scrolls up (scrollPastEdge).
    private func openingPage(at index: Int?, rows: [ChatMessage], viewport: CGFloat) -> Range<Int> {
        guard rows.count == order.count, !order.isEmpty else {
            let start = index.map { max(0, min($0, order.count - Self.pageSize)) } ?? max(0, order.count - Self.pageSize)
            return start..<min(order.count, start + Self.pageSize)
        }
        let target = viewport * 1.5
        var lower = index ?? order.count, upper = lower, filled: CGFloat = 0
        while upper < order.count, upper - lower < Self.pageSize, filled < target {
            filled += Self.estimatedHeight(rows[upper]); upper += 1
        }
        while lower > 0, upper - lower < Self.pageSize, filled < target {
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

    var hasEarlier: Bool { range.lowerBound > 0 }
    var hasLater: Bool { range.upperBound < order.count }

    func earlier() {
        guard hasEarlier else { return }
        walkthroughStart = nil
        let edge = range.lowerBound
        let start = max(0, edge - Self.pageSize + 1)
        move(to: .row(order[edge], .bottom), range: start..<(edge + 1))
    }

    func later() {
        guard hasLater else { return }
        let start = range.upperBound - 1
        move(to: .row(order[start], .top), range: start..<min(order.count, start + Self.pageSize))
    }

    /// Keep the same boundary row under the pointer when wheel/trackpad scrolling crosses a page.
    func scrollPastEdge(delta: CGFloat) -> Bool {
        guard settled, visible.height > 0 else { return false }
        if delta > 0, hasEarlier, let top = visible.start, top >= -2 {
            walkthroughStart = nil
            let edge = range.lowerBound
            let start = max(0, edge - Self.pageSize / 2)
            move(to: .row(order[edge], .top), range: start..<min(order.count, start + Self.pageSize))
            return true
        }
        if delta < 0, hasLater, let bottom = visible.bottom, bottom <= visible.height + 2 {
            let edge = range.upperBound - 1
            let next = page(around: edge + 1)
            move(to: .row(order[edge], .bottom), range: next)
            return true
        }
        return false
    }

    func reveal(_ request: ChatMessageLocation?, in store: AppStore) async {
        guard let conversation,
              let target = request ?? restoringArchive.map({ ChatMessageLocation(conversation: conversation, imported: $0) }),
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
            guard !Task.isCancelled, request == store.scrollTarget, target.conversation == self.conversation,
                  request != nil || restoringArchive == key else { return }
            if let page { showArchive(page) }
            else {
                latest()
                if request != nil { store.errorMessage = "This message is no longer in the imported history." }
            }
        }
        if request != nil { store.scrollTarget = nil }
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
        move(to: .latest, range: page(around: order.count))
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
        restoringArchive = nil
        needsOpen = false
        fitting = false
        settled = false
        waitingForRow = nil
        if self.range != range || archivePage?.key != archive?.key { visible = ChatVisibleRows() }
        archivePage = archive
        destination = target
        self.range = range
        revision += 1
    }

    func position(proxy: any ChatScrolling) async {
        let request = revision
        await Task.yield()
        guard !Task.isCancelled, request == revision, restoringArchive == nil else { return }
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
        if case .newest = model?.open(conversation, shown: order, unread: unreadOpening), destination != .latest {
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
        // Both in the same layout: a scroll already in place reports no new frames to grow the page on. Heights and
        // distances between rows are what the fit reads, and the scroll does not change them.
        let placedNow = placeInLayout(frames)
        if fitOpeningPage(to: frames) || placedNow { return }
        if let waitingForRow, frames.height > 0, frames.rows[waitingForRow] != nil {
            self.waitingForRow = nil
            objectWillChange.send()
            revision += 1
        } else if settled, follow, destination == .latest, !hasLater,
                  let conversation, model?.follows(conversation) == true,
                  frames.tailMovedOutOfView(since: previous) {
            latest()
        } else if settled { report() }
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
        settled = false
        revision += 1
        return true
    }

    /// The scroll view this viewport positions; set while its content is built.
    func attach(_ proxy: any ChatScrolling) { self.proxy = proxy }

    /// Scrolls to the destination in the layout that first measured its row, before that layout is drawn. The
    /// opening task would otherwise scroll a frame later: the chat drew at the top of its page first, then moved.
    private func placeInLayout(_ frames: ChatVisibleRows) -> Bool {
        guard !settled, placed != revision, restoringArchive == nil, frames.height > 0, let proxy else { return false }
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
        return true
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
        let bottom = !hasLater && visible.bottom.map { $0 <= visible.height + 2 && $0 >= 0 } == true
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

    func arrived(_ count: Int, follow: Bool = true) {
        guard let conversation, count > 0 else { return }
        if returnIfSent() { return }
        beginOpening()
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

enum ChatScrollAnchor: Hashable { case imported(String); static let bottom = "bottom"; static let space = "chatScrollViewport" }

struct ChatVisibleRows: Equatable {
    var rows: [UUID: CGRect] = [:]
    var archiveFocus: CGRect?
    var start: CGFloat?
    var bottom: CGFloat?
    var height: CGFloat = 0

    func tailMovedOutOfView(since old: Self) -> Bool {
        guard height > 0, old.height > 0, let bottom, let start, let oldStart = old.start, let oldBottom = old.bottom,
              bottom > height + 2 else { return false }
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
    @ObservedObject var scroll: ChatScrollModel
    let conversationID: UUID
    let action: () -> Void
    var body: some View {
        if let label = scroll.jumpLabel(conversationID) {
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
