import AppKit
import QuartzCore
import SwiftUI

private struct ChatRowRegistryKey: EnvironmentKey {
    static let defaultValue: ChatRowRegistry? = nil
}

extension EnvironmentValues {
    var chatRowRegistry: ChatRowRegistry? {
        get { self[ChatRowRegistryKey.self] }
        set { self[ChatRowRegistryKey.self] = newValue }
    }
}

/// O(1) AppKit lookup table mapping mounted transcript row IDs to their lightweight anchor NSViews.
/// Eliminates per-row `GeometryReader` + `PreferenceKey` churning during 60-120 Hz scrolling;
/// row frames are converted into clip-view coordinates strictly on demand.
@MainActor final class ChatRowRegistry {
    private var rows: [UUID: ChatRowAnchorNSView] = [:]
    private(set) weak var archiveFocusView: ChatRowAnchorNSView?
    var onRowLayout: ((UUID) -> Void)?
    var isActivelyScrolling = false

    func register(_ view: ChatRowAnchorNSView, for id: UUID) {
        rows[id] = view
    }

    func unregister(_ view: ChatRowAnchorNSView, for id: UUID) {
        if rows[id] === view {
            rows.removeValue(forKey: id)
        }
    }

    func registerArchiveFocus(_ view: ChatRowAnchorNSView) {
        archiveFocusView = view
    }

    func unregisterArchiveFocus(_ view: ChatRowAnchorNSView) {
        if archiveFocusView === view {
            archiveFocusView = nil
        }
    }

    func contains(_ id: UUID) -> Bool {
        rows[id] != nil
    }

    func view(for id: UUID) -> ChatRowAnchorNSView? {
        rows[id]
    }

    func isLaidOut(_ id: UUID) -> Bool {
        guard let view = rows[id], view.window != nil, view.superview != nil else { return false }
        return !view.bounds.isEmpty
    }

    /// Returns the row's rect in SwiftUI viewport coordinates (origin at top-left of `clipView`, +Y downward).
    func frame(for id: UUID, in clipView: NSClipView) -> CGRect? {
        guard let view = rows[id], view.window != nil, view.superview != nil, !view.bounds.isEmpty else { return nil }
        return Self.viewportRect(of: view, in: clipView)
    }

    func archiveFocusFrame(in clipView: NSClipView) -> CGRect? {
        guard let view = archiveFocusView, view.window != nil, view.superview != nil, !view.bounds.isEmpty else { return nil }
        return Self.viewportRect(of: view, in: clipView)
    }

    /// Binary-searches `order[range]` for the first mounted row intersecting `[0, viewportHeight]`.
    func firstVisibleRowID(in order: [UUID], range: Range<Int>, clipView: NSClipView, viewportHeight: CGFloat) -> UUID? {
        guard !range.isEmpty, viewportHeight > 0 else { return nil }
        var lo = range.lowerBound
        var hi = range.upperBound - 1

        // Shrink toward the first visible row in O(log N) when rows have laid-out frames.
        while lo < hi {
            let mid = lo + (hi - lo) / 2
            guard let midFrame = frame(for: order[mid], in: clipView) else {
                // Fall back to linear scan across the remaining slice if unmeasured gaps exist.
                for idx in range {
                    let id = order[idx]
                    if let f = frame(for: id, in: clipView), f.maxY > 0 && f.minY < viewportHeight {
                        return id
                    }
                }
                return nil
            }
            if midFrame.maxY <= 0 {
                lo = mid + 1
            } else {
                hi = mid
            }
        }
        if lo < range.upperBound {
            let id = order[lo]
            if let f = frame(for: id, in: clipView), f.maxY > 0 && f.minY < viewportHeight {
                return id
            }
        }
        return nil
    }

    /// Finds the mounted row at `windowPoint` on-demand (used only on ⌘/⇧-click or right-click).
    func rowID(atWindowPoint windowPoint: NSPoint, order: [UUID], range: Range<Int>) -> UUID? {
        guard !range.isEmpty else { return nil }
        var lo = range.lowerBound
        var hi = range.upperBound - 1
        while lo <= hi {
            let mid = lo + (hi - lo) / 2
            guard let view = rows[order[mid]], view.window != nil, view.superview != nil, !view.bounds.isEmpty else {
                // Fallback linear scan on mounted views if any mid element isn't laid out.
                for idx in range {
                    let id = order[idx]
                    if let v = rows[id], v.window != nil, v.superview != nil, !v.bounds.isEmpty {
                        let pt = v.convert(windowPoint, from: nil)
                        if v.bounds.contains(pt) { return id }
                    }
                }
                return nil
            }
            let pt = view.convert(windowPoint, from: nil)
            if view.bounds.contains(pt) {
                return order[mid]
            }
            // In flipped SwiftUI coordinates (`isFlipped == true`), y increases downward.
            if view.isFlipped ? (pt.y < view.bounds.minY) : (pt.y > view.bounds.maxY) {
                hi = mid - 1
            } else {
                lo = mid + 1
            }
        }
        return nil
    }

