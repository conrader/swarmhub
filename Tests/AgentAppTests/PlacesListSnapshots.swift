import AppKit
import SwiftUI
import Testing
@testable import AgentApp

private let folder = ProcessInfo.processInfo.environment["SWARMHUB_PLACES_PNG_DIR"] ?? ""
private let cpuSeconds = Double(ProcessInfo.processInfo.environment["SWARMHUB_FLEET_CPU_SECONDS"] ?? "") ?? 0

/// Pictures of the whole window with sample chats, for comparing with the design prototype. Never the running app.
@MainActor @Suite(.serialized) struct PlacesListSnapshots {
    static func store(_ count: Int, arranged: Bool = false) -> AppStore {
        let store = AppStore(storeURL: FileManager.default.temporaryDirectory.appending(path: "places-\(UUID().uuidString)/store.json"), autoStart: false,
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = false
        PreviewTeam.fill(store, count: count)
        if arranged {
            var organisation = SidebarOrganisation()
            let garden = organisation.createSection(named: "Garden and home")!
            for bot in store.bots.dropFirst(6).prefix(4) { organisation.moveChat(bot.id, toSection: garden) }
            organisation.pin(store.bots[5].id)
            store.sidebar = organisation
        }
        store.open(store.bots[1], remember: false)
        return store
    }

    @Test(.enabled(if: !folder.isEmpty)) func windows() async throws {
        let directory = URL(fileURLWithPath: folder, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        for (size, name) in [(NSSize(width: 1280, height: 820), "1280"), (NSSize(width: 900, height: 600), "900")] {
            for scheme in [ColorScheme.light, .dark] {
                for (count, arranged) in [(7, false), (40, true)] {
                    let png = try #require(await SnapshotRenderer.contentPNG(store: Self.store(count, arranged: arranged), size: size, scheme: scheme))
                    try png.write(to: directory.appending(path: "list-\(count)-\(name)-\(scheme == .dark ? "dark" : "light").png"))
                }
            }
        }
        // Tall enough to show the whole list: folders under Resting, a pinned chat and the long names.
        let whole = try #require(await SnapshotRenderer.contentPNG(store: Self.store(40, arranged: true), size: NSSize(width: 900, height: 2400), scheme: .light))
        try whole.write(to: directory.appending(path: "list-40-whole-light.png"))
        L10n.renderLocale = "de"
        defer { L10n.renderLocale = nil }
        let german = try #require(await SnapshotRenderer.contentPNG(store: Self.store(40, arranged: true), size: NSSize(width: 900, height: 600), scheme: .light))
        try german.write(to: directory.appending(path: "list-40-900-german.png"))
    }

    /// Processor time of the whole window with 40 bots, in real time. Run it alone, for a minute, on both revisions.
    @Test(.enabled(if: cpuSeconds > 0)) func processorTimeWithFortyBots() async throws {
        let store = Self.store(40)
        AvatarMotionSettings.shared.probeOverride = .byContext
        AvatarActivity.shared.setCanIdleOverride(true)
        defer { AvatarMotionSettings.shared.probeOverride = nil; AvatarActivity.shared.setCanIdleOverride(nil) }
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 820), styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: ContentView().environmentObject(store).defaultAppStorage(store.defaults))
        window.orderBack(nil)
        defer { window.close() }
        try await Task.sleep(for: .seconds(3))
        func used() -> Double {
            var usage = rusage(); getrusage(RUSAGE_SELF, &usage)
            return Double(usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) + Double(usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) / 1e6
        }
        let before = used(), start = ContinuousClock.now
        try await Task.sleep(for: .seconds(cpuSeconds))
        let wall = Double((ContinuousClock.now - start).components.seconds)
        print(String(format: "FleetCPU bots=40 wall=%.0fs cpu=%.2fs share=%.1f%% live=%d", wall, used() - before, (used() - before) / wall * 100, AvatarLiveMark.liveViews))
    }
}
