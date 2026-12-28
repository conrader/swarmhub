import AppKit
import SwiftUI
import Testing
import Vision
@testable import AgentApp

private let snapshotDirectory = ProcessInfo.processInfo.environment["SWARMHUB_SURFACE_PNG_DIR"] ?? ""

/// Run this same file on each revision with separate SWARMHUB_SURFACE_PNG_DIR directories.
/// Render only the fixture views, never the active app or a desktop capture.
@MainActor @Test(.enabled(if: !snapshotDirectory.isEmpty, "Set SWARMHUB_SURFACE_PNG_DIR to render snapshots"))
func workspaceSurfaceSnapshots() async throws {
    let folder = URL(fileURLWithPath: snapshotDirectory, isDirectory: true)
    try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    for scheme in [ColorScheme.light, .dark] {
        let fixture = ServerFixture { request in
            switch request.url?.path {
            case "/api/library/note-projects": return (200, [["id": 7, "name": "Community garden"]])
            case "/api/projects/7/notes":
                return (200, [["note": 1, "revision": 2, "title": "Spring planting", "snippet": "Start with peas and spinach."]])
            case "/api/projects/7/notes/stats":
                let stats: [String: Any] = [
                    "project_id": 7, "days": 7, "generated_ms": 1750000000000,
                    "active_notes": 1, "archived_notes": 0, "total_notes": 1, "total_revisions": 2,
                    "pending_proposals": 0, "total_chunks": 4, "embedded_chunks": 4, "embedded_notes": 1,
                    "embed_model": "sample", "bge_m3_coverage_pct": 100, "vector_coverage_pct": 100,
                    "dbstat_available": false, "dbstat_total_bytes": 2048, "dbstat_total_mib": 0.002, "dbstat_tables": [],
                    "writes_24h": 1, "reads_24h": 2, "searches_24h": 0,
                    "writes_window": 2, "reads_window": 5, "searches_window": 1,
                    "per_bot": [], "recent_events": [], "recent_writes": [], "recent_reads": [],
                    "top_read_notes": [], "weak_queries": [], "top_hubs": [], "graph": ["nodes": [], "edges": []]
                ]
                return (200, stats)
            default: return (404, [:])
            }
        }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.defaults.set("Sample", forKey: UserIdentity.key)
        let bot = Bot(name: "Garden", description: "Plans the planting calendar.", backend: .herdr)
        bot.manualUnread = true
        store.bots = [bot]
        store.infoTab = .overview

        @discardableResult
        func capture(_ name: String, _ view: some View, _ width: CGFloat, _ height: CGFloat, store: AppStore) async throws -> Data {
            let root = view.environmentObject(store).defaultAppStorage(store.defaults).background(AppColor.chat)
            let data = try #require(await SnapshotRenderer.png(root, size: NSSize(width: width, height: height), scheme: scheme))
            try data.write(to: folder.appending(path: name + (scheme == .dark ? "-dark.png" : "-light.png")), options: .atomic)
            return data
        }

        try await capture("inspector", InfoPanel(bot: bot), 256, 560, store: store)
        try await capture("activity", WorkspaceActivityView(), 440, 420, store: store)
        let helpers = ["Scout", "Writer", "Planner", "Editor"].enumerated().map { index, name in
            HerdrClient.Helper(address: "sample-\(index)", createdMs: 1, name: name,
                               task: "Collect the seed list", state: "live", status: .init(state: "working"))
        }
        let drawer = HerdrHelperAgentsCard(helpers: helpers, tint: .app, openTerminal: { _ in }, openDetails: { _ in })
        try await capture("helpers", drawer.frame(width: 350, height: 220), 350, 220, store: store)
        // Only Settings needs launch work, using the fixture's isolated mock session.
        let settings = ServerFixture { request in
            guard request.url?.path == "/api/bots/fleet-notes" else { return (404, [:]) }
            return (200, ["notes": [["key": "garden", "text": "Label the seedlings.", "author": "person", "updated_ms": 42]]])
        }
        settings.store.settingsDestination = .pane(.fleetNotes)
        let png = try await capture("settings", SettingsView(), SettingsWindowMetrics.minimum.width, SettingsWindowMetrics.minimum.height, store: settings.store)
        let recognition = VNRecognizeTextRequest()
        recognition.recognitionLanguages = ["en-US"]
        try VNImageRequestHandler(data: png).perform([recognition])
        let text = recognition.results?.compactMap { $0.topCandidates(1).first?.string }.joined(separator: " ") ?? ""
        #expect(text.contains("Label the seedlings"))
        #expect(!text.contains("Loading fleet notes"))
        try await capture("notes", ProjectNoteLibrary(server: fixture.server), 620, 460, store: store)
        let stats = ProjectNoteStatsView(server: fixture.server, project: 7) { _, _ in }
        try await capture("stats", stats.padding().background(AppColor.panel), 820, 620, store: store)
        for loading in [false, true] {
            let state = ServerFixture { _ in
                if loading { return (200, MockHTTPProtocol.PendingResponse()) }
                return (200, [])
            }
            let notes = ProjectNoteLibrary(server: state.server)
            try await capture(loading ? "loading" : "empty", notes, 620, 460, store: state.store)
        }
    }
}
