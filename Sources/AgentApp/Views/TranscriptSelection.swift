import AppKit
import SwiftUI

/// Gesture ownership stays with the transcript even if the text view under mouse-down
/// is recycled. Only mounted TextKit views participate in hit testing and painting.
@MainActor final class TranscriptSelection {
    weak var reader: NSView?
    private let views = NSHashTable<TranscriptTextView>.weakObjects()
    private var conversation: UUID?
    private var historyRevision: Int?
    private var messages: [UUID] = []
    private var history: [ArchivedMessage] = []
    private var rows: [TranscriptRowID] = []
    private var order: [TranscriptRowID: Int] = [:]
    private var indexDirty = false
    private var messageBody: (Int) -> String = { _ in "" }
    private(set) var range: TranscriptRange?
    private var endpointText: [TranscriptRowID: String] = [:]
    private var down: CGPoint?, pointer: CGPoint = .zero
    private var dragged = false
    private var granularity: NSSelectionGranularity = .selectByCharacter
    private var anchorSpan: (start: TranscriptRange.Point, end: TranscriptRange.Point)?
    private var activateLink: (() -> Void)?
    private var timer: Timer?
    private weak var horizontalScroll: NSScrollView?
    var tracking: Bool { down != nil }
    var holdsScroll: Bool { tracking || (hasText && reader?.window?.firstResponder === reader) }
    var hasText: Bool { range.map { $0.anchor != $0.head } ?? false }
    var hasNativeSelection: Bool {
        views.allObjects.contains { $0.selectedRange().length > 0 } || hasOtherNativeSelection()
    }

    func show(_ conversation: UUID, rows: [UUID], revision: Int? = nil, body: @escaping (Int) -> String) {
        let switched = self.conversation != conversation
        if switched {
            clear()
            messages = []
            history = []
            self.conversation = conversation
            historyRevision = nil
        }
        messageBody = body
        if !switched, let revision, revision == historyRevision, messages.count == rows.count {
            return
        }
        guard switched || messages != rows else {
            if let revision { historyRevision = revision }
            return
        }
        messages = rows
        historyRevision = revision
        indexRows()
    }

    /// The expanded, filtered archive forms a prefix. A folded archive stays unloaded.
    func showHistory(_ conversation: UUID, rows: [ArchivedMessage]) {
        guard self.conversation == conversation, history != rows else { return }
        history = rows
        indexRows()
    }

    private func body(_ index: Int) -> String {
        index < history.count ? history[index].text : messageBody(index - history.count)
    }

    private func ensureIndexed() {
        guard indexDirty else { return }
        indexDirty = false
        rows = history.map { .history($0.dedupeKey) } + messages.map { .message($0) }
        order = Dictionary(rows.enumerated().map { ($0.element, $0.offset) }, uniquingKeysWith: { first, _ in first })
    }

    private func indexRows() {
        indexDirty = true
        rows = []
        order = [:]
        guard range != nil else { return }
        ensureIndexed()
        if let range, order[range.anchor.row] == nil || order[range.head.row] == nil { clear() }
        else if range != nil { repaint() }
    }

    func revealFindMatch(_ match: ChatFindMatches.Match) {
        guard let view = views.allObjects.first(where: { view in
            view.row == .message(match.row) && view.offset <= match.range.location
                && match.range.location < view.offset + view.string.utf16.count
        }), let layout = view.layoutManager, let container = view.textContainer else { return }
        layout.ensureLayout(for: container)
        let character = NSRange(location: match.range.location - view.offset, length: 1)
        let glyph = layout.glyphRange(forCharacterRange: character, actualCharacterRange: nil)
        let rect = layout.boundingRect(forGlyphRange: glyph, in: container)
        view.scrollToVisible(rect.insetBy(dx: 0, dy: -45))
    }

    func attach(_ view: TranscriptTextView) { views.add(view) }
    func detach(_ view: TranscriptTextView) { views.remove(view) }

    func paint(_ view: TranscriptTextView) {
        guard let range else {
            view.highlight(nil)
            return
        }
        ensureIndexed()
        let extent = NSRange(location: view.offset, length: (view.string as NSString).length)
        let slice = view.row.flatMap { range.slice(row: $0, extent: extent, order: order) }
        let local = slice.map { NSRange(location: $0.location - view.offset, length: $0.length) }
        view.highlight(local)
    }
    private func repaint() { for view in views.allObjects { paint(view) } }

