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
    /// Start with navigation and chat at every width. An explicit inspector preference takes precedence.
    static func showsInspectorByDefault(at width: CGFloat) -> Bool { false }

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
        Button {
            store.toggleDetails(
                source: "show_details_button",
                fallbackCompact: compact,
                fallbackVisible: windowVisibility,
                bot: store.workspaceSelection.untrackedSelectedBot
            )
        } label: { Image(systemName: "sidebar.right") }
            .buttonStyle(.appleIcon(active: visible)).fixedSize()
            .help(L10n.tr("Show or Hide Details") + " (" + AppCommand.toggleInfo.shortcutText + ")")
            .accessibilityLabel(L10n.tr("Details"))
            .accessibilityValue(visible ? "Expanded" : "Collapsed")
            .accessibilityIdentifier("chat.showDetails")
            .chromeProbe("chat_details")
            .chromeProbe("show_details")
    }
}

/// Reports native inspector collapse state for the Details command.
private final class RightColumnSplitGuardView: PanelWidthProbe {
    weak var store: AppStore?
    var restoreGeneration = 0

    override func paneDidLayout(width: CGFloat, collapsed: Bool) {
        store?.lastObservedInspectorWidth = width
        store?.isInspectorCollapsedInSplit = collapsed
    }
}

private struct RightColumnSplitGuard: NSViewRepresentable {
    let store: AppStore
    let restoreGeneration: Int

    func makeNSView(context: Context) -> RightColumnSplitGuardView {
        let view = RightColumnSplitGuardView(panel: .inspector, defaults: store.defaults,
                                             adjacentMinimum: ChromeMetrics.chatWidthWithInspector)
        view.store = store
        view.restoreGeneration = restoreGeneration
        return view
    }

    func updateNSView(_ view: RightColumnSplitGuardView, context: Context) {
        if view.restoreGeneration != restoreGeneration {
            view.restoreGeneration = restoreGeneration
            view.restoreCollapsedPane()
        }
    }
}

private struct RightColumn<Content: View, Panel: View>: View {
    @EnvironmentObject private var store: AppStore
    let isPresented: Bool
    let content: Content
    let panel: Panel

    var body: some View {
        HSplitView {
            content.layoutPriority(1)
            if isPresented {
                panel.frame(minWidth: PanelWidth.inspector.range.lowerBound,
                            idealWidth: PanelWidth.inspector.preferred(in: store.defaults),
                            maxWidth: PanelWidth.inspector.range.upperBound)
                    .background(RightColumnSplitGuard(store: store, restoreGeneration: store.inspectorRestoreGeneration))
            }
        }.ignoresSafeArea(.container, edges: .top)
            .onChange(of: isPresented) { _, visible in
                if !visible {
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
