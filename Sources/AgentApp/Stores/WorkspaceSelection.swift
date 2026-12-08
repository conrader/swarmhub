import Combine
import SwiftUI

/// Fine-grained observable workspace selection state so switching bots or inspector tabs
/// updates only the views that read selection, without broadcasting `AppStore.objectWillChange`
/// across the entire sidebar and pooled conversation hosts.
@Observable @MainActor final class WorkspaceSelection {
    var selectedBot: Bot?
    var selectedGroup: GroupChat?
    var openHerdrHelper: HerdrHelperSelection?
    var showOnlyAttention = false
    var inspectorTerminal: TerminalBrowserRequest?
    var infoTab: AgentInfoTab = .overview
    var inspectorTodosScope: InspectorTodosScope = .currentBot

    func isDirectBotSelected(_ botID: UUID) -> Bool {
        !showOnlyAttention && selectedGroup == nil && selectedBot?.id == botID && openHerdrHelper?.botID != botID
    }

    func isGroupSelected(_ groupID: UUID) -> Bool {
        !showOnlyAttention && selectedGroup?.id == groupID
    }
}

/// Gates `AppStore`, `ChatScrollModel`, and optional `Bot` change broadcasts for a hosted view.
/// Hidden pooled views suppress all SwiftUI invalidations while away and catch up in one pass when revealed.
@MainActor final class StoreRelay: ObservableObject, Equatable {
    struct RevealOutcome: Equatable {
        let synced: Bool
        let historyChangedWhileHidden: Bool
    }

    unowned let store: AppStore
    weak var bot: Bot?
    private(set) var isActive: Bool
    private var dirtyStore = false
    private var dirtyBot = false
    private var dirtyScroll = false
    private var lastSyncedHistoryRevision: Int?
    private var cancellables: Set<AnyCancellable> = []

    init(store: AppStore, bot: Bot? = nil, active: Bool = true) {
        self.store = store
        self.bot = bot
        self.isActive = active
        self.lastSyncedHistoryRevision = bot?.historyRevision

        store.objectWillChange
            .sink { [weak self] _ in
                guard let self else { return }
                if self.isActive {
                    self.objectWillChange.send()
                } else {
                    self.dirtyStore = true
                }
            }
            .store(in: &cancellables)

        store.chatScroll.objectWillChange
            .sink { [weak self] _ in
                guard let self else { return }
                if self.isActive {
                    self.objectWillChange.send()
                } else {
                    self.dirtyScroll = true
                }
            }
            .store(in: &cancellables)

        if let bot {
            bot.objectWillChange
                .sink { [weak self] _ in
                    guard let self else { return }
                    if self.isActive {
                        self.objectWillChange.send()
                    } else {
                        self.dirtyBot = true
                    }
                }
                .store(in: &cancellables)
        }
    }

    nonisolated static func == (lhs: StoreRelay, rhs: StoreRelay) -> Bool { lhs === rhs }

    /// Marks the relay active or hidden; returns whether a catch-up broadcast occurred and whether the bot's
    /// message history changed while hidden.
    @discardableResult
    func setActive(_ active: Bool) -> RevealOutcome {
        if active == isActive {
            return RevealOutcome(synced: false, historyChangedWhileHidden: false)
        }
        isActive = active
        guard active else {
            lastSyncedHistoryRevision = bot?.historyRevision
            return RevealOutcome(synced: false, historyChangedWhileHidden: false)
        }
        let currentRevision = bot?.historyRevision
        let historyChanged = currentRevision != lastSyncedHistoryRevision
        let needsSync = dirtyStore || dirtyBot || dirtyScroll || historyChanged
        dirtyStore = false
        dirtyBot = false
        dirtyScroll = false
        lastSyncedHistoryRevision = currentRevision
        if needsSync {
            objectWillChange.send()
        }
        return RevealOutcome(synced: needsSync, historyChangedWhileHidden: historyChanged)
    }

    func tearDown() {
        cancellables.removeAll()
    }
}

/// Isolated pause signal for live header/inspector avatars in pooled hosts so hiding a slot
/// unsubscribes its avatars from `BotAvatarClock` without re-evaluating the surrounding view tree.
@MainActor final class AvatarPauseSignal: ObservableObject {
    @Published var isPaused: Bool

    init(isPaused: Bool = false) {
        self.isPaused = isPaused
    }
}

/// Fine-grained observable active-state and inspector-tab holder for one pooled `NSHostingView` slot.
@Observable @MainActor final class PooledHostActiveBox {
    var isActive: Bool
    var infoTab: AgentInfoTab

    init(isActive: Bool = true, infoTab: AgentInfoTab = .overview) {
        self.isActive = isActive
        self.infoTab = infoTab
    }
}

extension EnvironmentValues {
    @Entry var storeRelay: StoreRelay? = nil
    @Entry var botAvatarPauseSignal: AvatarPauseSignal? = nil
    @Entry var pooledHostActive: Bool = true
}

/// Reads `AppStore` via an active `StoreRelay` when inside a warm pool (so hidden hosts never
/// subscribe to `AppStore.objectWillChange`), falling back to `@EnvironmentObject var store: AppStore`
/// in standalone tests and previews.
struct StoreAware<Content: View>: View {
    @Environment(\.storeRelay) private var envRelay
    private let content: (StoreRelay) -> Content

    init(@ViewBuilder content: @escaping (StoreRelay) -> Content) {
        self.content = content
    }

    var body: some View {
        if let envRelay {
            ObservedStoreRelayView(relay: envRelay, content: content)
        } else {
            StandaloneStoreRelayView(content: content)
        }
    }
}

/// Same as `StoreAware`, also observing `bot` directly only when outside a pool dedicated to `bot`.
struct BotStoreAware<Content: View>: View {
    @Environment(\.storeRelay) private var envRelay
    let bot: Bot
    private let content: (StoreRelay) -> Content

    init(bot: Bot, @ViewBuilder content: @escaping (StoreRelay) -> Content) {
        self.bot = bot
        self.content = content
    }

    var body: some View {
        if let envRelay {
            if envRelay.bot === bot {
                ObservedStoreRelayView(relay: envRelay, content: content)
            } else {
                ObservedBotAndRelayView(bot: bot, relay: envRelay, content: content)
            }
        } else {
            StandaloneBotAndRelayView(bot: bot, content: content)
        }
    }
}

private struct ObservedStoreRelayView<Content: View>: View {
    @ObservedObject var relay: StoreRelay
    let content: (StoreRelay) -> Content
    var body: some View { content(relay) }
}

private struct ObservedBotAndRelayView<Content: View>: View {
    @ObservedObject var bot: Bot
    @ObservedObject var relay: StoreRelay
    let content: (StoreRelay) -> Content
    var body: some View { content(relay) }
}

private struct StandaloneStoreRelayView<Content: View>: View {
    @EnvironmentObject private var store: AppStore
    let content: (StoreRelay) -> Content
    var body: some View { ObservedStoreRelayView(relay: store.sharedRelay, content: content) }
}

private struct StandaloneBotAndRelayView<Content: View>: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var bot: Bot
    let content: (StoreRelay) -> Content
    var body: some View { ObservedStoreRelayView(relay: store.sharedRelay, content: content) }
}
