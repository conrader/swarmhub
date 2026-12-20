import AppKit

enum PanelWidth: CaseIterable {
    case sidebar, inspector

    var key: String {
        switch self {
        case .sidebar: "sidebar.width"
        case .inspector: "inspector.width"
        }
    }

    var ideal: CGFloat {
        switch self {
        case .sidebar: SidebarMetrics.width.ideal
        case .inspector: ChromeMetrics.infoWidth.ideal
        }
    }

    var range: ClosedRange<CGFloat> {
        switch self {
        case .sidebar: SidebarMetrics.width.min...SidebarMetrics.width.max
        case .inspector: ChromeMetrics.infoWidth.min...680
        }
    }

    func preferred(in defaults: UserDefaults) -> CGFloat {
        guard let value = defaults.object(forKey: key) as? NSNumber else { return ideal }
        let width = CGFloat(value.doubleValue)
        guard width.isFinite else { return ideal }
        return min(max(width, range.lowerBound), range.upperBound)
    }

    func availableWidth(total: CGFloat, divider: CGFloat, adjacentMinimum: CGFloat) -> CGFloat {
        total - divider - adjacentMinimum
    }

    func restoredWidth(in defaults: UserDefaults, available: CGFloat) -> CGFloat? {
        guard available.isFinite, available >= range.lowerBound else { return nil }
        return min(preferred(in: defaults), available)
    }

    func saveDrag(width: CGFloat, available: CGFloat, in defaults: UserDefaults) {
        guard width.isFinite, available.isFinite, width >= range.lowerBound - 0.5,
              available >= range.lowerBound, width <= available + 0.5 else { return }
        // Keep the wider preference if this drag stopped at the window's temporary limit.
        guard available >= range.upperBound || width < available - 0.5 || preferred(in: defaults) <= available else { return }
        defaults.set(Double(min(max(width, range.lowerBound), range.upperBound)), forKey: key)
    }
}

/// Bridges the native dividers SwiftUI creates for NavigationSplitView and HSplitView.
@MainActor class PanelWidthProbe: NSView {
    let panel: PanelWidth
    let defaults: UserDefaults
    var adjacentMinimum: CGFloat {
        didSet { if adjacentMinimum != oldValue { scheduleLayout() } }
    }
    private weak var observedSplit: NSSplitView?
    private weak var observedWindow: NSWindow?
    private var mouseMonitor: Any?
    private var dragStart: (width: CGFloat, total: CGFloat)?
    /// Set when a divider drag ends, so a resize delivered after mouse-up is still saved.
    private var commitDrag: (width: CGFloat, total: CGFloat)?
    private var lastAvailable: CGFloat?
    private var layoutScheduled = false
    private var reopen = false

    init(panel: PanelWidth, defaults: UserDefaults, adjacentMinimum: CGFloat) {
        self.panel = panel
        self.defaults = defaults
        self.adjacentMinimum = adjacentMinimum
        super.init(frame: .zero)
    }

