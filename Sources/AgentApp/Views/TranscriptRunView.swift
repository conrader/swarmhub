import AppKit
import SwiftUI

private struct TranscriptRowKey: EnvironmentKey { static let defaultValue: TranscriptRowID? = nil }
private struct TranscriptControllerKey: EnvironmentKey { static let defaultValue: TranscriptSelection? = nil }
private struct DeferTranscriptTextViewsKey: EnvironmentKey { static let defaultValue = false }
extension EnvironmentValues {
    var transcriptRow: TranscriptRowID? {
        get { self[TranscriptRowKey.self] }
        set { self[TranscriptRowKey.self] = newValue }
    }
    var transcriptSelection: TranscriptSelection? {
        get { self[TranscriptControllerKey.self] }
        set { self[TranscriptControllerKey.self] = newValue }
    }
    var deferTranscriptTextViews: Bool {
        get { self[DeferTranscriptTextViewsKey.self] }
        set { self[DeferTranscriptTextViewsKey.self] = newValue }
    }
}

struct TranscriptRunView: View {
    @Environment(\.transcriptRow) private var row
    @Environment(\.transcriptSelection) private var selection
    @Environment(\.deferTranscriptTextViews) private var deferTextViews
    @Environment(\.chatFindHighlights) private var find
    let run: TranscriptText.Run
    var style: TranscriptFont = .body
    var body: some View {
        if let row, let selection {
            if deferTextViews {
                DeferredRunView(run: run, style: style, find: find)
            } else {
                NativeRun(run: run, style: style, row: row, selection: selection, find: find)
            }
        } else {
            Text(run.value.highlightingInlineCode).font(style.swiftUIFont)
                .lineSpacing(style == .code ? 2 : TranscriptFont.proseLineSpacing).textSelection(.enabled)
        }
    }
}

extension AttributedString {
    var highlightingInlineCode: Self {
        var styled = self
        for run in runs where run.inlinePresentationIntent?.contains(.code) == true {
            styled[run.range].backgroundColor = Color(nsColor: AppColor.inlineCodeFill)
        }
        return styled
    }
}

enum TranscriptFont: Equatable, Hashable {
    case body, bold, heading(Int), code, marker, caption

    private struct FontKey: Hashable {
        let style: TranscriptFont
        let code: Bool
        let bold: Bool
        let italic: Bool
    }

    private struct RenderKey: Hashable {
        let value: AttributedString
        let style: TranscriptFont
    }

    @MainActor private static var fontCache: [FontKey: NSFont] = [:]
    private struct GenerationalCache<Key: Hashable, Value> {
        private var current: [Key: Value] = [:]
        private var previous: [Key: Value] = [:]
        let cap: Int
        init(cap: Int) { self.cap = cap }
        mutating func get(_ key: Key) -> Value? {
            if let v = current[key] { return v }
            if let v = previous.removeValue(forKey: key) {
                set(v, for: key)
                return v
            }
            return nil
        }
        mutating func set(_ value: Value, for key: Key) {
            if current.count >= cap {
                previous = current
                current.removeAll(keepingCapacity: true)
            }
            current[key] = value
        }
    }
    @MainActor private static var attributedCache = GenerationalCache<RenderKey, NSAttributedString>(cap: 2048)
    @MainActor private static var sizeCache = GenerationalCache<RenderKey, [CGFloat: CGSize]>(cap: 2048)
    @MainActor private static let measureStorage = NSTextStorage()
    @MainActor private static let measureLayout: NSLayoutManager = {
        let layout = NSLayoutManager()
        measureStorage.addLayoutManager(layout)
        return layout
    }()
    @MainActor private static let measureContainer: NSTextContainer = {
        let container = NSTextContainer(size: CGSize(width: 1, height: CGFloat.greatestFiniteMagnitude))
        container.lineFragmentPadding = 0
        measureLayout.addTextContainer(container)
        return container
    }()
    static let proseLineSpacing: CGFloat = 4

    @MainActor private static let defaultParagraph: NSParagraphStyle = {
        let p = NSMutableParagraphStyle()
        p.lineSpacing = proseLineSpacing
        return p.copy() as! NSParagraphStyle
    }()
    @MainActor private static let codeParagraph: NSParagraphStyle = {
        let p = NSMutableParagraphStyle()
        p.lineSpacing = 2
        return p.copy() as! NSParagraphStyle
    }()

