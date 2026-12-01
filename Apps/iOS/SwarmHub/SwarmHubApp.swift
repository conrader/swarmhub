import SwiftUI

@main
struct SwarmHubApp: App {
    @StateObject private var store = MobileStore()
    var body: some Scene {
        WindowGroup {
            RootView().environmentObject(store)
        }
    }
}

struct RootView: View {
    @EnvironmentObject private var store: MobileStore
    @Environment(\.scenePhase) private var phase

    var body: some View {
        Group {
            if store.connected {
                TabView {
                    Tab("Bots", systemImage: "bubble.left.and.bubble.right") { BotListView() }
                    Tab("Approvals", systemImage: "checkmark.shield") { ApprovalsView() }
                        .badge(store.approvals.count)
                    Tab("Settings", systemImage: "gearshape") { SettingsView() }
                }
            } else {
                SetupView()
            }
        }
        .task(id: phase) {
            guard phase == .active, store.connected else { return }
            // While the app is open, the list, missions and approvals stay current.
            while !Task.isCancelled {
                await store.refresh()
                try? await Task.sleep(for: .seconds(15))
            }
        }
    }
}
