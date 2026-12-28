import AppKit
import SwiftUI
import Testing
@testable import AgentApp

// The Settings window: one compact title row, a sidebar that is always there, and room for every pane (#todo-7052).

@Test @MainActor func settingsWindowSizesFitEveryPaneAndASmallMacBook() {
    let minimum = SettingsWindowMetrics.minimum, standard = SettingsWindowMetrics.standard
    #expect(minimum.width <= standard.width && minimum.height <= standard.height)
    // One header, in the title row beside the traffic lights: not a title bar with a pane header under it.
    #expect(SettingsWindowMetrics.titleBarHeight == ChromeMetrics.titleRow)
    #expect(SettingsWindowMetrics.titleBarHeight < FrameMetrics.headerHeight)
    // The sidebar from General to About without scrolling: rows of 36 pt and group titles of 33 pt, as macOS 26 draws
    // them, under the title row and the search field (6 + 28 + 8 pt), with room to spare.
    let rows = CGFloat(SettingsLayout.Pane.allCases.count) * 36
    let titles = CGFloat(SettingsLayout.groups.filter { $0.title != nil }.count) * 33
    #expect(SettingsWindowMetrics.titleBarHeight + 42 + rows + titles + 40 <= minimum.height)
    // The panes keep the width their smallest renders use.
    #expect(minimum.width - SettingsWindowMetrics.sidebarWidth >= 540)
    // A 13-inch MacBook at 1280 × 800, less the menu bar (25 pt) and a Dock of the default size (70 pt).
    #expect(standard.width <= 1280 && standard.height <= 800 - 25 - 70)
}

@Test @MainActor func aSettingsWindowSavedTooSmallOpensAtTheStandardSize() {
    let standard = SettingsWindowMetrics.standard
    let desktop = CGRect(x: 0, y: 0, width: 1920, height: 1055), laptop = CGRect(x: 0, y: 70, width: 1280, height: 705)
    // The reported window: wide enough, but too low for the sidebar. It grows down from where its top was.
    let saved = CGRect(x: 100, y: 300, width: 900, height: 495)
    #expect(SettingsWindowMetrics.fitted(saved, in: desktop) == CGRect(x: 100, y: 95, width: 900, height: standard.height))
    // On a small screen it moves up as far as it has to.
    #expect(SettingsWindowMetrics.fitted(saved, in: laptop) == CGRect(x: 100, y: 75, width: 900, height: standard.height))
    // The smallest size the window had before.
    #expect(SettingsWindowMetrics.fitted(CGRect(x: 0, y: 200, width: 760, height: 420), in: desktop).size == CGSize(width: 760, height: standard.height))
    // A screen beside the main one, and both sides too small.
    let second = CGRect(x: -1440, y: 0, width: 1440, height: 875)
    let moved = SettingsWindowMetrics.fitted(CGRect(x: -300, y: 400, width: 200, height: 300), in: second)
    #expect(moved.size == standard && second.contains(moved))
}

@Test @MainActor func aSettingsWindowThatFitsIsLeftAlone() {
    let desktop = CGRect(x: 0, y: 0, width: 1920, height: 1055)
    let minimum = SettingsWindowMetrics.minimum
    for frame in [CGRect(origin: CGPoint(x: 40, y: 40), size: minimum), CGRect(x: 300, y: 100, width: 1200, height: 900),
                  // Partly off the screen, where the person put it.
                  CGRect(x: -200, y: -100, width: 900, height: 640)] {
        #expect(SettingsWindowMetrics.fitted(frame, in: desktop) == frame)
    }
    // A screen lower than the minimum gets a window of its own height, and asking again changes nothing.
    let low = CGRect(x: 0, y: 0, width: 1024, height: 560)
    let fitted = SettingsWindowMetrics.fitted(CGRect(x: 100, y: 100, width: 900, height: 495), in: low)
    #expect(fitted == CGRect(x: 100, y: 0, width: 900, height: 560))
    #expect(SettingsWindowMetrics.fitted(fitted, in: low) == fitted)
}

@Test @MainActor func theSettingsWindowHasNoTitleBarOrToolbarOfItsOwn() {
    _ = NSApplication.shared
    func window(_ style: NSWindow.StyleMask) -> NSWindow {
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: SettingsWindowMetrics.standard), styleMask: style, backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        return window
    }
    // As SwiftUI makes a Settings window: a toolbar would be stacked under the title.
    let settings = window([.titled, .closable, .resizable])
    settings.toolbarStyle = .preference
    defer { settings.close() }
    SettingsWindowChrome.apply(to: settings)
    #expect(settings.styleMask.contains(.fullSizeContentView) && settings.titlebarAppearsTransparent)
    #expect(settings.titleVisibility == .hidden && settings.titlebarSeparatorStyle == .none)
    #expect(settings.toolbar == nil && settings.toolbarStyle == .unifiedCompact)
    // The windows of the renders have no title bar and keep their size.
    let render = window([.borderless])
    defer { render.close() }
    render.setContentSize(NSSize(width: 300, height: 200))
    SettingsWindowChrome.apply(to: render)
    #expect(!render.styleMask.contains(.fullSizeContentView) && render.frame.size == NSSize(width: 300, height: 200))
}

@MainActor private func descendants<T: NSView>(_ view: NSView, of type: T.Type) -> [T] {
    view.subviews.flatMap { child in [child as? T].compactMap { $0 } + descendants(child, of: type) }
}

@Test @MainActor func theSettingsSidebarCannotCollapseAndShowsEveryPaneAtTheSmallestSize() async throws {
    let fixture = ServerFixture { _ in (404, [String: Any]()) }
    fixture.store.settingsDestination = .pane(.appearance)
    let size = SettingsWindowMetrics.minimum
    try await withMountedBlock(SettingsView().frame(height: size.height), fixture: fixture, size: size) { host in
        for _ in 0..<3 { host.layoutSubtreeIfNeeded(); try await Task.sleep(for: .milliseconds(80)) }
        // A split view is what brings the toolbar's sidebar button and a divider that collapses the sidebar.
        #expect(descendants(host, of: NSSplitView.self).isEmpty)
        let list = try #require(descendants(host, of: NSTableView.self).first)
        #expect(list.numberOfRows >= SettingsLayout.Pane.allCases.count)
        #expect(list.rect(ofRow: list.numberOfRows - 1).maxY <= list.visibleRect.maxY + 0.5, "About is in sight")
    }
}
