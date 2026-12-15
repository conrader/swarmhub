import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized) @MainActor struct AdaptiveTabBarTests {
    // Representative measured single-line widths (12pt semibold + 16pt horizontal padding)
    private static let allTabs = AgentInfoTab.allCases
    private static let sampleWidths: [CGFloat] = [
        68, // Overview
        50, // Todos
        74, // Approvals
        50, // Model
        46, // Team
        44, // Skills
        50, // Media
        66, // Routines
        62, // Desktop
    ]
    private static let moreWidth: CGFloat = 60

    @Test func hidingInspectorDiscardsOnlyUnrenderedTabChanges() {
        let slot = PooledHostActiveBox(infoTab: .overview)
        slot.infoTab = .todos
        slot.isActive = false
        #expect(slot.infoTab == .overview)

        slot.infoTab = .todos
        slot.isActive = true
        #expect(slot.infoTabForRendering() == .todos)
        slot.isActive = false
        #expect(slot.infoTab == .todos)
    }

    @Test func plannerPacksProgressivelyAcrossInspectorWidths() {
        // Available bar width inside InfoPanel ≈ inspectorWidth - 54pt (10 leading + 6 gap + 28 close + 10 trailing)
        let plan256 = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: 256 - 54
        )
        #expect(plan256.visibleTabs == [.overview, .todos])
        #expect(plan256.overflowTabs == [.approvals, .model, .team, .skills, .media, .routines, .desktop])

        let plan320 = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: 320 - 54
        )
        #expect(plan320.visibleTabs == [.overview, .todos, .approvals])
        #expect(plan320.overflowTabs == [.model, .team, .skills, .media, .routines, .desktop])

        let plan390 = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: 390 - 54
        )
        #expect(plan390.visibleTabs == [.overview, .todos, .approvals, .model])
        #expect(plan390.overflowTabs == [.team, .skills, .media, .routines, .desktop])

        let plan460 = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: 460 - 54
        )
        #expect(plan460.visibleTabs.count >= 5)
        #expect(plan460.visibleTabs.count < Self.allTabs.count)
        #expect(plan460.visibleTabs + plan460.overflowTabs == Self.allTabs)

        // The nine tabs need 530pt plus 54pt of inspector chrome.
        let belowFit = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: 583 - 54
        )
        #expect(belowFit.overflowTabs.contains(.desktop))
        for wide in [CGFloat(584), CGFloat(680)] {
            let plan = AdaptiveTabBarPlanner.plan(
                tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: wide - 54
            )
            #expect(plan.visibleTabs == Self.allTabs, "all tabs should fit inline at \(wide)pt")
            #expect(plan.overflowTabs.isEmpty, "overflow should be hidden at \(wide)pt")
        }
    }

    @Test func plannerFallsBackToSingleDropdownAtUltraNarrowWidth() {
        let narrow = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs, tabWidths: Self.sampleWidths, moreWidth: Self.moreWidth, availableWidth: 160
        )
        #expect(narrow.visibleTabs.isEmpty)
        #expect(narrow.overflowTabs == Self.allTabs)
    }

    @Test func plannerAccountsForWiderSelectedOverflowLabel() {
        // At availableWidth = 266pt, More (60pt) leaves 196pt which fits Overview (68) + 2 + Todos (50) + 2 + Approvals (74) = 196pt.
        // If Desktop (wider overflow button, 84pt) is selected in overflow, budget shrinks to 172pt -> 2 inline tabs cleanly.
        let plan = AdaptiveTabBarPlanner.plan(
            tabs: Self.allTabs,
            tabWidths: Self.sampleWidths,
            moreLabelWidth: 60,
            selectedOverflowWidth: 84,
            selection: .desktop,
            availableWidth: 266
        )
        #expect(plan.visibleTabs == [.overview, .todos])
        #expect(plan.overflowTabs.contains(.desktop))
    }

    @Test func plannerFitsGroupTabsInlineAtMinimumInspectorWidth() {
        let groupPlan = AdaptiveTabBarPlanner.plan(
            tabs: GroupInfoTab.allCases,
            tabWidths: [72, 50],
            moreWidth: 60,
            availableWidth: 256 - 54
        )
        #expect(groupPlan.visibleTabs == [.members, .todos])
        #expect(groupPlan.overflowTabs.isEmpty)
    }

    @Test func renderedInfoTabBarAdaptsFrom256To600AndHidesMoreWhenAllFit() async throws {
        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let previous = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(previous ?? false, forAttribute: enhanced) }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let tabs = AgentInfoTab.allCases

        func visibleTabIDs(at width: CGFloat, selection: AgentInfoTab) async throws -> (tabs: [AgentInfoTab], hasMore: Bool, moreHelp: String?) {
            let root = InfoTabBar(tabs: tabs, selection: selection) { _ in }
                .frame(width: width, height: 40)
                .environmentObject(store)
            let host = NSHostingView(rootView: root)
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: 40), styleMask: [.borderless], backing: .buffered, defer: true)
            window.isReleasedWhenClosed = false
            window.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: width, height: 40)
            defer { window.contentView = nil; window.close() }
            for _ in 0..<3 { host.layoutSubtreeIfNeeded(); try await Task.sleep(for: .milliseconds(50)) }

            var foundTabs: [AgentInfoTab] = []
            var moreElement: AnyObject?
            var visited = Set<ObjectIdentifier>()
            func walk(_ node: AnyObject) {
                guard visited.insert(ObjectIdentifier(node)).inserted else { return }
                let id = node.accessibilityIdentifier?() ?? ""
                for tab in tabs where id == "inspector.tab.\(tab.title.lowercased())" {
                    if !foundTabs.contains(tab) { foundTabs.append(tab) }
                }
                if id == "inspector.tabs.more" {
                    moreElement = node
                }
                for child in node.accessibilityChildren?() ?? [] { walk(child as AnyObject) }
                if let view = node as? NSView {
                    for sub in view.subviews { walk(sub) }
                }
            }
            walk(host)
            return (foundTabs, moreElement != nil, moreElement?.accessibilityHelp?())
        }

        let narrow = try await visibleTabIDs(at: 120, selection: .desktop)
        #expect(narrow.tabs.isEmpty)
        #expect(narrow.hasMore)
        #expect(narrow.moreHelp?.contains("Desktop") == true)

        let at256 = try await visibleTabIDs(at: 218, selection: .overview)
        #expect(at256.tabs.count >= 2 && at256.tabs.count <= 3)
        #expect(at256.hasMore)
        #expect(at256.moreHelp?.contains("Desktop") == true, "dynamic overflow tooltip should list Desktop")

        let at320 = try await visibleTabIDs(at: 282, selection: .desktop)
        #expect(at320.tabs.count >= 2 && at320.tabs.count <= 4)
        #expect(at320.hasMore)
        #expect(at320.moreHelp?.contains("Desktop") == true, "selected-in-overflow tooltip should list Desktop")

        let at600 = try await visibleTabIDs(at: 600, selection: .desktop)
        #expect(at600.tabs == tabs, "all 9 tabs should appear inline at 600pt")
        #expect(!at600.hasMore, "More button must be hidden when all tabs fit inline")
    }

    @Test func groupVoiceMemoDeliversTranscriptAndFallbackAttachment() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("group-voice-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Ada", backend: .herdr)
        let group = GroupChat(name: "Release Crew", memberIDs: [bot.id])
        store.bots = [bot]
        store.groups = [group]

        // 1. Transcript delivery into group draft without auto-sending
        let sessionDir = dir.appendingPathComponent("s1", isDirectory: true)
        try FileManager.default.createDirectory(at: sessionDir, withIntermediateDirectories: true)
        let dummyAudio = sessionDir.appendingPathComponent("audio-001.m4a")
        try Data("audio".utf8).write(to: dummyAudio)
        let resultWithTranscript = QuickVoiceMemoResult(
            transcript: "Ship the phase 1-3 cleanup.",
            audioURL: dummyAudio,
            audioURLs: [dummyAudio],
            durationSeconds: 3.0,
            sessionDirectory: sessionDir,
            targetBotID: group.id
        )
        store.drafts.set("@Ada", for: group.id)
        let ok1 = await store.deliverVoiceMemo(resultWithTranscript, to: group, recorder: nil)
        #expect(ok1)
        #expect(store.drafts.text(for: group.id) == "@Ada Ship the phase 1-3 cleanup.")
        #expect(store.composerFocus == group.id)
        #expect(group.messages.isEmpty)

        // 2. Fallback audio attachment when transcript is nil
        let sessionDir2 = dir.appendingPathComponent("s2", isDirectory: true)
        try FileManager.default.createDirectory(at: sessionDir2, withIntermediateDirectories: true)
        let fallbackAudio = sessionDir2.appendingPathComponent("audio-001.m4a")
        try Data(repeating: 0x11, count: 64).write(to: fallbackAudio)
        let resultNoTranscript = QuickVoiceMemoResult(
            transcript: nil,
            audioURL: fallbackAudio,
            audioURLs: [fallbackAudio],
            durationSeconds: 2.0,
            sessionDirectory: sessionDir2,
            targetBotID: group.id
        )
        let ok2 = await store.deliverVoiceMemo(resultNoTranscript, to: group, recorder: nil)
        #expect(ok2)
        #expect(store.attachmentIntake(for: group.id).items.count == 1)
        #expect(store.composerFocus == group.id)
    }
}