    func cancelTracking() {
        stopTracking()
    }

    private func stopTracking() {
        timer?.invalidate()
        timer = nil
        down = nil
        horizontalScroll = nil
        activateLink = nil
        dragged = false
        granularity = .selectByCharacter
        anchorSpan = nil
    }

    private func rememberEndpoints() {
        guard let range else { endpointText = [:]; return }
        ensureIndexed()
        endpointText = endpointText.filter { $0.key == range.anchor.row || $0.key == range.head.row }
        for row in [range.anchor.row, range.head.row] where endpointText[row] == nil {
            if let index = order[row] { endpointText[row] = body(index) }
        }
    }

    /// Called by the rendered message (and on copy for a recycled message).
    func rendered(_ row: TranscriptRowID?, text: String) {
        guard let row, let old = endpointText[row], old != text else { return }
        endpointText[row] = text
        let previous = range
        range?.rebase(row: row, from: old, to: text)
        if let span = anchorSpan, span.start.row == row || span.end.row == row {
            var rebased = TranscriptRange(anchor: span.start, head: span.end)
            rebased.rebase(row: row, from: old, to: text)
            anchorSpan = (rebased.anchor, rebased.head)
        }
        if previous?.anchor != range?.anchor || previous?.head != range?.head { repaint() }
    }

    func clear() {
        stopTracking()
        endpointText.removeAll()
        if range != nil {
            range = nil
            repaint()
        } else {
            for view in views.allObjects where view.selectedRange().length > 0 {
                view.highlight(nil)
            }
        }
        clearOtherNativeSelections()
    }

    func selectAll() {
        stopTracking()
        clearOtherNativeSelections()
        ensureIndexed()
        guard let first = rows.indices.first(where: { !body($0).isEmpty }),
              let last = rows.indices.last(where: { !body($0).isEmpty }) else { clear(); return }
        range = TranscriptRange(anchor: .init(row: rows[first], offset: 0), head: .init(row: rows[last], offset: body(last).utf16.count))
        rememberEndpoints()
        reader?.window?.makeFirstResponder(reader)
        repaint()
    }

    var copiedText: String {
        ensureIndexed()
        for row in Array(endpointText.keys) {
            if let index = order[row] { rendered(row, text: body(index)) }
        }
        guard let range, hasText, let a = order[range.anchor.row], let b = order[range.head.row] else { return "" }
        return (min(a, b)...max(a, b)).compactMap { index -> String? in
            let id = rows[index]
            let string = (endpointText[id] ?? body(index)) as NSString
            guard string.length > 0, let slice = range.slice(row: id, extent: NSRange(location: 0, length: string.length), order: order) else { return nil }
            return string.substring(with: slice)
        }.joined(separator: "\n\n")
    }

    private func isBefore(_ lhs: TranscriptRange.Point, _ rhs: TranscriptRange.Point) -> Bool {
        ensureIndexed()
        guard let a = order[lhs.row], let b = order[rhs.row] else { return false }
        return (a, lhs.offset) < (b, rhs.offset)
    }

    private func point(in view: TranscriptTextView, at location: CGPoint) -> TranscriptRange.Point? {
        ensureIndexed()
        guard let id = view.row, order[id] != nil else { return nil }
        let local = view.convert(location, from: nil)
        let length = (view.string as NSString).length
        let index: Int
        if local.y < view.bounds.minY { index = 0 }
        else if local.y > view.bounds.maxY { index = length }
        else { index = min(length, view.characterIndexForInsertion(at: local)) }
        return .init(row: id, offset: view.offset + index)
    }

