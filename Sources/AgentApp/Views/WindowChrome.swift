import AppKit
import SwiftUI

/// The main window has no title bar: each pane's header is the window's top edge and drag strip.
enum ChromeMetrics {
    /// The sidebar's top row: the system title zone (28 pt with a hidden title bar).
    static let titleRow: CGFloat = 28
    /// Leading room that keeps controls clear of the traffic lights: measured `lights.max_x` (73 on macOS 26.6.2) + 8.
    static let lightsClearance: CGFloat = 81
    /// The chat and group headers' horizontal padding; the show-sidebar item sits after `lightsClearance - headerPadding`.
    static let headerPadding: CGFloat = 20
    static let minimumWidth: CGFloat = 720
    static func usesCompactPanes(at width: CGFloat) -> Bool { width < 900 }

    /// The chat can share the 980 pt window with both side columns.
    static let chatWidthWithInspector: CGFloat = 350
    /// At the compact preview width, keep both the session tree and the conversation visible.
    static func showsInspectorByDefault(at width: CGFloat) -> Bool { width >= 1000 }

    /// The resizable Details or Members column.
    static let infoWidth: (min: CGFloat, ideal: CGFloat, max: CGFloat) = (256, 256, 380)
}

/// What a mouse-down on a drag strip does. Pure, so the tests can walk every branch.
enum WindowDragDecision: Equatable {
    case system, drag, zoom, miniaturize, nothing

    /// Full screen is left alone. A double-click anywhere on the strip, the system's title zone included (with the title bar
    /// hidden nothing there answers it), follows the user's "double-click a window's title bar" setting; a single click in
    /// the title zone goes to the system, any other click drags the window.
    static func decide(isFullScreen: Bool, yFromTop: CGFloat, systemZone: CGFloat, clickCount: Int, doubleClickAction: String?) -> Self {
        if isFullScreen { return .system }
        if clickCount == 2 { return doubleClick(doubleClickAction) }
        return yFromTop < systemZone ? .system : .drag
    }

    /// `AppleActionOnDoubleClick` as set in System Settings → Desktop & Dock (the global domain), nil when never set.
    static func doubleClickSetting(globalDomain: [String: Any]? = UserDefaults.standard.persistentDomain(forName: UserDefaults.globalDomain)) -> String? {
        globalDomain?["AppleActionOnDoubleClick"] as? String
    }

    /// `AppleActionOnDoubleClick`: unset or Maximize → zoom, Minimize → miniaturize, None → nothing.
    static func doubleClick(_ action: String?) -> Self {
        switch action {
        case "Minimize": .miniaturize
        case "None": .nothing
        default: .zoom
        }
    }
}

/// Moves the window from a pane header; `isMovableByWindowBackground` stays false so text selection and drops still work.
final class WindowDragView: NSView {
    override var mouseDownCanMoveWindow: Bool { true }

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard super.hitTest(point) != nil else { return nil }
        // Never steal clicks that land on a visible sibling NSControl (e.g. bordered header buttons)
        // regardless of AppKit subview ordering inside an NSHostingView.
        if let parent = superview {
            for sibling in parent.subviews where sibling !== self && !sibling.isHidden && sibling.alphaValue > 0.01 {
                guard sibling.frame.contains(point) else { continue }
                if Self.containsControl(sibling, atPointInSuperview: point) {
                    return nil
                }
            }
            // Also defer whenever the click falls inside any visible interactive button probe
            // (custom SwiftUI ButtonStyles such as .appleSecondary/.appleIcon/.plain are not NSControls).
            if let window {
                let inWindow = parent.convert(point, to: nil)
                let topLeft = CGPoint(x: inWindow.x, y: window.frame.height - inWindow.y)
                let frames = ChromeProbes.frames(in: window)
                if UIClickDiagnostics.interactiveButtonProbes.contains(where: { frames[$0]?.contains(topLeft) == true }) {
                    return nil
                }
            }
        }
        return self
    }

    private static func containsControl(_ view: NSView, atPointInSuperview point: NSPoint) -> Bool {
        guard !view.isHidden, view.alphaValue > 0.01, view.frame.contains(point) else { return false }
        if view is NSControl { return true }
        let local = view.convert(point, from: view.superview)
        for child in view.subviews {
            if containsControl(child, atPointInSuperview: local) { return true }
        }
        return false
    }

    override func mouseDown(with event: NSEvent) {
        guard let window else { return super.mouseDown(with: event) }
        let yFromTop = window.frame.height - event.locationInWindow.y
        let systemZone = window.frame.height - window.contentLayoutRect.maxY
        let decision = WindowDragDecision.decide(isFullScreen: window.styleMask.contains(.fullScreen), yFromTop: yFromTop,
                                                 systemZone: systemZone,
                                                 clickCount: event.clickCount,
                                                 doubleClickAction: WindowDragDecision.doubleClickSetting())
        let topLeft = CGPoint(x: event.locationInWindow.x, y: yFromTop)
        let frames = ChromeProbes.frames(in: window)
        let overlappedProbe = UIClickDiagnostics.interactiveButtonProbes
            .sorted()
            .first { frames[$0]?.contains(topLeft) == true }
        if let overlappedProbe {
            UIClickDiagnostics.shared.recordDragStripClick(
                decision: "deferred_to_probe",
                location: event.locationInWindow,
                yFromTop: yFromTop,
                systemZone: systemZone,
                clickCount: event.clickCount,
                overlappedProbe: overlappedProbe
            )
            return
        }
        if event.clickCount == 1 {
            UIClickDiagnostics.shared.recordDragStripClick(
                decision: String(describing: decision),
                location: event.locationInWindow,
                yFromTop: yFromTop,
                systemZone: systemZone,
                clickCount: event.clickCount,
                overlappedProbe: nil
            )
        }
        switch decision {
        case .system: super.mouseDown(with: event)
        case .drag: window.performDrag(with: event)
        case .zoom: window.zoom(nil)
        case .miniaturize: window.miniaturize(nil)
        case .nothing: break
        }
    }
}