    @MainActor var font: NSFont {
        switch self {
        case .heading(let level):
            let size: CGFloat = switch level { case 1: 22; case 2: 17; default: ReadingMetrics.typeSize }
            return .systemFont(ofSize: size, weight: .semibold)
        case .code: return .monospacedSystemFont(ofSize: ReadingMetrics.codeSize, weight: .regular)
        case .marker: return .monospacedDigitSystemFont(ofSize: ReadingMetrics.typeSize, weight: .regular)
        case .caption: return .systemFont(ofSize: NSFont.smallSystemFontSize)
        default: return .systemFont(ofSize: ReadingMetrics.typeSize, weight: self == .bold ? .bold : .regular)
        }
    }

    @MainActor var swiftUIFont: Font {
        switch self {
        case .heading(let level):
            let size: CGFloat = switch level { case 1: 22; case 2: 17; default: ReadingMetrics.typeSize }
            return .system(size: size, weight: .semibold)
        case .code: return .system(size: ReadingMetrics.codeSize, weight: .regular, design: .monospaced)
        case .marker: return .system(size: ReadingMetrics.typeSize, weight: .regular).monospacedDigit()
        case .caption: return .system(size: NSFont.smallSystemFontSize)
        case .bold: return .system(size: ReadingMetrics.typeSize, weight: .bold)
        case .body: return .system(size: ReadingMetrics.typeSize, weight: .regular)
        }
    }

    @MainActor private func resolvedFont(code: Bool, bold: Bool, italic: Bool) -> NSFont {
        let key = FontKey(style: self, code: code, bold: bold, italic: italic)
        if let cached = Self.fontCache[key] { return cached }
        let base = font
        var face = code ? NSFont.monospacedSystemFont(ofSize: base.pointSize, weight: .regular) : base
        if bold { face = NSFontManager.shared.convert(face, toHaveTrait: .boldFontMask) }
        if italic { face = NSFontManager.shared.convert(face, toHaveTrait: .italicFontMask) }
        Self.fontCache[key] = face
        return face
    }

    @MainActor func render(_ value: AttributedString) -> NSAttributedString {
        let key = RenderKey(value: value, style: self)
        if let cached = Self.attributedCache.get(key) { return cached }
        let paragraph = self == .code ? Self.codeParagraph : Self.defaultParagraph
        let color = self == .marker ? NSColor.controlAccentColor : NSColor.labelColor
        var result: NSMutableAttributedString?
        let built: NSAttributedString
        for run in value.runs {
            let intent = run.inlinePresentationIntent ?? []
            let isCode = intent.contains(.code)
            let face = resolvedFont(code: isCode, bold: intent.contains(.stronglyEmphasized), italic: intent.contains(.emphasized))
            var attrs: [NSAttributedString.Key: Any] = [.font: face, .paragraphStyle: paragraph, .foregroundColor: color]
            if isCode { attrs[.backgroundColor] = AppColor.inlineCodeFill }
            if let link = run.link { attrs[.link] = link }
            if intent.contains(.strikethrough) { attrs[.strikethroughStyle] = NSUnderlineStyle.single.rawValue }
            let piece = NSAttributedString(string: String(value[run.range].characters), attributes: attrs)
            if let result {
                result.append(piece)
            } else if run.range.upperBound == value.endIndex {
                Self.attributedCache.set(piece, for: key)
                return piece
            } else {
                let mutable = NSMutableAttributedString(attributedString: piece)
                result = mutable
            }
        }
        built = result ?? NSAttributedString(string: "")
        Self.attributedCache.set(built, for: key)
        return built
    }

    @MainActor static func cachedSize(for value: AttributedString, style: TranscriptFont, width: CGFloat) -> CGSize? {
        sizeCache.get(RenderKey(value: value, style: style))?[width]
    }

    @MainActor static func cacheSize(_ size: CGSize, for value: AttributedString, style: TranscriptFont, width: CGFloat) {
        let key = RenderKey(value: value, style: style)
        var widths = sizeCache.get(key) ?? [:]
        if widths.count >= 8 { widths.removeAll(keepingCapacity: true) }
        widths[width] = size
        sizeCache.set(widths, for: key)
    }