    required init?(coder: NSCoder) { nil }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if let mouseMonitor {
            NSEvent.removeMonitor(mouseMonitor)
            self.mouseMonitor = nil
        }
        observe(nil)
        if let observedWindow {
            NotificationCenter.default.removeObserver(self, name: NSWindow.didEndLiveResizeNotification, object: observedWindow)
        }
        observedWindow = window
        guard let window else { return }
        NotificationCenter.default.addObserver(self, selector: #selector(windowFinishedResizing(_:)),
                                              name: NSWindow.didEndLiveResizeNotification, object: window)
        mouseMonitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .leftMouseUp]) { [weak self] event in
            self?.mouseEvent(event)
            return event
        }
        scheduleLayout()
    }

    override func layout() {
        super.layout()
        scheduleLayout()
    }

    func restoreCollapsedPane() {
        reopen = true
        scheduleLayout()
    }

    func paneDidLayout(width: CGFloat, collapsed: Bool) {}

    func enclosingSplit() -> (NSSplitView, NSView)? {
        var current: NSView? = self
        while let node = current, let parent = node.superview {
            if let split = parent as? NSSplitView, split.isVertical, split.arrangedSubviews.count >= 2,
               (panel == .sidebar ? split.arrangedSubviews.first : split.arrangedSubviews.last) === node {
                return (split, node)
            }
            current = parent
        }
        return nil
    }

    private func observe(_ split: NSSplitView?) {
        guard observedSplit !== split else { return }
        if let observedSplit {
            NotificationCenter.default.removeObserver(self, name: NSSplitView.didResizeSubviewsNotification, object: observedSplit)
        }
        observedSplit = split
        lastAvailable = nil
        dragStart = nil
        commitDrag = nil
        if let split {
            NotificationCenter.default.addObserver(self, selector: #selector(splitResized(_:)),
                                                  name: NSSplitView.didResizeSubviewsNotification, object: split)
        }
    }

    private func mouseEvent(_ event: NSEvent) {
        if event.type == .leftMouseUp {
            if let dragStart, window?.inLiveResize == false, let (split, pane) = enclosingSplit(),
               !split.isSubviewCollapsed(pane), split.bounds.width == dragStart.total {
                var committedWidth = dragStart.width
                if abs(pane.frame.width - dragStart.width) > 0.5 {
                    panel.saveDrag(width: pane.frame.width, available: available(in: split), in: defaults)
                    committedWidth = pane.frame.width
                }
                commitDrag = (committedWidth, dragStart.total)
            }
            dragStart = nil
            scheduleLayout()
            return
        }
        commitDrag = nil
        dragStart = nil
        guard event.type == .leftMouseDown, event.window === window,
              let (split, pane) = enclosingSplit(), !split.isSubviewCollapsed(pane) else { return }
        let point = split.convert(event.locationInWindow, from: nil)
        let edge = panel == .sidebar ? pane.frame.maxX : pane.frame.minX - split.dividerThickness
        // AppKit enlarges the divider's hit area beyond its painted line.
        guard split.bounds.contains(point), (edge - 3...edge + split.dividerThickness + 3).contains(point.x) else { return }
        dragStart = (pane.frame.width, split.bounds.width)
    }

    private func available(in split: NSSplitView) -> CGFloat {
        panel.availableWidth(total: split.bounds.width, divider: split.dividerThickness, adjacentMinimum: adjacentMinimum)
    }

    @objc private func splitResized(_ notification: Notification) {
        if let dragStart, let (split, pane) = enclosingSplit(),
           NSEvent.pressedMouseButtons & 1 != 0, window?.inLiveResize == false,
           split.bounds.width == dragStart.total, !split.isSubviewCollapsed(pane),
           abs(pane.frame.width - dragStart.width) > 0.5 {
            panel.saveDrag(width: pane.frame.width, available: available(in: split), in: defaults)
            self.dragStart?.width = pane.frame.width
        } else if let commitDrag, window?.inLiveResize == false,
                  let (split, pane) = enclosingSplit(), !split.isSubviewCollapsed(pane),
                  split.bounds.width == commitDrag.total,
                  abs(pane.frame.width - commitDrag.width) > 0.5 {
            panel.saveDrag(width: pane.frame.width, available: available(in: split), in: defaults)
            self.commitDrag = nil
        }
        scheduleLayout()
    }

    @objc private func windowFinishedResizing(_ notification: Notification) { scheduleLayout() }

    private func scheduleLayout() {
        guard !layoutScheduled else { return }
        layoutScheduled = true
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.layoutScheduled = false
            self.applyLayout()
        }
    }

    private func applyLayout() {
        commitDrag = nil
        guard window != nil, let (split, pane) = enclosingSplit() else { return }
        observe(split)
        if panel == .sidebar, let item = (split.delegate as? NSSplitViewController)?.splitViewItems.first {
            let limits = panel.range
            if item.minimumThickness != limits.lowerBound { item.minimumThickness = limits.lowerBound }
            if item.maximumThickness != limits.upperBound { item.maximumThickness = limits.upperBound }
        }
        let available = available(in: split)
        let collapsed = split.isSubviewCollapsed(pane) || pane.frame.width <= 1
        if !collapsed || reopen || (panel == .inspector && lastAvailable == nil) {
            if (available != lastAvailable || reopen), NSEvent.pressedMouseButtons & 1 == 0,
               let target = panel.restoredWidth(in: defaults, available: available) {
                lastAvailable = available
                reopen = false
                if abs(pane.frame.width - target) > 0.5 {
                    let divider = panel == .sidebar ? 0 : split.arrangedSubviews.count - 2
                    let position = panel == .sidebar ? target : split.bounds.width - split.dividerThickness - target
                    split.setPosition(position, ofDividerAt: divider)
                }
            }
        } else if panel == .sidebar {
            lastAvailable = nil
        }
        paneDidLayout(width: pane.frame.width, collapsed: split.isSubviewCollapsed(pane) || pane.frame.width <= 1)
    }
}