    /// Scans all registered rows (used when `MessageSelection` operates standalone without `ChatViewport`).
    func rowID(atWindowPoint windowPoint: NSPoint, among candidateIDs: [ChatMessage]) -> UUID? {
        for message in candidateIDs {
            guard let view = rows[message.id], view.window != nil, view.superview != nil, !view.bounds.isEmpty else { continue }
            let pt = view.convert(windowPoint, from: nil)
            if view.bounds.contains(pt) {
                return message.id
            }
        }
        return nil
    }

    func notifyLayout(_ id: UUID) {
        onRowLayout?(id)
    }

    static func viewportRect(of view: NSView, in clipView: NSClipView) -> CGRect {
        let rect = view.convert(view.bounds, to: clipView)
        let visible = clipView.bounds
        let minY = clipView.isFlipped ? (rect.minY - visible.minY) : (visible.maxY - rect.maxY)
        let maxY = clipView.isFlipped ? (rect.maxY - visible.minY) : (visible.maxY - rect.minY)
        return CGRect(x: rect.minX, y: minY, width: rect.width, height: maxY - minY)
    }
}

final class ChatRowAnchorNSView: NSView {
    weak var registry: ChatRowRegistry?
    var rowID: UUID?
    var isArchiveFocus = false

    override var isFlipped: Bool { true }
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func setFrameOrigin(_ newOrigin: NSPoint) {
        let changed = frame.origin != newOrigin
        super.setFrameOrigin(newOrigin)
        if changed, let rowID, !bounds.isEmpty {
            registry?.notifyLayout(rowID)
        }
    }

    override func setFrameSize(_ newSize: NSSize) {
        let changed = frame.size != newSize
        super.setFrameSize(newSize)
        if changed, let rowID, !newSize.height.isZero {
            registry?.notifyLayout(rowID)
        }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window != nil, let rowID, !bounds.isEmpty {
            registry?.notifyLayout(rowID)
        }
    }
}

struct ChatRowAnchorView: NSViewRepresentable {
    let id: UUID?
    let isArchiveFocus: Bool
    let registry: ChatRowRegistry?

    init(id: UUID, registry: ChatRowRegistry?) {
        self.id = id
        self.isArchiveFocus = false
        self.registry = registry
    }

    init(archiveFocus: Bool, registry: ChatRowRegistry?) {
        self.id = nil
        self.isArchiveFocus = archiveFocus
        self.registry = registry
    }

    func makeNSView(context: Context) -> ChatRowAnchorNSView {
        let view = ChatRowAnchorNSView()
        bind(view)
        return view
    }

    func updateNSView(_ view: ChatRowAnchorNSView, context: Context) {
        bind(view)
    }

    static func dismantleNSView(_ view: ChatRowAnchorNSView, coordinator: ()) {
        if let oldID = view.rowID {
            view.registry?.unregister(view, for: oldID)
        }
        if view.isArchiveFocus {
            view.registry?.unregisterArchiveFocus(view)
        }
        view.rowID = nil
        view.isArchiveFocus = false
        view.registry = nil
    }

    private func bind(_ view: ChatRowAnchorNSView) {
        if view.registry !== registry || view.rowID != id || view.isArchiveFocus != isArchiveFocus {
            if let oldID = view.rowID {
                view.registry?.unregister(view, for: oldID)
            }
            if view.isArchiveFocus {
                view.registry?.unregisterArchiveFocus(view)
            }
        }
        view.registry = registry
        view.rowID = id
        view.isArchiveFocus = isArchiveFocus
        if let id {
            registry?.register(view, for: id)
        }
        if isArchiveFocus {
            registry?.registerArchiveFocus(view)
        }
    }
}

/// Attached to the transcript content `VStack` inside `ScrollView`.
/// Observes `NSScrollView` clip-view bounds & document-view frame changes directly in O(1),
/// avoiding per-row SwiftUI `GeometryReader` + `PreferenceKey` updates during fast scroll.
final class ChatScrollObserverNSView: NSView {
    weak var viewport: ChatViewport?
    var follow: () -> Bool = { true }

    private weak var observedScrollView: NSScrollView?
    private weak var observedClipView: NSClipView?
    private weak var observedDocView: NSView?
    nonisolated(unsafe) private var tokens: [NSObjectProtocol] = []
    nonisolated(unsafe) private var anchorFrameTokens: [NSObjectProtocol] = []
    private weak var observedAnchorView: NSView?

