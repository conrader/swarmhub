import AppKit
import SwiftUI
import Testing
@testable import AgentApp

// Render the editor and toolbar offscreen at 2× and check the AppKit-backed controls and growing draft.
// Set SWARMHUB_COMPOSER_SHOTS to a directory to save the renders.
private let canvas = NSSize(width: 640, height: 300)
private let scale: CGFloat = 2

@MainActor private struct RenderedComposer {
    /// The composer's probes (`composer_attach`, `composer_manage`, `composer_input`, …), top-left points in the canvas.
    let slots: [String: CGRect]
    let bitmap: NSBitmapImageRep
    /// The editor's text view and the height its scroll view shows.
    let textViewHeight: CGFloat?, visibleHeight: CGFloat?

    var controls: [String] { ["composer_attach", "composer_send"] }

    /// The vertical middle (points) of the pixels in `rect` that differ from the composer's background.
    func inkMidY(in rect: CGRect) -> CGFloat? { inkRows(in: rect).map { ($0.lowerBound + $0.upperBound) / 2 } }

    /// The top and bottom edges (points) of the pixels in `rect` that differ from the composer's background.
    func inkRows(in rect: CGRect) -> ClosedRange<CGFloat>? {
        guard let background = color(at: CGPoint(x: rect.maxX - 1, y: rect.minY)) else { return nil }
        var top: Int?, bottom: Int?
        let rows = Int((rect.minY * scale).rounded(.down))..<Int((rect.maxY * scale).rounded(.up))
        let columns = Int((rect.minX * scale).rounded(.down))..<Int((rect.maxX * scale).rounded(.up))
        for y in rows where y >= 0 && y < bitmap.pixelsHigh {
            for x in columns where x >= 0 && x < bitmap.pixelsWide {
                guard let pixel = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB) else { continue }
                let difference = max(abs(pixel.redComponent - background.redComponent), abs(pixel.greenComponent - background.greenComponent),
                                     abs(pixel.blueComponent - background.blueComponent))
                if difference > 0.08 { top = top ?? y; bottom = y; break }
            }
        }
        guard let top, let bottom else { return nil }
        return CGFloat(top) / scale...CGFloat(bottom + 1) / scale
    }

    /// Each control's drawn extent, read in its slot widened 6 pt up and down (short of the composer's border) so an overflowing control shows.
    func controlInk() -> [String: ClosedRange<CGFloat>] {
        controls.reduce(into: [:]) { result, id in if let rect = slots[id], let rows = inkRows(in: rect.insetBy(dx: 0, dy: -6)) { result[id] = rows } }
    }

    private func color(at point: CGPoint) -> NSColor? {
        bitmap.colorAt(x: Int(point.x * scale), y: Int(point.y * scale))?.usingColorSpace(.deviceRGB)
    }
}

@MainActor private func probes(in host: NSView) -> [String: CGRect] {
    var frames: [String: CGRect] = [:]
    func visit(_ view: NSView) {
        if let probe = view as? ChromeProbeView, probe.probeID.hasPrefix("composer_"), !probe.isHiddenOrHasHiddenAncestor {
            let rect = probe.convert(probe.bounds, to: host)
            frames[probe.probeID] = host.isFlipped ? rect : CGRect(x: rect.minX, y: host.bounds.height - rect.maxY, width: rect.width, height: rect.height)
        }
        view.subviews.forEach(visit)
    }
    visit(host)
    return frames
}

@MainActor private func textView(in view: NSView) -> NSTextView? {
    if let textView = view as? NSTextView { return textView }
    for child in view.subviews { if let found = textView(in: child) { return found } }
    return nil
}