    private func span(in view: TranscriptTextView, at location: CGPoint, granularity: NSSelectionGranularity) -> (start: TranscriptRange.Point, end: TranscriptRange.Point)? {
        ensureIndexed()
        guard let id = view.row, order[id] != nil else { return nil }
        let local = view.convert(location, from: nil)
        let length = (view.string as NSString).length
        let index: Int
        if local.y < view.bounds.minY { index = 0 }
        else if local.y > view.bounds.maxY { index = length }
        else { index = min(length, view.characterIndexForInsertion(at: local)) }
        guard granularity != .selectByCharacter, length > 0 else {
            let p = TranscriptRange.Point(row: id, offset: view.offset + index)
            return (p, p)
        }
        let clamped = min(index, length - 1)
        let chosen = view.selectionRange(forProposedRange: NSRange(location: clamped, length: 0), granularity: granularity)
        let start = TranscriptRange.Point(row: id, offset: view.offset + chosen.location)
        let end = TranscriptRange.Point(row: id, offset: view.offset + NSMaxRange(chosen))
        return (start, end)
    }

    func begin(_ view: TranscriptTextView, event: NSEvent) {
        let location = event.locationInWindow
        guard let reader, let window = reader.window, view.window === window else { return }
        let mode: NSSelectionGranularity = switch event.clickCount {
        case ...1: .selectByCharacter
        case 2: .selectByWord
        default: .selectByParagraph
        }
        let initial = span(in: view, at: location, granularity: mode)
        let url = event.clickCount == 1 ? view.link(at: location) : nil
        // A visible link can still be clicked while its row is missing from the selection index.
        guard initial != nil || url != nil else { return }
        stopTracking()
        clearOtherNativeSelections()
        window.makeFirstResponder(reader)
        granularity = mode
        anchorSpan = initial
        range = initial.map { .init(anchor: $0.start, head: $0.end) }
        rememberEndpoints()
        pointer = location
        down = location
        if let url {
            activateLink = { [open = view.openLink] in open(url) }
        }
        repaint()
    }

    func extend(_ view: TranscriptTextView, event: NSEvent) {
        let location = event.locationInWindow
        guard let reader, let window = reader.window, view.window === window,
              let current = range, hasText,
              let head = point(in: view, at: location) else { return }
        applyExtension(anchor: current.anchor, head: head, at: location, in: window, reader: reader)
    }

    func extend(at location: CGPoint) {
        guard let reader, let window = reader.window,
              let current = range, hasText,
              let nearest = nearestView(to: location),
              let head = point(in: nearest, at: location) else { return }
        applyExtension(anchor: current.anchor, head: head, at: location, in: window, reader: reader)
    }

    private func applyExtension(anchor: TranscriptRange.Point, head: TranscriptRange.Point, at location: CGPoint, in window: NSWindow, reader: NSView) {
        stopTracking()
        clearOtherNativeSelections()
        window.makeFirstResponder(reader)
        granularity = .selectByCharacter
        anchorSpan = (anchor, anchor)
        range = TranscriptRange(anchor: anchor, head: head)
        rememberEndpoints()
        pointer = location
        down = location
        repaint()
    }