    override var isFlipped: Bool { true }
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    deinit {
        let center = NotificationCenter.default
        for token in tokens { center.removeObserver(token) }
        for token in anchorFrameTokens { center.removeObserver(token) }
    }

    func tearDown() {
        clearAnchorRowObservation()
        let center = NotificationCenter.default
        for token in tokens { center.removeObserver(token) }
        tokens.removeAll(keepingCapacity: false)
    }

    func observeAnchorRow(_ view: NSView?) {
        guard view !== observedAnchorView else { return }
        clearAnchorRowObservation()
        guard let view else { return }
        observedAnchorView = view
        let center = NotificationCenter.default
        var cursor: NSView? = view
        var hops = 0
        while let current = cursor, hops < 6,
              current !== observedClipView, current !== observedDocView, current !== observedScrollView {
            current.postsFrameChangedNotifications = true
            anchorFrameTokens.append(center.addObserver(forName: NSView.frameDidChangeNotification, object: current, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.viewport?.scrollGeometryChanged(source: .layout)
                }
            })
            cursor = current.superview
            hops += 1
        }
    }

    func clearAnchorRowObservation() {
        observedAnchorView = nil
        let center = NotificationCenter.default
        for token in anchorFrameTokens { center.removeObserver(token) }
        anchorFrameTokens.removeAll(keepingCapacity: true)
    }

    override func viewWillDraw() {
        super.viewWillDraw()
        viewport?.compensateAnchorBeforeDraw()
    }

    override func viewDidMoveToSuperview() {
        super.viewDidMoveToSuperview()
        syncObservation()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        syncObservation()
    }

    override func layout() {
        super.layout()
        syncObservation()
        viewport?.scrollGeometryChanged(source: .layout)
    }

    func syncObservation() {
        let scroll = enclosingScrollView
        let clip = scroll?.contentView
        let doc = scroll?.documentView
        guard scroll !== observedScrollView || clip !== observedClipView || doc !== observedDocView else {
            if let scroll {
                viewport?.attachScrollObserver(self, scrollView: scroll)
            }
            return
        }

        let center = NotificationCenter.default
        for token in tokens { center.removeObserver(token) }
        tokens.removeAll(keepingCapacity: true)

        observedScrollView = scroll
        observedClipView = clip
        observedDocView = doc
        postsFrameChangedNotifications = true

        guard let scroll, let clip else { return }
        // Layer-backing the scroll hierarchy prevents AppKit from redrawing offscreen subviews across bounds scrolls.
        scroll.wantsLayer = true
        clip.wantsLayer = true
        doc?.wantsLayer = true
        viewport?.attachScrollObserver(self, scrollView: scroll)

        clip.postsBoundsChangedNotifications = true
        clip.postsFrameChangedNotifications = true
        doc?.postsFrameChangedNotifications = true

        tokens.append(center.addObserver(forName: NSView.boundsDidChangeNotification, object: clip, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.viewport?.scrollGeometryChanged(source: .bounds)
            }
        })
        tokens.append(center.addObserver(forName: NSView.frameDidChangeNotification, object: clip, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.viewport?.scrollGeometryChanged(source: .layout)
            }
        })
        if let doc {
            tokens.append(center.addObserver(forName: NSView.frameDidChangeNotification, object: doc, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.viewport?.scrollGeometryChanged(source: .layout)
                }
            })
        }
        tokens.append(center.addObserver(forName: NSView.frameDidChangeNotification, object: self, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.viewport?.scrollGeometryChanged(source: .layout)
            }
        })
        tokens.append(center.addObserver(forName: NSScrollView.willStartLiveScrollNotification, object: scroll, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.viewport?.liveScrollBegan()
            }
        })
        tokens.append(center.addObserver(forName: NSScrollView.didEndLiveScrollNotification, object: scroll, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.viewport?.liveScrollEnded()
            }
        })
    }
}

struct ChatScrollObserverView: NSViewRepresentable {
    let viewport: ChatViewport
    let follow: () -> Bool

    func makeNSView(context: Context) -> ChatScrollObserverNSView {
        let view = ChatScrollObserverNSView()
        view.viewport = viewport
        view.follow = follow
        return view
    }

    func updateNSView(_ view: ChatScrollObserverNSView, context: Context) {
        view.viewport = viewport
        view.follow = follow
        view.syncObservation()
    }

    static func dismantleNSView(_ view: ChatScrollObserverNSView, coordinator: ()) {
        view.tearDown()
        view.viewport = nil
    }
}
