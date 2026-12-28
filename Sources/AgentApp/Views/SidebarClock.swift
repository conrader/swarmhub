import AppKit
import Combine
import SwiftUI

/// The one clock the working sidebar rows read their "working" line from: a single timer that ticks every `interval`
/// seconds, instead of a one-second timer per row. Each row subscribes while it is shown; the timer runs while at
/// least one subscription lives and stops when the last one ends, so no count has to be kept in step by hand.
@MainActor final class SidebarClock {
    static let shared = SidebarClock()
    static let interval: TimeInterval = 5
    let ticks: AnyPublisher<Date, Never>

    init(interval: TimeInterval = SidebarClock.interval) {
        ticks = Timer.publish(every: interval, tolerance: 1, on: .main, in: .common).autoconnect().share().eraseToAnyPublisher()
    }
}

/// Redraws `content` with the shared sidebar clock's time while it is on screen; it reads the time when it appears.
struct SidebarTicking<Content: View>: View {
    @State private var now = Date()
    let content: (Date) -> Content
    init(@ViewBuilder content: @escaping (Date) -> Content) { self.content = content }
    var body: some View {
        content(now).onReceive(SidebarClock.shared.ticks) { now = $0 }.onAppear { now = Date() }
    }
}

/// How often a live timer in a step or a working header ticks: every second while a window of the app can be seen,
/// rarely while every window is hidden (`AppVisibility`).
enum LiveTick {
    static func interval(inFront: Bool) -> TimeInterval { inFront ? 1 : 60 }
}

/// Shared 1s/60s timer registry for AppKit duration leaves so active helper/step durations update via
/// `needsDisplay = true` without mounting per-row `TimelineView`s or invalidating SwiftUI layout graphs.
@MainActor final class LiveDurationTicker {
    static let shared = LiveDurationTicker()
    private var listeners: [ObjectIdentifier: (Date) -> Void] = [:]
    private var timer: Timer?
    private(set) var timerInterval: TimeInterval = 0
    private var visibilityWatch: AnyCancellable?
    private var inFront: Bool

    init(visible: AnyPublisher<Bool, Never> = AppVisibility.shared.$anyWindowShown.eraseToAnyPublisher(),
         initialInFront: Bool = AppVisibility.shared.anyWindowShown) {
        self.inFront = initialInFront
        visibilityWatch = visible.removeDuplicates().sink { [weak self] shown in
            MainActor.assumeIsolated {
                guard let self, self.inFront != shown else { return }
                self.inFront = shown
                self.syncTimer()
                if shown, !self.listeners.isEmpty {
                    let now = Date()
                    for listener in self.listeners.values { listener(now) }
                }
            }
        }
    }

    func add(_ id: ObjectIdentifier, listener: @escaping (Date) -> Void) {
        listeners[id] = listener
        syncTimer()
    }

    func remove(_ id: ObjectIdentifier) {
        listeners.removeValue(forKey: id)
        if listeners.isEmpty {
            timer?.invalidate()
            timer = nil
            timerInterval = 0
        }
    }

    func syncTimer() {
        guard !listeners.isEmpty else { return }
        let want = LiveTick.interval(inFront: inFront)
        if timer != nil && timerInterval == want { return }
        timer?.invalidate()
        timerInterval = want
        let created = Timer(timeInterval: want, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                let now = Date()
                for listener in self.listeners.values { listener(now) }
            }
        }
        created.tolerance = want >= 60 ? 5 : 0.2
        RunLoop.main.add(created, forMode: .common)
        timer = created
    }
}

/// Pure AppKit text leaf for ticking durations. Redraws in place via `needsDisplay = true` when text fits
/// the reserved width bucket, eliminating `NSHostingView.layout()` passes on 1 Hz timer ticks.
struct LiveDurationText: View {
    let font: NSFont
    let alignment: NSTextAlignment
    let textProvider: (Date) -> String?

