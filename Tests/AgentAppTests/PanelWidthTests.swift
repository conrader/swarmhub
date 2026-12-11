import Foundation
import Testing
@testable import AgentApp

@MainActor @Test func panelWidthsDefaultAndRestoreIndependently() throws {
    let defaults = IsolatedDefaults()
    #expect(PanelWidth.sidebar.preferred(in: defaults) == SidebarMetrics.width.ideal)
    #expect(PanelWidth.inspector.preferred(in: defaults) == ChromeMetrics.infoWidth.ideal)

    PanelWidth.sidebar.saveDrag(width: 301, available: 600, in: defaults)
    PanelWidth.inspector.saveDrag(width: 420, available: 600, in: defaults)
    let reopened = try #require(UserDefaults(suiteName: defaults.domainName))
    #expect(PanelWidth.sidebar.restoredWidth(in: reopened, available: 800) == 301)
    #expect(PanelWidth.inspector.restoredWidth(in: reopened, available: 800) == 420)
}

@MainActor @Test(arguments: PanelWidth.allCases)
func panelWidthsClampMalformedPreferences(panel: PanelWidth) {
    let defaults = isolatedDefaults()
    for value in [Double.nan, .infinity, -.infinity] {
        defaults.set(value, forKey: panel.key)
        #expect(panel.preferred(in: defaults) == panel.ideal)
    }
    defaults.set(-10.0, forKey: panel.key)
    #expect(panel.preferred(in: defaults) == panel.range.lowerBound)
    defaults.set(10_000.0, forKey: panel.key)
    #expect(panel.preferred(in: defaults) == panel.range.upperBound)
}

@MainActor @Test(arguments: PanelWidth.allCases)
func panelWidthsSurviveCollapseAndWindowConstraints(panel: PanelWidth) {
    let defaults = isolatedDefaults()
    let preferred = panel.range.upperBound - 10
    let narrow = panel.range.lowerBound + 20
    panel.saveDrag(width: preferred, available: 800, in: defaults)

    #expect(panel.restoredWidth(in: defaults, available: -351) == nil)
    #expect(panel.restoredWidth(in: defaults, available: .nan) == nil)
    #expect(panel.restoredWidth(in: defaults, available: narrow) == narrow)
    panel.saveDrag(width: 0, available: 800, in: defaults)
    panel.saveDrag(width: .nan, available: 800, in: defaults)
    panel.saveDrag(width: narrow, available: narrow, in: defaults)
    #expect(panel.restoredWidth(in: defaults, available: 800) == preferred)

    // A real drag to the minimum still counts when the window has room.
    panel.saveDrag(width: panel.range.lowerBound, available: 800, in: defaults)
    #expect(panel.preferred(in: defaults) == panel.range.lowerBound)
}

@MainActor @Test func panelWidthReservesChatAndDividerSpace() {
    let inspector = PanelWidth.inspector
    let available = inspector.availableWidth(total: 650, divider: 1, adjacentMinimum: ChromeMetrics.chatWidthWithInspector)
    let defaults = isolatedDefaults()
    defaults.set(600, forKey: inspector.key)
    #expect(inspector.restoredWidth(in: defaults, available: available) == 299)
    #expect(inspector.preferred(in: defaults) == 600)
}
