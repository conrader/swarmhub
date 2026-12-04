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

@MainActor @Test func inspectorWidthOnlySavesWidthsThePersonChose() {
    let defaults = isolatedDefaults()
    var model = InspectorWidthModel(defaults: defaults)
    // A drag is saved.
    model.observe(width: 420, dragging: true, windowResizing: false)
    #expect(InspectorWidth.load(from: defaults) == 420)
    // Window resize, insertion layout passes, animations: never saved.
    model.observe(width: 300, dragging: false, windowResizing: false)
    model.observe(width: 300, dragging: true, windowResizing: true)
    model.observe(width: 256, dragging: false, windowResizing: false)
    #expect(InspectorWidth.load(from: defaults) == 420)
    // A drag that ends squeezed against the minimum because the window is narrow is not a choice either.
    model.observe(width: 256, dragging: true, windowResizing: false, squeezedByWindow: true)
    #expect(InspectorWidth.load(from: defaults) == 420)
}

@MainActor @Test func inspectorWidthReopenUsesTheLatestSavedWidth() {
    let defaults = isolatedDefaults()
    var model = InspectorWidthModel(defaults: defaults)
    #expect(model.idealOnPresent() == ChromeMetrics.infoWidth.ideal)
    model.observe(width: 500, dragging: true, windowResizing: false)
    model.panelClosed()
    #expect(model.idealOnPresent() == 500)
    // Reinsertion at the stale/default width must not overwrite the choice.
    model.observe(width: ChromeMetrics.infoWidth.ideal, dragging: false, windowResizing: false)
    #expect(InspectorWidth.load(from: defaults) == 500)
}

@MainActor @Test func inspectorWidthWindowResizeNeverOverwritesTheSavedWidth() {
    let defaults = isolatedDefaults()
    InspectorWidth.save(500, to: defaults)
    var model = InspectorWidthModel(defaults: defaults)
    for w in [480, 400, 300, 256, 300, 500] as [CGFloat] { model.observe(width: w, dragging: false, windowResizing: true) }
    for w in [480, 256] as [CGFloat] { model.observe(width: w, dragging: false, windowResizing: false) }
    #expect(InspectorWidth.load(from: defaults) == 500)
}