struct WindowDragArea: NSViewRepresentable {
    func makeNSView(context: Context) -> WindowDragView { WindowDragView() }
    func updateNSView(_ view: WindowDragView, context: Context) {}
}

/// An invisible view that tells `--ui-smoke` where a piece of chrome sits; it never takes a click.
final class ChromeProbeView: NSView {
    var probeID = "" { didSet { register() } }
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
    override func isAccessibilityElement() -> Bool { false }
    override func viewDidMoveToWindow() { super.viewDidMoveToWindow(); register() }
    private func register() { if window != nil, !probeID.isEmpty { ChromeProbes.register(self, id: probeID) } }
}

struct ChromeProbe: NSViewRepresentable {
    let id: String
    init(_ id: String) { self.id = id }
    func makeNSView(context: Context) -> ChromeProbeView { let view = ChromeProbeView(); view.probeID = id; return view }
    func updateNSView(_ view: ChromeProbeView, context: Context) { if view.probeID != id { view.probeID = id } }
}

extension View {
    /// A pane header as the window's drag strip (ahead of its background colour), reported to the smoke as `probe`.
    func windowDragStrip(probe: String) -> some View { background(ChromeProbe(probe)).background(WindowDragArea()) }
    func chromeProbe(_ id: String) -> some View { background(ChromeProbe(id)) }
}

/// "Hide sidebar" in the sidebar's top row.
struct HideSidebarButton: View {
    @Environment(\.compactWorkspace) private var compact
    @EnvironmentObject private var store: AppStore
    var body: some View {
        Button {
            if compact { store.compactPane = nil } else { store.sidebarHidden = true }
            UIClickDiagnostics.shared.recordChromeAction(action: "hide_sidebar", source: "hide_sidebar_button", compact: compact)
        } label: { Image(systemName: "sidebar.left") }
            .buttonStyle(.appleIcon).help("Hide sidebar").accessibilityLabel("Hide sidebar").chromeProbe("hide_sidebar")
    }
}

/// While the sidebar is hidden, "Show sidebar" leads the chat and group headers, clear of the traffic lights.
struct ShowSidebarItem: View {
    var body: some View {
        StoreAware { relay in
            ShowSidebarItemBody(store: relay.store)
        }
    }
}

private struct ShowSidebarItemBody: View {
    @Environment(\.compactWorkspace) private var compact
    let store: AppStore
    var body: some View {
        if compact ? store.compactPane != .sidebar : store.sidebarHidden {
            HStack(spacing: 0) {
                Color.clear.frame(width: ChromeMetrics.lightsClearance - ChromeMetrics.headerPadding, height: 1)
                HStack(spacing: 6) {
                    Button {
                        if compact { store.compactPane = .sidebar } else { store.sidebarHidden = false }
                        UIClickDiagnostics.shared.recordChromeAction(action: "show_sidebar", source: "show_sidebar_button", compact: compact)
                    } label: { Image(systemName: "sidebar.left") }
                        .buttonStyle(.appleIcon).help("Show sidebar").accessibilityLabel("Show sidebar").chromeProbe("show_sidebar")
                    CollapsedSidebarRecordingPill(recorder: store.meetingRecorder, store: store)
                    ReviewUpdatesButton(compact: true)
                }
            }
        }
    }
}

struct CloseDetailsItem: View {
    var body: some View {
        StoreAware { relay in
            CloseDetailsItemBody(store: relay.store)
        }
    }
}

