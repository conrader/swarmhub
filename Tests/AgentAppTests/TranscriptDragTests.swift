import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// A drag's head is the character under the pointer in the run under the pointer, even
/// though AppKit reports a mounted run's `visibleRect` as the whole clipped viewport
/// (views do not clip to their own bounds on macOS 14 and later).
@MainActor struct TranscriptDragTests {
    private let texts = ["Alpha beta gamma", "Delta epsilon", "Zeta eta theta", "Iota kappa lambda", "Mu nu xi omicron", "Pi rho sigma"]

    private func mount() throws -> (TranscriptSelection, [UUID], [TranscriptTextView], NSWindow) {
        let ids = texts.map { _ in UUID() }
        let selection = TranscriptSelection()
        selection.show(UUID(), rows: ids) { texts[$0] }
        let content = ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                ForEach(Array(ids.enumerated()), id: \.offset) { index, id in
                    TranscriptRunView(run: .init(value: AttributedString(texts[index]), offset: 0))
                        .environment(\.transcriptRow, .message(id))
                }
            }.frame(maxWidth: .infinity, alignment: .leading).padding(20)
        }.environment(\.transcriptSelection, selection)
        let host = NSHostingView(rootView: content)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 300), styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        selection.reader = host
        let views = descendants(host).sorted { $0.convert($0.bounds, to: nil).maxY > $1.convert($1.bounds, to: nil).maxY }
        try #require(views.map(\.string) == texts)
        return (selection, ids, views, window)
    }

    private func descendants(_ root: NSView) -> [TranscriptTextView] {
        ((root as? TranscriptTextView).map { [$0] } ?? []) + root.subviews.flatMap(descendants)
    }

    /// Window point on the leading edge of the glyph at `offset`.
    private func point(_ offset: Int, in view: TranscriptTextView) throws -> CGPoint {
        let layout = try #require(view.layoutManager), container = try #require(view.textContainer)
        layout.ensureLayout(for: container)
        let rect = layout.boundingRect(forGlyphRange: NSRange(location: layout.glyphIndexForCharacter(at: offset), length: 1), in: container)
        return view.convert(CGPoint(x: view.textContainerOrigin.x + rect.minX + 0.1, y: view.textContainerOrigin.y + rect.midY), to: nil)
    }

    private func down(at p: CGPoint, in window: NSWindow, clicks: Int = 1, flags: NSEvent.ModifierFlags = []) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: p, modifierFlags: flags, timestamp: 0, windowNumber: window.windowNumber,
                                         context: nil, eventNumber: 0, clickCount: clicks, pressure: 1))
    }

    @Test func dragSelectsExactCharactersWithinAndAcrossMessages() throws {
        let (selection, ids, views, window) = try mount()
        defer { window.contentView = nil }
        for from in views.indices {
            for to in views.indices {
                selection.begin(views[from], event: try down(at: try point(3, in: views[from]), in: window))
                selection.end(at: try point(5, in: views[to]))
                #expect(selection.range?.anchor == .init(row: .message(ids[from]), offset: 3))
                #expect(selection.range?.head == .init(row: .message(ids[to]), offset: 5), "drag \(from) → \(to)")
            }
        }
        selection.begin(views[1], event: try down(at: try point(6, in: views[1]), in: window))
        selection.end(at: try point(4, in: views[3]))
        #expect(selection.copiedText == "epsilon\n\nZeta eta theta\n\nIota")
    }

    @Test func pointerInTheGapBetweenRunsSnapsToTheNearestRun() throws {
        let (selection, ids, views, window) = try mount()
        defer { window.contentView = nil }
        let upper = views[2].convert(views[2].bounds, to: nil), lower = views[3].convert(views[3].bounds, to: nil)
        selection.begin(views[0], event: try down(at: try point(0, in: views[0]), in: window))
        // Just below row 2 (window coordinates grow upward): the end of row 2.
        selection.end(at: CGPoint(x: upper.midX, y: upper.minY - 1))
        #expect(selection.range?.head == .init(row: .message(ids[2]), offset: (texts[2] as NSString).length))
        // Just above row 3: the start of row 3.
        selection.begin(views[0], event: try down(at: try point(0, in: views[0]), in: window))
        selection.end(at: CGPoint(x: lower.midX, y: lower.maxY + 1))
        #expect(selection.range?.head == .init(row: .message(ids[3]), offset: 0))
    }

    @Test func doubleClickSelectsWordAndReplacesPriorSelectionInAnotherMessage() throws {
        let (selection, _, views, window) = try mount()
        defer { window.contentView = nil }

        // Double-click "beta" in row 0 ("Alpha beta gamma") via mouseDown.
        let betaPoint = try point(7, in: views[0])
        views[0].mouseDown(with: try down(at: betaPoint, in: window, clicks: 2))
        selection.end(at: betaPoint)
        #expect(selection.copiedText == "beta")
        #expect(views[0].selectedRange() == NSRange(location: 6, length: 4))
        #expect(views[1].selectedRange().length == 0)

        // Double-click "epsilon" in row 1 ("Delta epsilon") replaces row 0 completely.
        let epsilonPoint = try point(8, in: views[1])
        views[1].mouseDown(with: try down(at: epsilonPoint, in: window, clicks: 2))
        selection.end(at: epsilonPoint)
        #expect(selection.copiedText == "epsilon")
        #expect(views[0].selectedRange().length == 0, "prior message highlight must be cleared")
        #expect(views[1].selectedRange() == NSRange(location: 6, length: 7))

        // Double-click-drag extends in whole-word increments.
        let alphaPoint = try point(2, in: views[0])
        views[0].mouseDown(with: try down(at: betaPoint, in: window, clicks: 2))
        selection.end(at: alphaPoint)
        #expect(selection.copiedText == "Alpha beta")
        #expect(views[1].selectedRange().length == 0)
    }

    @Test func tripleClickSelectsParagraphAndReplacesPriorSelectionInAnotherMessage() throws {
        let (selection, _, views, window) = try mount()
        defer { window.contentView = nil }

        // Triple-click row 0.
        let row0Point = try point(4, in: views[0])
        views[0].mouseDown(with: try down(at: row0Point, in: window, clicks: 3))
        selection.end(at: row0Point)
        #expect(selection.copiedText == "Alpha beta gamma")
        #expect(views[0].selectedRange() == NSRange(location: 0, length: (texts[0] as NSString).length))

        // Triple-click row 2 replaces row 0 completely.
        let row2Point = try point(3, in: views[2])
        views[2].mouseDown(with: try down(at: row2Point, in: window, clicks: 3))
        selection.end(at: row2Point)
        #expect(selection.copiedText == "Zeta eta theta")
        #expect(views[0].selectedRange().length == 0, "prior paragraph selection must be cleared")
        #expect(views[2].selectedRange() == NSRange(location: 0, length: (texts[2] as NSString).length))

        // Triple-click-drag from row 1 to row 2 selects both paragraphs cleanly.
        let row1Point = try point(2, in: views[1])
        views[1].mouseDown(with: try down(at: row1Point, in: window, clicks: 3))
        selection.end(at: row2Point)
        #expect(selection.copiedText == "Delta epsilon\n\nZeta eta theta")
        #expect(views[0].selectedRange().length == 0)
    }

    @Test func highlightNilClearsOrphanedNativeSelectedRangeEvenWhenPaintedWasNil() throws {
        let (selection, _, views, window) = try mount()
        defer { window.contentView = nil }

        // Simulate an orphaned native AppKit selection while TranscriptSelection.range and painted are nil.
        #expect(selection.range == nil)
        views[0].setSelectedRange(NSRange(location: 0, length: 5))
        #expect(views[0].selectedRange() == NSRange(location: 0, length: 5))

        // Direct highlight(nil) must clear the orphaned native selection.
        views[0].highlight(nil)
        #expect(views[0].selectedRange().length == 0)

        // TranscriptSelection.clear() must also clear orphaned native selections even when range is already nil.
        views[1].setSelectedRange(NSRange(location: 2, length: 4))
        #expect(selection.hasNativeSelection)
        selection.clear()
        #expect(views[1].selectedRange().length == 0)
        #expect(!selection.hasNativeSelection)
    }

    @Test func singleClickInsideSelectedTextWithoutDragClearsSelection() throws {
        let (selection, _, views, window) = try mount()
        defer { window.contentView = nil }

        // Select "Alpha beta" in row 0.
        selection.begin(views[0], event: try down(at: try point(0, in: views[0]), in: window))
        selection.end(at: try point(10, in: views[0]))
        #expect(selection.copiedText == "Alpha beta")

        // Single click inside selected text without dragging immediately clears selection.
        let inside = try point(4, in: views[0])
        views[0].mouseDown(with: try down(at: inside, in: window, clicks: 1))
        #expect(views[0].selectedRange().length == 0)
        selection.end(at: inside)
        #expect(!selection.hasText)
        #expect(selection.range == nil)
        #expect(views[0].selectedRange().length == 0)
    }

    @Test func shiftClickInsideTextExtendsExistingCharacterSelection() throws {
        let (selection, _, views, window) = try mount()
        defer { window.contentView = nil }

        // Double-click "Alpha" in row 0.
        let alphaPoint = try point(2, in: views[0])
        views[0].mouseDown(with: try down(at: alphaPoint, in: window, clicks: 2))
        selection.end(at: alphaPoint)
        #expect(selection.copiedText == "Alpha")

        // Shift+click at "epsilon" (offset 6) in row 1 extends across messages.
        let shiftTarget = try point(6, in: views[1])
        views[1].mouseDown(with: try down(at: shiftTarget, in: window, clicks: 1, flags: .shift))
        selection.end(at: shiftTarget)
        #expect(selection.copiedText == "Alpha beta gamma\n\nDelta ")
    }
}