    @MainActor static func measure(_ attributed: NSAttributedString, value: AttributedString, style: TranscriptFont, width: CGFloat) -> CGSize {
        if let cached = cachedSize(for: value, style: style, width: width) { return cached }
        let container = measureContainer
        container.containerSize = CGSize(width: width, height: .greatestFiniteMagnitude)
        measureStorage.setAttributedString(attributed)
        measureLayout.ensureLayout(for: container)
        let used = measureLayout.usedRect(for: container)
        let size = CGSize(width: min(width, ceil(used.width)), height: max(ceil(used.height), ceil(style.font.ascender - style.font.descender)))
        cacheSize(size, for: value, style: style, width: width)
        return size
    }

    @MainActor static func draw(_ attributed: NSAttributedString, width: CGFloat) {
        let container = measureContainer
        container.containerSize = CGSize(width: max(1, width), height: .greatestFiniteMagnitude)
        measureStorage.setAttributedString(attributed)
        measureLayout.ensureLayout(for: container)
        let range = measureLayout.glyphRange(for: container)
        measureLayout.drawBackground(forGlyphRange: range, at: .zero)
        measureLayout.drawGlyphs(forGlyphRange: range, at: .zero)
    }
}

/// Lightweight pure-SwiftUI text run used for offscreen, scrolling, and hidden-pool rows.
/// Allocates zero `NSView`/`NSTextView`/`NSLayoutManager`/`CALayer` objects and opts out of hit testing
/// so clicks pass through to `MessageSelection` (which upgrades the clicked row on demand).
private struct DeferredRunView: View {
    let run: TranscriptText.Run
    let style: TranscriptFont
    let find: ChatFindHighlights?

    var body: some View {
        var value = run.value.highlightingInlineCode
        if let find {
            let text = String(value.characters)
            for hit in find.inRun(offset: run.offset, length: text.utf16.count) {
                guard let range = Range(hit.range, in: text),
                      let start = AttributedString.Index(range.lowerBound, within: value),
                      let end = AttributedString.Index(range.upperBound, within: value) else { continue }
                value[start..<end].backgroundColor = Color(nsColor: findColor(current: hit.current))
                if hit.current { value[start..<end].foregroundColor = .black }
            }
        }
        return Text(value)
            .font(style.swiftUIFont)
            .lineSpacing(style == .code ? 2 : TranscriptFont.proseLineSpacing)
            .foregroundStyle(style == .marker ? Color(nsColor: .controlAccentColor) : Color(nsColor: .labelColor))
            .fixedSize(horizontal: false, vertical: true)
            .allowsHitTesting(false)
    }
}

private struct NativeRun: NSViewRepresentable {
    let run: TranscriptText.Run
    let style: TranscriptFont
    let row: TranscriptRowID
    let selection: TranscriptSelection
    let find: ChatFindHighlights?

    func makeNSView(context: Context) -> TranscriptTextView {
        let view = TranscriptTextView(usingTextLayoutManager: false)
        view.drawsBackground = false
        view.isEditable = false
        view.isSelectable = true
        view.linkTextAttributes = [.foregroundColor: NSColor.linkColor, .underlineStyle: NSUnderlineStyle.single.rawValue,
                                   .cursor: NSCursor.pointingHand]
        view.textContainerInset = .zero
        view.textContainer?.lineFragmentPadding = 0
        view.textContainer?.widthTracksTextView = true
        view.isVerticallyResizable = false
        view.isContinuousSpellCheckingEnabled = false
        view.isGrammarCheckingEnabled = false
        view.isAutomaticSpellingCorrectionEnabled = false
        view.isAutomaticLinkDetectionEnabled = false
        view.isAutomaticDataDetectionEnabled = false
        view.isAutomaticDashSubstitutionEnabled = false
        view.isAutomaticQuoteSubstitutionEnabled = false
        view.isAutomaticTextReplacementEnabled = false
        view.usesFindBar = false
        view.usesFindPanel = false
        view.allowsDocumentBackgroundColorChange = false
        return view
    }

    func updateNSView(_ view: TranscriptTextView, context: Context) {
        view.openLink = context.environment.openURL
        view.row = row
        let findChanged = view.find != find || (find != nil && view.offset != run.offset)
        view.offset = run.offset
        if view.value != run.value || view.style != style || findChanged {
            view.find = find
            view.value = run.value
            view.style = style
            view.measuredSizes.removeAll(keepingCapacity: true)
            view.highlight(nil)
            let rendered = style.render(run.value)
            if let find {
                let marked = NSMutableAttributedString(attributedString: rendered)
                for hit in find.inRun(offset: run.offset, length: marked.length) {
                    marked.addAttribute(.backgroundColor, value: findColor(current: hit.current), range: hit.range)
                    if hit.current { marked.addAttribute(.foregroundColor, value: NSColor.black, range: hit.range) }
                }
                view.textStorage?.setAttributedString(marked)
            } else {
                view.textStorage?.setAttributedString(rendered)
            }
        }
        if view.selection !== selection {
            view.selection?.detach(view)
            view.selection = selection
            selection.attach(view)
        }
        selection.paint(view)
    }

