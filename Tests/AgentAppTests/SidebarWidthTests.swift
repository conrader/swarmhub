import Foundation
import Testing
@testable import AgentApp

@MainActor @Test func sidebarWidthMigratesOnlyValidWorkspaceFrames() {
    let defaults = isolatedDefaults()
    func setFrame(_ name: String, _ width: Double, collapsed: Bool = false) {
        defaults.set(["0, 0, \(width), 760, \(collapsed ? "YES" : "NO"), NO"],
                     forKey: "NSSplitView Subview Frames \(name), SidebarNavigationSplitView")
    }
    setFrame("Settings", 310)
    setFrame("workspace-AppWindow-1", 205)
    setFrame("workspace-AppWindow-2", 290, collapsed: true)
    setFrame("workspace-AppWindow-3", 280)
    setFrame("workspace-AppWindow-4", 308.5)
    SidebarWidth.migrate(in: defaults)
    #expect(PanelWidth.sidebar.preferred(in: defaults) == 308.5)
    setFrame("workspace-AppWindow-1", 310)
    SidebarWidth.migrate(in: defaults)
    #expect(PanelWidth.sidebar.preferred(in: defaults) == 308.5)
}
