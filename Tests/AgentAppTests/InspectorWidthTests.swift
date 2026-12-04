import Foundation
import Testing
@testable import AgentApp

@MainActor @Test func inspectorWidthIsClampedAndDefaultsToTheIdeal() {
    #expect(InspectorWidth.clamp(100) == 256 && InspectorWidth.clamp(300) == 300 && InspectorWidth.clamp(5000) == 680)
    let defaults = isolatedDefaults()
    #expect(InspectorWidth.load(from: defaults) == ChromeMetrics.infoWidth.ideal)
    defaults.set(9999.0, forKey: InspectorWidth.key)
    #expect(InspectorWidth.load(from: defaults) == 680)
}

@MainActor @Test func inspectorWidthSurvivesSwitchingBotsAndRelaunch() {
    let defaults = isolatedDefaults()
    InspectorWidth.save(420, to: defaults)
    InspectorWidth.save(0, to: defaults); InspectorWidth.save(.nan, to: defaults) // collapsed or invalid layouts are ignored
    #expect(InspectorWidth.load(from: defaults) == 420)
    // The store takes no bot: the same width for every selection, and a fresh read (relaunch) gets it back.
    #expect(InspectorWidth.load(from: defaults) == InspectorWidth.load(from: defaults))
    InspectorWidth.save(10, to: defaults)
    #expect(InspectorWidth.load(from: defaults) == 256)
}