    func drag(to location: CGPoint) {
        guard let down else { return }
        pointer = location
        guard dragged || hypot(location.x - down.x, location.y - down.y) >= 2 else { return }
        dragged = true
        updateHead()
        if timer == nil {
            let timer = Timer(timeInterval: 1.0 / 30, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.tick() }
            }
            self.timer = timer
            RunLoop.main.add(timer, forMode: .common)
        }
    }

    func end(at location: CGPoint) {
        guard tracking else { return }
        drag(to: location)
        let open = dragged ? nil : activateLink
        stopTracking()
        if !hasText {
            range = nil
            endpointText.removeAll()
        }
        open?()
    }

    /// Runs even while the pointer rests at an edge. Re-hit-test after scrolling and
    /// subsequent lazy layout, including when the wheel moves underneath a held pointer.
    private func tick() {
        guard let scroll = reader?.enclosingScrollView, reader?.window?.isKeyWindow == true else { stopTracking(); return }
        let clip = scroll.contentView
        let p = clip.convert(pointer, from: nil)
        let sign: CGFloat = clip.isFlipped ? 1 : -1
        let top = clip.isFlipped ? p.y - clip.bounds.minY : clip.bounds.maxY - p.y
        let bottom = clip.bounds.height - top
        let edge: CGFloat = 28
        let delta = min(60, max(0, edge - bottom)) - min(60, max(0, edge - top))
        if delta != 0 {
            let next = clip.constrainBoundsRect(clip.bounds.offsetBy(dx: 0, dy: sign * delta))
            clip.scroll(to: next.origin)
            scroll.reflectScrolledClipView(clip)
        }
        if let inner = horizontalScroll, inner !== scroll {
            let clip = inner.contentView
            let p = clip.convert(pointer, from: nil)
            if (clip.bounds.minY...clip.bounds.maxY).contains(p.y) {
                let right = max(0, min(60, edge - (clip.bounds.maxX - p.x)))
                let left = max(0, min(60, edge - (p.x - clip.bounds.minX)))
                if left != right {
                    clip.scroll(to: clip.constrainBoundsRect(clip.bounds.offsetBy(dx: right - left, dy: 0)).origin)
                    inner.reflectScrolledClipView(clip)
                }
            }
        }
        updateHead()
    }

    private func nearestView(to location: CGPoint) -> TranscriptTextView? {
        guard let window = reader?.window else { return nil }
        var nearest: TranscriptTextView?
        var best = (CGFloat.infinity, CGFloat.infinity)
        for view in views.allObjects where view.window === window && !view.isHiddenOrHasHiddenAncestor {
            // Views don't clip to their bounds (macOS 14+), so `visibleRect` is the whole
            // clipped viewport for every run. Only the run's own on-screen part counts.
            let visible = view.visibleRect.intersection(view.bounds)
            guard !visible.isEmpty else { continue }
            let rect = view.convert(visible, to: nil)
            let dy = max(0, max(rect.minY - location.y, location.y - rect.maxY))
            let dx = max(0, max(rect.minX - location.x, location.x - rect.maxX))
            if (dy, dx) < best { best = (dy, dx); nearest = view }
        }
        return nearest
    }

    private func updateHead() {
        let nearest = nearestView(to: pointer)
        horizontalScroll = nearest?.enclosingScrollView
        guard let nearest, let (targetStart, targetEnd) = span(in: nearest, at: pointer, granularity: granularity) else { return }
        let next: TranscriptRange
        if let anchorSpan {
            if isBefore(targetStart, anchorSpan.start) {
                next = TranscriptRange(anchor: anchorSpan.end, head: targetStart)
            } else if isBefore(anchorSpan.end, targetEnd) {
                next = TranscriptRange(anchor: anchorSpan.start, head: targetEnd)
            } else {
                next = TranscriptRange(anchor: anchorSpan.start, head: anchorSpan.end)
            }
        } else if let current = range {
            next = TranscriptRange(anchor: current.anchor, head: targetEnd)
        } else {
            return
        }
        guard next.anchor != range?.anchor || next.head != range?.head else { return }
        let changedRow = range?.anchor.row != next.anchor.row || range?.head.row != next.head.row
        range = next
        if changedRow { rememberEndpoints() }
        repaint()
    }

    private func otherSelectedTexts() -> [NSText] {
        guard let scroll = reader?.enclosingScrollView, let doc = scroll.documentView else { return [] }
        var found: [NSText] = []
        func visit(_ view: NSView) {
            if let text = view as? NSText, !(text is TranscriptTextView) {
                let editable = (text as? NSTextView)?.isEditable ?? false
                if !editable, text.selectedRange.length > 0 {
                    found.append(text)
                }
            }
            for child in view.subviews { visit(child) }
        }
        visit(doc)
        return found
    }

    private func hasOtherNativeSelection() -> Bool {
        !otherSelectedTexts().isEmpty
    }

    private func clearOtherNativeSelections() {
        for text in otherSelectedTexts() {
            text.selectedRange = NSRange(location: 0, length: 0)
        }
    }
}

private extension TranscriptTextView {
    /// Use the hit glyph itself for links. An insertion index can point one character
    /// past a link when the pointer lands on the trailing half of its final glyph.
    func link(at location: CGPoint) -> URL? {
        guard let layout = layoutManager, let container = textContainer, let storage = textStorage, storage.length > 0 else { return nil }
        var p = convert(location, from: nil)
        p.x -= textContainerOrigin.x
        p.y -= textContainerOrigin.y
        let glyph = layout.glyphIndex(for: p, in: container)
        guard glyph < layout.numberOfGlyphs,
              layout.boundingRect(forGlyphRange: NSRange(location: glyph, length: 1), in: container).contains(p) else { return nil }
        return storage.attribute(.link, at: layout.characterIndexForGlyph(at: glyph), effectiveRange: nil) as? URL
    }
}