private struct CloseDetailsItemBody: View {
    @Environment(\.compactWorkspace) private var compact
    let store: AppStore
    var body: some View {
        Button(InspectorCopy.close, systemImage: "xmark") {
            store.closeDetails(source: "close_details_button", fallbackCompact: compact)
        }
            .buttonStyle(.appleIcon)
            .help(InspectorCopy.close)
            .accessibilityIdentifier("details.close")
            .chromeProbe("details_close")
            .chromeProbe("close_details")
    }
}

/// Keep the way back to the inspector visible after its close button is clicked.
private struct WorkspaceDetailsVisibilityKey: EnvironmentKey {
    static let defaultValue: Bool? = nil
}

extension EnvironmentValues {
    @Entry var compactWorkspace = false
    @Entry var compactWorkspaceHeight = false

    var visibleWorkspaceDetails: Bool? {
        get { self[WorkspaceDetailsVisibilityKey.self] }
        set { self[WorkspaceDetailsVisibilityKey.self] = newValue }
    }
}

struct ShowDetailsItem: View {
    var body: some View {
        StoreAware { relay in
            ShowDetailsItemBody(store: relay.store)
        }
    }
}

private struct ShowDetailsItemBody: View {
    @Environment(\.compactWorkspace) private var compact
    @Environment(\.visibleWorkspaceDetails) private var windowVisibility
    let store: AppStore
    var body: some View {
        let visible = windowVisibility ?? store.showInfo
        Button("Details", systemImage: "sidebar.right") {
            store.toggleDetails(
                source: "show_details_button",
                fallbackCompact: compact,
                fallbackVisible: windowVisibility,
                bot: store.workspaceSelection.untrackedSelectedBot
            )
        }
            .buttonStyle(.appleSecondary).fixedSize()
            .help(visible ? "Hide details (⇧⌘I)" : "Show details (⇧⌘I)")
            .accessibilityValue(visible ? "Expanded" : "Collapsed")
            .accessibilityIdentifier("chat.showDetails")
            .chromeProbe("chat_details")
            .chromeProbe("show_details")
    }
}

/// The Details or Members column width: one app-wide setting, never per bot. Each chat kind (bot, group, helper, attention)
/// builds its own split view, which opened at the default width again; the saved width seeds every one of them.
enum InspectorWidth {
    static let key = "inspector.width"
    static let range: ClosedRange<CGFloat> = ChromeMetrics.infoWidth.min...max(ChromeMetrics.infoWidth.max, 680)
    static func clamp(_ width: CGFloat) -> CGFloat { min(max(width, range.lowerBound), range.upperBound) }
    static func load(from defaults: UserDefaults) -> CGFloat {
        guard defaults.object(forKey: key) != nil else { return ChromeMetrics.infoWidth.ideal }
        return clamp(CGFloat(defaults.double(forKey: key)))
    }
    static func save(_ width: CGFloat, to defaults: UserDefaults) {
        guard width.isFinite, width > 0 else { return }
        let clamped = Double(clamp(width))
        if defaults.double(forKey: key) != clamped { defaults.set(clamped, forKey: key) }
    }
}

/// Decides which observed panel widths are the person's choice. Window resizes, the panel being inserted, animations and a panel
/// squeezed to its minimum by a narrow window all change the width without the person choosing it, so none of them are saved.
struct InspectorWidthModel {
    let defaults: UserDefaults
    init(defaults: UserDefaults) { self.defaults = defaults }
    /// Width to open the panel at: always the latest saved one, never a copy read earlier.
    func idealOnPresent() -> CGFloat { InspectorWidth.load(from: defaults) }
    mutating func panelClosed() {}
    mutating func observe(width: CGFloat, dragging: Bool, windowResizing: Bool, squeezedByWindow: Bool = false) {
        guard dragging, !windowResizing, !squeezedByWindow else { return }
        InspectorWidth.save(width, to: defaults)
    }
}

