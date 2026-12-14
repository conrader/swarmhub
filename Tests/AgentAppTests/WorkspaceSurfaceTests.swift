import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor @Suite(.serialized) struct WorkspaceSurfaceTests {
    @Test func compactHelpersKeepActionsAndPersistDisclosure() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let helper = HerdrClient.Helper(address: "sample", createdMs: 1, name: "Scout", state: "live")
        var terminal = false
        var details = false
        let card = HerdrHelperAgentsCard(helpers: [helper], tint: .app,
                                         openTerminal: { _ in terminal = true }, openDetails: { _ in details = true })
        try await withAccessibleBlock(card, fixture: fixture, size: .init(width: 320, height: 180)) { host in
            try await press("Open terminal for Scout", in: host)
            try await press("Details for Scout", in: host)
            #expect(terminal && details)
            try await press("chat.helperAgents.toggle", in: host)
            #expect(fixture.store.defaults.bool(forKey: "chat.helperAgents.collapsed"))
            #expect(element("Details for Scout", in: host) == nil)
            try await press("chat.helperAgents.toggle", in: host)
            #expect(element("Details for Scout", in: host) != nil)
        }
    }

    @Test func emptyNotesKeepSearchAvailableAtMinimumWidth() async throws {
        let fixture = ServerFixture { request in
            switch request.url?.path {
            case "/api/library/note-projects": return (200, [["id": 7, "name": "Sample"]])
            case "/api/projects/7/notes": return (200, [])
            default: return (404, [:])
            }
        }
        let size = CGSize(width: 620, height: 460)
        let notes = ProjectNoteLibrary(server: fixture.server).frame(width: size.width, height: size.height)
        try await withAccessibleBlock(notes, fixture: fixture, size: size) { host in
            try await waitUntil { fixture.paths.contains("/api/projects/7/notes") }
            let text = try await mountedText(host)
            #expect(text.contains("No matching notes"))
            #expect(element("Search approved notes", in: host) != nil)
            #expect(element("Done", in: host) != nil)
        }
    }

    @Test func coverageWarningSitsAboveScrollingActivity() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        let view = WorkspaceActivityView(attentionOnly: true)
            .environment(\.workspaceCoverage, .unavailable)
            .frame(width: 760, height: 360)
        try await withAccessibleBlock(view, fixture: fixture, size: .init(width: 760, height: 360)) { host in
            host.layoutSubtreeIfNeeded()
            let scroll = try #require(element("workspace.activity.scroll", in: host))
            let warning = try #require(element("workspace.coverage.warning", in: host))
            #expect(element("workspace.coverage.warning", in: scroll) == nil)
            let frame = try #require(warning.accessibilityFrame?())
            let viewport = try #require(scroll.accessibilityFrame?())
            #expect(!frame.isEmpty && frame.minY >= viewport.maxY)
        }
    }

    @Test func narrowStatusWrapsInsteadOfClipping() {
        _ = NSApplication.shared
        let status = WorkspaceStatus(title: "No active helpers on connected workspaces.", symbol: "person.2",
                                     detail: "When a helper starts working, its task and status appear here.")
        func height(_ width: CGFloat) -> CGFloat {
            NSHostingView(rootView: status.frame(width: width).fixedSize(horizontal: false, vertical: true)).fittingSize.height
        }
        #expect(height(228) > height(560))
    }
}
