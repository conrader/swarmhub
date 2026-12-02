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

    private func down(at p: CGPoint, in window: NSWindow, clicks: Int = 1) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: p, modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber,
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
}