    static func dismantleNSView(_ view: TranscriptTextView, coordinator: ()) {
        view.selection?.detach(view)
        view.selection = nil
        view.row = nil
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView view: TranscriptTextView, context: Context) -> CGSize? {
        let width = max(1, proposal.width ?? CGFloat.greatestFiniteMagnitude)
        let current = view.style == style && view.value == run.value
        if current, let size = view.measuredSizes[width] { return size }
        if let cached = TranscriptFont.cachedSize(for: run.value, style: style, width: width) {
            if current {
                if view.measuredSizes.count >= 8 { view.measuredSizes.removeAll(keepingCapacity: true) }
                view.measuredSizes[width] = cached
            }
            return cached
        }
        guard let container = view.textContainer, let layout = view.layoutManager else { return nil }
        let original = container.containerSize
        defer { container.containerSize = original }
        container.containerSize = CGSize(width: width, height: .greatestFiniteMagnitude)
        layout.ensureLayout(for: container)
        let used = layout.usedRect(for: container)
        let size = CGSize(width: min(width, ceil(used.width)), height: max(ceil(used.height), ceil(style.font.ascender - style.font.descender)))
        if current {
            if view.measuredSizes.count >= 8 { view.measuredSizes.removeAll(keepingCapacity: true) }
            view.measuredSizes[width] = size
            TranscriptFont.cacheSize(size, for: run.value, style: style, width: width)
        }
        return size
    }
}

private func findColor(current: Bool) -> NSColor {
    current ? NSColor(srgbRed: 1, green: 0.81, blue: 0.27, alpha: 1) : NSColor.systemYellow.withAlphaComponent(0.28)
}

final class TranscriptTextView: NSTextView {
    fileprivate var find: ChatFindHighlights?
    weak var selection: TranscriptSelection?
    var openLink = ExternalLink.action()
    var row: TranscriptRowID?
    var offset = 0
    var style: TranscriptFont?
    var value: AttributedString?

    fileprivate var measuredSizes: [CGFloat: CGSize] = [:]
    private var painted: NSRange?

    /// AppKit's inactive text views can suppress the selection fill. Keep their actual
    /// selected ranges available to accessibility and paint the same range in every run.
    func highlight(_ selection: NSRange?) {
        let next = selection.flatMap { $0.length > 0 ? $0 : nil }
        if next == painted {
            if next == nil, selectedRange().length > 0 {
                setSelectedRange(NSRange(location: 0, length: 0))
            }
            return
        }
        if let painted { layoutManager?.removeTemporaryAttribute(.backgroundColor, forCharacterRange: painted) }
        painted = next
        if let next {
            layoutManager?.addTemporaryAttribute(.backgroundColor, value: NSColor.selectedTextBackgroundColor, forCharacterRange: next)
        }
        setSelectedRange(next ?? NSRange(location: 0, length: 0))
    }

    override func mouseDown(with event: NSEvent) {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        guard let selection, let window, selection.reader?.window === window,
              !flags.contains(.command), !flags.contains(.control) else {
            super.mouseDown(with: event)
            return
        }
        if flags.contains(.shift) {
            if selection.hasText {
                selection.extend(self, event: event)
            }
            return
        }
        selection.begin(self, event: event)
    }

    override func clicked(onLink link: Any, at charIndex: Int) {
        if let url = link as? URL { openLink(url) }
        else if let string = link as? String, let url = URL(string: string) { openLink(url) }
    }

    override func copy(_ sender: Any?) {
        if let selection, selection.hasText {
            let text = selection.copiedText
            if !text.isEmpty { copyToPasteboard(text); return }
        }
        super.copy(sender)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask).subtracting(.capsLock)
        if flags == .command, event.charactersIgnoringModifiers?.lowercased() == "c",
           (selection?.hasText == true || selectedRange().length > 0) {
            copy(nil)
            return true
        }
        return super.performKeyEquivalent(with: event)
    }

    override func selectAll(_ sender: Any?) {
        if let selection, let window, selection.reader?.window === window { selection.selectAll() } else { super.selectAll(sender) }
    }
}