    var body: some View {
        // SwiftUI takes the top edge of an AppKit view for its baseline: beside a name the time hung a line lower and
        // made that line twice as high (#todo-6765). The label draws its text in the middle of its height.
        let belowMiddle = (font.ascender + font.descender) / 2
        LiveDurationLabel(font: font, alignment: alignment, textProvider: textProvider)
            .alignmentGuide(.firstTextBaseline) { $0.height / 2 + belowMiddle }
            .alignmentGuide(.lastTextBaseline) { $0.height / 2 + belowMiddle }
    }
}

private struct LiveDurationLabel: NSViewRepresentable {
    let font: NSFont
    let alignment: NSTextAlignment
    let textProvider: (Date) -> String?

    final class LabelView: NSView {
        var font: NSFont
        var alignment: NSTextAlignment
        var textProvider: (Date) -> String?
        private var currentText: String
        private var reservedWidth: CGFloat

        init(font: NSFont, alignment: NSTextAlignment, textProvider: @escaping (Date) -> String?) {
            self.font = font
            self.alignment = alignment
            self.textProvider = textProvider
            let initial = textProvider(Date()) ?? ""
            self.currentText = initial
            self.reservedWidth = Self.bucketWidth(Self.measureWidth(initial, font: font))
            super.init(frame: .zero)
            wantsLayer = true
            layerContentsRedrawPolicy = .onSetNeedsDisplay
            layer?.isOpaque = false
        }

        @available(*, unavailable) required init?(coder: NSCoder) { fatalError() }

        override var isFlipped: Bool { true }
        override var isOpaque: Bool { false }
        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override var intrinsicContentSize: NSSize {
            let lineHeight = ceil(font.ascender - font.descender + font.leading)
            return NSSize(width: reservedWidth, height: max(12, lineHeight))
        }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if window != nil {
                LiveDurationTicker.shared.add(ObjectIdentifier(self)) { [weak self] now in
                    self?.tick(now)
                }
                tick(Date())
            } else {
                LiveDurationTicker.shared.remove(ObjectIdentifier(self))
            }
        }

        deinit {
            let id = ObjectIdentifier(self)
            Task { @MainActor in LiveDurationTicker.shared.remove(id) }
        }

        private static func measureWidth(_ text: String, font: NSFont) -> CGFloat {
            guard !text.isEmpty else { return 0 }
            return ceil((text as NSString).size(withAttributes: [.font: font]).width)
        }

        private static func bucketWidth(_ width: CGFloat) -> CGFloat {
            width <= 0 ? 0 : max(24, ceil(width / 12) * 12)
        }

        func tick(_ now: Date) {
            guard let window, window.isVisible, !isHiddenOrHasHiddenAncestor, !visibleRect.isEmpty else { return }
            let next = textProvider(now) ?? ""
            guard next != currentText else { return }
            currentText = next
            let measured = Self.measureWidth(next, font: font)
            if measured > reservedWidth || (measured == 0 && reservedWidth > 0) {
                reservedWidth = Self.bucketWidth(measured)
                invalidateIntrinsicContentSize()
            }
            needsDisplay = true
        }

        override func draw(_ dirtyRect: NSRect) {
            guard !currentText.isEmpty else { return }
            let attrs: [NSAttributedString.Key: Any] = [
                .font: font,
                .foregroundColor: NSColor.secondaryLabelColor
            ]
            let attr = NSAttributedString(string: currentText, attributes: attrs)
            let size = attr.size()
            let x: CGFloat
            switch alignment {
            case .right: x = max(0, bounds.width - size.width)
            case .center: x = max(0, (bounds.width - size.width) * 0.5)
            default: x = 0
            }
            let y = max(0, (bounds.height - size.height) * 0.5)
            attr.draw(at: NSPoint(x: x, y: y))
        }

        override func accessibilityLabel() -> String? { currentText }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: LabelView, context: Context) -> CGSize? {
        nsView.intrinsicContentSize
    }

    func makeNSView(context: Context) -> LabelView {
        LabelView(font: font, alignment: alignment, textProvider: textProvider)
    }

    func updateNSView(_ view: LabelView, context: Context) {
        view.font = font
        view.alignment = alignment
        view.textProvider = textProvider
        view.tick(Date())
    }
}