/// The composer as a 1:1 chat with the manager bot shows it: Add, draft, Send.
@MainActor private func renderComposer(_ text: String, shot: String) async throws -> RenderedComposer {
    _ = NSApplication.shared
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let appearance = NSAppearance(named: .darkAqua)
    let root = VStack(spacing: 0) {
        Spacer(minLength: 0)
        ComposerView(text: .constant(text), attachments: .constant([]), isStreaming: false, send: {}, stop: {},
                     manageActions: [.newBot])
    }
    .frame(width: canvas.width, height: canvas.height).background(AppColor.chat).environment(\.colorScheme, .dark).environmentObject(store)
    let host = NSHostingView(rootView: root)
    host.appearance = appearance
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: canvas), styleMask: [.borderless], backing: .buffered, defer: true)
    window.appearance = appearance; window.isReleasedWhenClosed = false
    window.contentView = host; host.frame = NSRect(origin: .zero, size: canvas)
    defer { window.contentView = nil; window.close() }
    try await waitUntil { host.layoutSubtreeIfNeeded(); return probes(in: host)["composer_send"] != nil }
    // Let SwiftUI settle (the sizing text, the editor's text view) before drawing.
    for _ in 0..<3 { host.layoutSubtreeIfNeeded(); try await Task.sleep(for: .milliseconds(100)) }
    let bitmap = try #require(NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(canvas.width * scale), pixelsHigh: Int(canvas.height * scale),
                                               bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                                               bytesPerRow: 0, bitsPerPixel: 0))
    bitmap.size = canvas
    (appearance ?? host.effectiveAppearance).performAsCurrentDrawingAppearance { host.cacheDisplay(in: host.bounds, to: bitmap) }
    if let folder = ProcessInfo.processInfo.environment["SWARMHUB_COMPOSER_SHOTS"], let png = bitmap.representation(using: .png, properties: [:]) {
        try? png.write(to: URL(fileURLWithPath: folder).appending(path: "composer-\(shot).png"))
    }
    let editor = textView(in: host)
    return RenderedComposer(slots: probes(in: host), bitmap: bitmap, textViewHeight: editor?.frame.height,
                            visibleHeight: editor?.enclosingScrollView?.contentView.bounds.height)
}

/// The editor grows above its bottom-aligned Add and Send controls.
@MainActor private func expectRow(_ composer: RenderedComposer) throws {
    let input = try #require(composer.slots["composer_input"])
    let attach = try #require(composer.slots["composer_attach"])
    let send = try #require(composer.slots["composer_send"])
    #expect(attach.maxX < input.minX && input.maxX < send.minX)
    #expect(composer.slots["composer_manage"] == nil)
    for id in composer.controls {
        let slot = try #require(composer.slots[id])
        #expect(abs(slot.width - ComposerMetrics.control) < 0.5 && abs(slot.height - ComposerMetrics.control) < 0.5)
        #expect(abs(slot.midY - send.midY) < 0.5)
        #expect(abs(slot.maxY - input.maxY) < 0.5)
    }
}

/// Each control's pixels stay inside its slot and are centred vertically.
@MainActor private func expectControlsCentred(_ composer: RenderedComposer) throws {
    let send = try #require(composer.slots["composer_send"])
    let ink = composer.controlInk()
    #expect(Set(ink.keys) == Set(composer.controls), "controls drawn: \(ink)")
    for (id, rows) in ink.sorted(by: { $0.key < $1.key }) {
        let mid = (rows.lowerBound + rows.upperBound) / 2
        #expect(abs(mid - send.midY) <= 1, "\(id) is drawn centred at \(mid), the row's centre is \(send.midY)")
        #expect(rows.upperBound - rows.lowerBound <= ComposerMetrics.control + 0.5)
    }
}

/// A text line's ink centre sits slightly below its line box's (caps above, a descender below): within 2 pt of `band`.
private let textTolerance: CGFloat = 2

@Suite(.serialized) @MainActor struct ComposerLayoutTests {
    @Test func emptyComposerCentresEveryControlAndThePlaceholder() async throws {
        let composer = try await renderComposer("", shot: "empty")
        try expectRow(composer)
        try expectControlsCentred(composer)
        let input = try #require(composer.slots["composer_input"])
        #expect(abs(input.height - ComposerMetrics.minInput) < 0.5, "empty draft is one line tall: \(input.height)")
        let text = CGRect(x: input.minX, y: input.minY, width: input.width * 0.6, height: ComposerMetrics.textInset + 16)
        let placeholder = try #require(composer.inkMidY(in: text), "the placeholder is drawn on the first line")
        #expect(abs(placeholder - (input.minY + ComposerMetrics.control / 2)) <= textTolerance, "placeholder at \(placeholder), first line band at \(input.minY + ComposerMetrics.control / 2)")
    }