/// Invisible observer inside the inspector column of `RightColumn` that reports live width/collapsed state
/// back to `AppStore` and restores a collapsed inspector when `Details` is explicitly re-opened.
private final class RightColumnSplitGuardView: NSView {
    weak var store: AppStore?
    var idealWidth: CGFloat = ChromeMetrics.infoWidth.ideal
    var lastRestoreGeneration = 0

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard window != nil else { return }
        scheduleEnsureVisible(forceRestore: false)
    }

    override func layout() {
        super.layout()
        updateObservedState()
    }

    func restoreIfNeeded(generation: Int, idealWidth: CGFloat) {
        self.idealWidth = idealWidth
        let force = generation != lastRestoreGeneration
        lastRestoreGeneration = generation
        if force {
            scheduleEnsureVisible(forceRestore: true)
        }
    }

    private func enclosingRightSplit() -> (split: NSSplitView, pane: NSView)? {
        var current: NSView? = self
        while let node = current, let parent = node.superview {
            if let split = parent as? NSSplitView, split.isVertical, split.arrangedSubviews.count >= 2,
               split.arrangedSubviews.last === node {
                return (split, node)
            }
            current = parent
        }
        return nil
    }

    private func updateObservedState() {
        guard let store else { return }
        if let (split, pane) = enclosingRightSplit() {
            let collapsed = split.isSubviewCollapsed(pane) || pane.frame.width <= 1
            store.lastObservedInspectorWidth = pane.frame.width
            store.isInspectorCollapsedInSplit = collapsed
        } else {
            store.lastObservedInspectorWidth = bounds.width
            store.isInspectorCollapsedInSplit = bounds.width <= 1
        }
    }

    private func scheduleEnsureVisible(forceRestore: Bool) {
        DispatchQueue.main.async { [weak self] in
            guard let self, let (split, pane) = self.enclosingRightSplit() else { return }
            let collapsed = split.isSubviewCollapsed(pane) || pane.frame.width <= 1
            if collapsed || forceRestore {
                let totalWidth = split.bounds.width
                let minTotal = ChromeMetrics.chatWidthWithInspector + ChromeMetrics.infoWidth.min
                if totalWidth >= minTotal, (NSEvent.pressedMouseButtons & 1) == 0 {
                    let targetInspector = min(max(self.idealWidth, ChromeMetrics.infoWidth.min), totalWidth - ChromeMetrics.chatWidthWithInspector)
                    let dividerPosition = max(ChromeMetrics.chatWidthWithInspector, totalWidth - targetInspector)
                    split.setPosition(dividerPosition, ofDividerAt: split.arrangedSubviews.count - 2)
                }
            }
            self.updateObservedState()
        }
    }
}

private struct RightColumnSplitGuard: NSViewRepresentable {
    let store: AppStore
    let idealWidth: CGFloat
    let restoreGeneration: Int

    func makeNSView(context: Context) -> RightColumnSplitGuardView {
        let view = RightColumnSplitGuardView()
        view.store = store
        view.idealWidth = idealWidth
        view.lastRestoreGeneration = restoreGeneration
        return view
    }

    func updateNSView(_ view: RightColumnSplitGuardView, context: Context) {
        view.store = store
        view.restoreIfNeeded(generation: restoreGeneration, idealWidth: idealWidth)
    }
}

private struct RightColumn<Content: View, Panel: View>: View {
    @EnvironmentObject private var store: AppStore
    /// Refreshed every time the panel opens, so it is never a stale copy of the saved width.
    @State private var ideal: CGFloat?
    let isPresented: Bool
    let content: Content
    let panel: Panel
    private var model: InspectorWidthModel { InspectorWidthModel(defaults: store.defaults) }
    private var dragging: Bool { NSEvent.pressedMouseButtons & 1 != 0 }
    var body: some View {
        let targetIdeal = ideal ?? model.idealOnPresent()
        HSplitView {
            content.layoutPriority(1)
            if isPresented {
                panel.frame(minWidth: ChromeMetrics.infoWidth.min, idealWidth: targetIdeal,
                            maxWidth: InspectorWidth.range.upperBound)
                    .background(RightColumnSplitGuard(store: store, idealWidth: targetIdeal, restoreGeneration: store.inspectorRestoreGeneration))
                    .background(GeometryReader { proxy in
                        Color.clear
                            .onAppear {
                                store.lastObservedInspectorWidth = proxy.size.width
                                store.isInspectorCollapsedInSplit = proxy.size.width <= 1
                            }
                            .onChange(of: proxy.size.width) { _, width in
                                store.lastObservedInspectorWidth = width
                                store.isInspectorCollapsedInSplit = width <= 1
                                var m = model
                                m.observe(width: width, dragging: dragging, windowResizing: NSApp.keyWindow?.inLiveResize ?? false,
                                          squeezedByWindow: width <= ChromeMetrics.infoWidth.min + 0.5)
                            }
                    })
            }
        }.ignoresSafeArea(.container, edges: .top)
            .onAppear { ideal = model.idealOnPresent() }
            .onChange(of: isPresented) { _, now in
                if now {
                    ideal = model.idealOnPresent()
                } else {
                    store.lastObservedInspectorWidth = 0
                    store.isInspectorCollapsedInSplit = false
                }
            }
    }
}

extension View {
    /// Keep the conversation mounted while the inspector opens, closes, swaps to a terminal, or changes bots.
    func rightColumn<Panel: View>(isPresented: Bool, expandable: Bool = false, @ViewBuilder panel: () -> Panel) -> some View {
        RightColumn(isPresented: isPresented, content: self, panel: panel())
    }
}
