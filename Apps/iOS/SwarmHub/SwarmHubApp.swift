import SwiftUI

enum RootTab: Hashable {
    case bots, todos, approvals, settings
}

@main
struct SwarmHubApp: App {
    @State private var store = MobileStore()
    var body: some Scene {
        WindowGroup {
            RootView().environment(store)
                .onOpenURL { url in
                    // The Camera app hands over the Mac's pairing code as a link.
                    if let pairing = Pairing(url.absoluteString) { store.pendingPairing = pairing }
                }
        }
    }
}

struct RootView: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.scenePhase) private var phase
    @State private var selectedTab: RootTab = .bots

    var body: some View {
        let connection = store.connectionID
        Group {
            if store.connected {
                TabView(selection: $selectedTab) {
                    Tab("Bots", systemImage: "bubble.left.and.bubble.right", value: RootTab.bots) {
                        BotListView(connection: connection)
                    }
                    Tab("Todos", systemImage: "checklist", value: RootTab.todos) {
                        FleetTodosView(
                            connection: connection,
                            isActive: phase == .active && selectedTab == .todos,
                            openBot: { botID in
                                store.pendingBotNavigation = botID
                                selectedTab = .bots
                            }
                        )
                    }
                    .badge(store.fleetTodos.badgeCount)
                    Tab("Approvals", systemImage: "checkmark.shield", value: RootTab.approvals) {
                        ApprovalsView(connection: connection, isActive: phase == .active && selectedTab == .approvals)
                    }
                    .badge(store.approvals.count)
                    Tab("Settings", systemImage: "gearshape", value: RootTab.settings) {
                        SettingsView()
                    }
                }
                .task(id: phase == .active ? store.outstandingReceipts : [:]) {
                    if phase == .active { await store.trackReceipts(in: connection) }
                }
                .id(connection)
            } else {
                SetupView()
            }
        }
        .onChange(of: phase, initial: true) { _, next in
            PhoneAvatarActivity.shared.update(sceneActive: next == .active)
            if next != .active {
                store.flushAllHeldBursts()
                store.flushJournal()
            }
        }
        .onChange(of: selectedTab, initial: true) { _, next in
            PhoneAvatarActivity.shared.update(botsTabSelected: next == .bots)
        }
        .alert("Switch to a different server?", isPresented: Binding(get: { store.connected && store.pendingPairing != nil }, set: { if !$0 { store.pendingPairing = nil } })) {
            Button("Connect") {
                if let pairing = store.pendingPairing {
                    store.pendingPairing = nil
                    Task { _ = await store.connect(address: pairing.address.absoluteString, token: pairing.token) }
                }
            }
            Button("Cancel", role: .cancel) { store.pendingPairing = nil }
        } message: {
            Text("This replaces the server this iPhone is connected to with \(store.pendingPairing?.address.host ?? "the one in the code").")
        }
        .task(id: FleetSSEKey(active: phase == .active && store.connected, connection: connection)) {
            guard phase == .active, store.connected else { return }
            await store.runFleetSSE(in: connection)
        }
        .task(id: RefreshLoopKey(active: phase == .active && store.connected, chatOpen: store.isChatOpen, fleetSSEConnected: store.isFleetSSEConnected)) {
            guard phase == .active, store.connected else { return }
            if store.isFleetSSEConnected {
                // Fleet SSE pushes directory, entries, approvals, and cards in real time;
                // demote HTTP refresh to a 45s safety-net reconciliation.
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(45))
                    guard !Task.isCancelled else { break }
                    await store.refresh(in: store.connectionID, lightweight: store.isChatOpen)
                }
                return
            }
            if store.isChatOpen {
                // While a ChatView is pushed, pause the heavy 10s fleet + /helpers fan-out so
                // chat fetches never compete for connections; do only a light periodic sync.
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(30))
                    guard !Task.isCancelled else { break }
                    await store.refresh(in: store.connectionID, lightweight: true)
                }
                return
            }
            // While the app is open on list/tabs without live SSE, poll normally.
            while !Task.isCancelled {
                await store.refresh(in: store.connectionID)
                // Sooner after a failed refresh, so a short drop is over before the banner would show.
                try? await Task.sleep(for: .seconds(store.health.failuresInARow > 0 ? 5 : 10))
            }
        }
    }

    private struct FleetSSEKey: Equatable {
        let active: Bool
        let connection: UUID
    }

    private struct RefreshLoopKey: Equatable {
        let active: Bool
        let chatOpen: Bool
        let fleetSSEConnected: Bool
    }
}