    @Test func typedLineSitsWhereThePlaceholderDid() async throws {
        let empty = try await renderComposer("", shot: "empty-for-typed")
        let typed = try await renderComposer("Message typing", shot: "typed")
        try expectRow(typed)
        try expectControlsCentred(typed)
        let input = try #require(typed.slots["composer_input"])
        #expect(abs(input.height - ComposerMetrics.minInput) < 0.5, "one typed line keeps one line of height: \(input.height)")
        let region = CGRect(x: input.minX, y: input.minY, width: input.width * 0.6, height: ComposerMetrics.textInset + 16)
        let line = try #require(typed.inkMidY(in: region), "the typed text is drawn")
        let placeholder = try #require(empty.inkMidY(in: region))
        #expect(abs(line - placeholder) <= 1, "typed line at \(line), placeholder at \(placeholder)")
        #expect(typed.textViewHeight.map { $0 <= (typed.visibleHeight ?? 0) + 0.5 } ?? false, "no scrolling: \(String(describing: typed.textViewHeight)) in \(String(describing: typed.visibleHeight))")
    }

    @Test func multilineDraftGrowsAboveTheToolbar() async throws {
        let composer = try await renderComposer("Line one\nLine two\nLine three\nLine four", shot: "four-lines")
        try expectRow(composer)
        try expectControlsCentred(composer)
        let input = try #require(composer.slots["composer_input"])
        #expect(input.height > ComposerMetrics.control + 2 * 14 && input.height < ComposerMetrics.maxInput, "four lines: \(input.height)")
        #expect(composer.textViewHeight.map { $0 <= (composer.visibleHeight ?? 0) + 0.5 } ?? false,
                "four lines fit without scrolling: \(String(describing: composer.textViewHeight)) in \(String(describing: composer.visibleHeight))")
        // The first line's box only (inset + one 16 pt line), so the second line's capitals stay out of it.
        let firstLine = CGRect(x: input.minX, y: input.minY, width: input.width * 0.6, height: ComposerMetrics.textInset + 16)
        let first = try #require(composer.inkMidY(in: firstLine))
        let band = input.minY + ComposerMetrics.control / 2
        #expect(abs(first - band) <= textTolerance, "first line centred at \(first), its band at \(band)")
    }

    @Test func longDraftStopsGrowingAndScrolls() async throws {
        let composer = try await renderComposer((1...30).map { "Line \($0)" }.joined(separator: "\n"), shot: "thirty-lines")
        try expectRow(composer)
        try expectControlsCentred(composer)
        let input = try #require(composer.slots["composer_input"])
        #expect(abs(input.height - ComposerMetrics.maxInput) < 0.5, "capped: \(input.height)")
        #expect(composer.textViewHeight.map { $0 > (composer.visibleHeight ?? .infinity) } ?? false, "the editor scrolls the rest")
    }

    @Test func busyComposerKeepsEditorAndFollowUpControlsInsideNarrowChat() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        let view = ComposerView(text: .constant("Please check the logs"), attachments: .constant([]),
                                isStreaming: true, canSteer: true, send: {}, stop: {}, queueFollowUp: {})
        try await withMountedBlock(view, fixture: fixture, size: .init(width: 350, height: 220)) { host in
            _ = try await mountedText(host)
            let frames = probes(in: host)
            let editor = try #require(frames["composer_input"])
            #expect(editor.width > 200)
            for name in ["composer_steer", "composer_queue", "composer_send"] {
                let frame = try #require(frames[name])
                #expect(frame.minY >= editor.maxY)
                #expect(frame.minX >= 12 && frame.maxX <= 338)
            }
        }
    }

    @Test func singleLineAndAdaptiveGutters() {
        #expect(ComposerMetrics.minLines == 1)
        #expect(ComposerMetrics.minInput == ComposerMetrics.control)
        #expect(ReadingMetrics.gutter(for: 350) == 12)
        #expect(ReadingMetrics.gutter(for: 519) == 16)
        #expect(ReadingMetrics.gutter(for: 720) == 24)
    }

    @Test func sizingTextKeepsEmptyAndTrailingLines() {
        #expect(ComposerMetrics.sizingText("") == " ")
        #expect(ComposerMetrics.sizingText("One\n") == "One\n ")
        #expect(ComposerMetrics.sizingText("One\nTwo") == "One\nTwo")
    }
}
