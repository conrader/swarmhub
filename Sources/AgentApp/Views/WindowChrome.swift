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

    override func mouseDown(with event: NSEvent) {
        guard let window else { return super.mouseDown(with: event) }
        let decision = WindowDragDecision.decide(isFullScreen: window.styleMask.contains(.fullScreen), yFromTop: window.frame.height - event.locationInWindow.y,
                                                 systemZone: window.frame.height - window.contentLayoutRect.maxY,
                                                 clickCount: event.clickCount,
                                                 doubleClickAction: WindowDragDecision.doubleClickSetting())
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
        Button { if compact { store.compactPane = nil } else { store.sidebarHidden = true } } label: { Image(systemName: "sidebar.left").font(.system(size: 12, weight: .medium)).frame(width: 24, height: 24).contentShape(Rectangle()) }
            .buttonStyle(.plain).help("Hide sidebar").accessibilityLabel("Hide sidebar").chromeProbe("hide_sidebar")
    }
}

/// While the sidebar is hidden, "Show sidebar" leads the chat and group headers, clear of the traffic lights.
struct ShowSidebarItem: View {
    @Environment(\.compactWorkspace) private var compact
    @EnvironmentObject private var store: AppStore
    var body: some View {
        if compact ? store.compactPane != .sidebar : store.sidebarHidden {
            HStack(spacing: 0) {
                Color.clear.frame(width: ChromeMetrics.lightsClearance - ChromeMetrics.headerPadding, height: 1)
                Button { if compact { store.compactPane = .sidebar } else { store.sidebarHidden = false } } label: { Image(systemName: "sidebar.left").font(.system(size: 12, weight: .medium)).frame(width: 24, height: 24).contentShape(Rectangle()) }
                    .buttonStyle(.plain).help("Show sidebar").accessibilityLabel("Show sidebar").chromeProbe("show_sidebar")
                ReviewUpdatesButton(compact: true)
            }
        }
    }
}

struct CloseDetailsItem: View {
    @Environment(\.compactWorkspace) private var compact
    @EnvironmentObject private var store: AppStore
    var body: some View {
        Button(InspectorCopy.close, systemImage: "xmark") { if compact { store.compactPane = nil } else { store.showInfo = false } }
            .labelStyle(.iconOnly).buttonStyle(.bordered).controlSize(.small)
            .help(InspectorCopy.close).accessibilityIdentifier("details.close")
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
    @Environment(\.compactWorkspace) private var compact
    @Environment(\.visibleWorkspaceDetails) private var windowVisibility
    @EnvironmentObject private var store: AppStore
    var body: some View {
        let visible = windowVisibility ?? store.showInfo
        Button("Details", systemImage: "sidebar.right") { if compact { store.compactPane = visible ? nil : .details } else { store.showInfo = !visible } }
            .buttonStyle(.bordered).controlSize(.small).fixedSize()
            .help(visible ? "Hide details (⇧⌘I)" : "Show details (⇧⌘I)")
            .accessibilityValue(visible ? "Expanded" : "Collapsed")
            .accessibilityIdentifier("chat.showDetails")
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
    /// The window grew back after squeezing the panel: it should return to the saved width.
    func needsRestore(observed: CGFloat, dragging: Bool) -> Bool {
        !dragging && abs(observed - InspectorWidth.load(from: defaults)) > 1
    }
}

private struct RightColumn<Content: View, Panel: View>: View {
    @EnvironmentObject private var store: AppStore
    /// Refreshed every time the panel opens or is restored, so it is never a stale copy of the saved width.
    @State private var ideal: CGFloat?
    /// Bumping this re-inserts the panel at the saved width (HSplitView only honours the ideal width at insertion).
    @State private var epoch = 0
    @State private var panelWidth: CGFloat = 0
    let isPresented: Bool
    let content: Content
    let panel: Panel
    private var model: InspectorWidthModel { InspectorWidthModel(defaults: store.defaults) }
    private var dragging: Bool { NSEvent.pressedMouseButtons & 1 != 0 }
    var body: some View {
        HSplitView {
            content.layoutPriority(1)
            if isPresented {
                panel.frame(minWidth: ChromeMetrics.infoWidth.min, idealWidth: ideal ?? model.idealOnPresent(),
                            maxWidth: InspectorWidth.range.upperBound)
                    .id(epoch)
                    .background(GeometryReader { proxy in
                        Color.clear.onChange(of: proxy.size.width) { _, width in
                            panelWidth = width
                            var m = model
                            m.observe(width: width, dragging: dragging, windowResizing: NSApp.keyWindow?.inLiveResize ?? false,
                                      squeezedByWindow: width <= ChromeMetrics.infoWidth.min + 0.5)
                        }
                    })
            }
        }.ignoresSafeArea(.container, edges: .top)
            .background(GeometryReader { proxy in
                Color.clear.onChange(of: proxy.size.width) { old, new in
                    guard isPresented, new > old, !dragging, model.needsRestore(observed: panelWidth, dragging: false),
                          panelWidth < model.idealOnPresent() else { return }
                    ideal = model.idealOnPresent(); epoch += 1
                }
            })
            .onAppear { ideal = model.idealOnPresent() }
            .onChange(of: isPresented) { _, now in if now { ideal = model.idealOnPresent() } }
    }
}

extension View {
    /// Keep the conversation mounted while the inspector opens, closes, swaps to a terminal, or changes bots.
    func rightColumn<Panel: View>(isPresented: Bool, expandable: Bool = false, @ViewBuilder panel: () -> Panel) -> some View {
        RightColumn(isPresented: isPresented, content: self, panel: panel())
    }
}
