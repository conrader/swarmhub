import AppKit
import SwiftUI

@MainActor enum SidebarWidth {
    static func migrate(in defaults: UserDefaults) {
        let migrationKey = "sidebarPreviewWidthMigrated"
        if defaults.object(forKey: PanelWidth.sidebar.key) == nil {
            let legacyFrames = defaults.dictionaryRepresentation()
            for key in legacyFrames.keys.sorted()
                where key.hasPrefix("NSSplitView Subview Frames ")
                    && key.hasSuffix(", SidebarNavigationSplitView") && !key.contains("Settings") {
                guard let frame = (legacyFrames[key] as? [String])?.first else { continue }
                let fields = frame.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }
                guard fields.count > 4, fields[4] == "NO", let width = Double(fields[2]),
                      PanelWidth.sidebar.range.contains(CGFloat(width)),
                      width != 280 || defaults.bool(forKey: migrationKey) else { continue }
                defaults.set(width, forKey: PanelWidth.sidebar.key)
                break
            }
        }
        defaults.set(true, forKey: migrationKey)
    }

    /// `--ui-smoke`: the live sidebar width and limits in the workspace window.
    static func live(in window: NSWindow?, errors: inout [String]) -> [String: Any] {
        guard let content = window?.contentView, let split = firstSidebarSplit(in: content), let sidebar = split.arrangedSubviews.first else {
            errors.append("sidebar width: no split view"); return ["found": false]
        }
        let item = (split.delegate as? NSSplitViewController)?.splitViewItems.first
        let width = sidebar.frame.width, collapsed = split.isSubviewCollapsed(sidebar)
        let range = PanelWidth.sidebar.range
        let within = collapsed || range.contains(width)
        if !within { errors.append("sidebar width \(width) outside \(range)") }
        return ["found": true, "width": Double(width), "collapsed": collapsed, "within_range": within,
                "min_thickness": item.map { Double($0.minimumThickness) as Any } ?? NSNull(), "max_thickness": item.map { Double($0.maximumThickness) as Any } ?? NSNull()]
    }

    private static func firstSidebarSplit(in view: NSView) -> NSSplitView? {
        if let split = view as? NSSplitView, split.isVertical, split.arrangedSubviews.count >= 2 { return split }
        for child in view.subviews { if let found = firstSidebarSplit(in: child) { return found } }
        return nil
    }
}


struct SidebarWidthClamp: NSViewRepresentable {
    let defaults: UserDefaults
    let adjacentMinimum: CGFloat

    func makeNSView(context: Context) -> PanelWidthProbe {
        PanelWidthProbe(panel: .sidebar, defaults: defaults, adjacentMinimum: adjacentMinimum)
    }

    func updateNSView(_ view: PanelWidthProbe, context: Context) {
        view.adjacentMinimum = adjacentMinimum
    }
}
