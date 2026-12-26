import SwiftUI

enum RootTab: Hashable {
    case bots, todos, board, approvals, settings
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
    @State private var needsForegroundRefresh = true
    @State private var wasInBackground = false

    var body: some View {
        let connection = store.connectionID
        Group {
            if store.connected {
                TabView(selection: $selectedTab) {
                    Tab(L10n.tr("Bots"), systemImage: "bubble.left.and.bubble.right", value: RootTab.bots) {
                        BotListView(connection: connection)
                    }
                    Tab(L10n.tr("Todos"), systemImage: "checklist", value: RootTab.todos) {
                        FleetTodosView(
                            connection: connection,
                            isActive: phase == .active && selectedTab == .todos,
                            openBot: { botID in
                                store.pendingBotNavigation = botID
                                selectedTab = .bots
                            }
                        )
                    }
                    .badge(store.fleetTodos.openBadgeCount)
                    Tab(L10n.tr("Message board"), systemImage: "tray.full", value: RootTab.board) {
                        FleetMessageBoardView(
                            connection: connection,
                            isActive: phase == .active && selectedTab == .board
                        )
                    }
                    Tab(L10n.tr("Approvals"), systemImage: "checkmark.shield", value: RootTab.approvals) {
                        ApprovalsView(connection: connection, isActive: phase == .active && selectedTab == .approvals)
                    }
                    .badge(store.pendingApprovalsBadgeCount)
                    Tab(L10n.tr("Settings"), systemImage: "gearshape", value: RootTab.settings) {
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
            if next == .background {
                wasInBackground = true
                store.handleAppDidBackgroundVoice()
            }
            if next == .active, wasInBackground {
                wasInBackground = false
                store.cameToFront()
            }
            if next != .active {
                needsForegroundRefresh = true
                store.flushAllHeldBursts()
                store.flushJournal()
            }
        }
        .onChange(of: connection) { _, _ in
            needsForegroundRefresh = true
        }
        .onChange(of: selectedTab, initial: true) { _, next in
            PhoneAvatarActivity.shared.update(botsTabSelected: next == .bots)
        }
        .alert(L10n.tr("Switch to a different server?"), isPresented: Binding(get: { store.connected && store.pendingPairing != nil }, set: { if !$0 { store.pendingPairing = nil } })) {
            Button(L10n.tr("Connect")) {
                if let pairing = store.pendingPairing {
                    store.pendingPairing = nil
                    Task { _ = await store.connect(address: pairing.address.absoluteString, token: pairing.token) }
                }
            }
            Button(L10n.tr("Cancel"), role: .cancel) { store.pendingPairing = nil }
        } message: {
            Text(L10n.tr("This replaces the server this iPhone is connected to with %@.", store.pendingPairing?.address.host ?? L10n.tr("the one in the code")))
        }
        .task(id: FleetSSEKey(active: phase == .active && store.connected, connection: connection)) {
            guard phase == .active, store.connected else { return }
            await store.runFleetSSE(in: connection)
        }
        .task(id: RefreshLoopKey(active: phase == .active && store.connected, connection: connection, chatOpen: store.isChatOpen)) {
            guard phase == .active, store.connected else {
                needsForegroundRefresh = true
                return
            }
            let chatOpen = store.isChatOpen
            var lastFullRefresh = ContinuousClock.now
            if needsForegroundRefresh || !chatOpen {
                if needsForegroundRefresh {
                    await store.resetConnections()
                }
                // Keep `isFleetSSEConnected` out of `.task(id:)` so SSE connecting never cancels
                // an in-flight initial/foreground or post-ChatView refresh and drops straight into a long sleep.
                await store.refresh(in: connection, lightweight: chatOpen)
                if !chatOpen {
                    await store.refreshChannelDrafts(in: connection)
                }
                guard !Task.isCancelled else { return }
                needsForegroundRefresh = false
                if !chatOpen && store.health.failuresInARow == 0 { lastFullRefresh = ContinuousClock.now }
            }
            while !Task.isCancelled {
                let startedWithSSE = store.isFleetSSEConnected
                let elapsed = lastFullRefresh.duration(to: ContinuousClock.now)
                let elapsedSeconds = Double(elapsed.components.seconds) + Double(elapsed.components.attoseconds) / 1e18
                let step = MobileStore.nextPeriodicRefresh(
                    isFleetSSEConnected: startedWithSSE,
                    isChatOpen: chatOpen,
                    failuresInARow: store.health.failuresInARow,
                    secondsSinceFullRefresh: elapsedSeconds
                )
                let deadline = ContinuousClock.now.advanced(by: .seconds(step.intervalSeconds))
                var sseDropped = false
                while !Task.isCancelled && ContinuousClock.now < deadline {
                    if startedWithSSE && !store.isFleetSSEConnected {
                        sseDropped = true
                        break
                    }
                    let remaining = ContinuousClock.now.duration(to: deadline)
                    let sleepStep = startedWithSSE ? min(remaining, .seconds(1)) : remaining
                    if sleepStep > .zero {
                        try? await Task.sleep(for: sleepStep)
                    }
                }
                guard !Task.isCancelled else { break }
                if sseDropped {
                    let isOpen = store.isChatOpen
                    await store.refresh(in: connection, lightweight: isOpen)
                    if !isOpen && store.health.failuresInARow == 0 { lastFullRefresh = ContinuousClock.now }
                } else {
                    switch step.kind {
                    case .presenceAndHelpers:
                        await store.refreshPresenceAndHelpers(in: connection)
                    case .lightweight:
                        await store.refresh(in: connection, lightweight: true)
                    case .full:
                        let isOpen = store.isChatOpen
                        await store.refresh(in: connection, lightweight: isOpen)
                        if !isOpen {
                            await store.refreshChannelDrafts(in: connection)
                        }
                        if !isOpen && store.health.failuresInARow == 0 { lastFullRefresh = ContinuousClock.now }
                    }
                }
            }
        }
    }

    private struct FleetSSEKey: Equatable {
        let active: Bool
        let connection: UUID
    }

    private struct RefreshLoopKey: Equatable {
        let active: Bool
        let connection: UUID
        let chatOpen: Bool
    }
}
