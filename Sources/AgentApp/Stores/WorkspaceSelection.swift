import Combine
import SwiftUI

/// A place of the main window other than a chat: it takes the chat's room, beside the chat list, and choosing a chat
/// leaves it. What is only looked at for a moment, or must be finished or cancelled, stays a sheet.
enum WorkspacePlace: String, CaseIterable, Identifiable {
    case todos, messageBoard, integrations, activity
    var id: String { rawValue }
}

/// Fine-grained observable workspace selection state so switching bots or inspector tabs
/// updates only the views that read selection, without broadcasting `AppStore.objectWillChange`
/// across the entire sidebar and pooled conversation hosts.
@Observable @MainActor final class WorkspaceSelection {
    @Observable @MainActor final class SelectionFlag {
        var isSelected: Bool
        init(_ isSelected: Bool = false) { self.isSelected = isSelected }
    }

    var selectedBot: Bot? {
        didSet {
            untrackedSelectedBot = selectedBot
            refreshSelectionFlags()
        }
    }
    var selectedGroup: GroupChat? {
        didSet {
            untrackedSelectedGroup = selectedGroup
            refreshSelectionFlags()
        }
    }
    var openHerdrHelper: HerdrHelperSelection? {
        didSet {
            untrackedOpenHerdrHelper = openHerdrHelper
            refreshSelectionFlags()
        }
    }
    var showOnlyAttention = false {
        didSet {
            untrackedShowOnlyAttention = showOnlyAttention
            refreshSelectionFlags()
        }
    }
    var place: WorkspacePlace? {
        didSet {
            untrackedPlace = place
            refreshSelectionFlags()
        }
    }
    /// The inbox or a place has the chat's room, so the selected chat is not on screen.
    var coversChat: Bool { showOnlyAttention || place != nil }
    var inspectorTerminal: TerminalBrowserRequest? {
        didSet {
            untrackedInspectorTerminal = inspectorTerminal
            refreshSelectionFlags()
        }
    }
    var infoTab: AgentInfoTab = .overview {
        didSet {
            untrackedInfoTab = infoTab
            didChangeSubject.send()
        }
    }
    var inspectorTodosScope: InspectorTodosScope = .currentBot

    /// Coarse shell booleans observed by `ContentView` so switching between bots does not
    /// re-evaluate `NavigationSplitView`, `SidebarView`, or `RightColumn`.
    private(set) var hasSampleBot = false
    private(set) var hasDetail = false
    private(set) var hasDirectBot = false
    private(set) var hasGroup = false
    private(set) var hasActiveHelper = false
    private(set) var hasSelectedBot = false
    private(set) var hasInspector = false
    private(set) var hasShowingTerminal = false
    private(set) var isBotInspectorActive = false
    var displayZone: TimeZone = .current

    @ObservationIgnored private(set) var untrackedSelectedBot: Bot?
    @ObservationIgnored private(set) var untrackedSelectedGroup: GroupChat?
    @ObservationIgnored private(set) var untrackedOpenHerdrHelper: HerdrHelperSelection?
    @ObservationIgnored private(set) var untrackedShowOnlyAttention = false
    @ObservationIgnored private(set) var untrackedPlace: WorkspacePlace?
    @ObservationIgnored private(set) var untrackedInspectorTerminal: TerminalBrowserRequest?
    @ObservationIgnored private(set) var untrackedInfoTab: AgentInfoTab = .overview
    @ObservationIgnored private(set) var untrackedIsBotInspectorActive = false
    @ObservationIgnored var onDisplayZoneSync: (() -> Void)?
    @ObservationIgnored private let didChangeSubject = PassthroughSubject<Void, Never>()
    var didChangePublisher: AnyPublisher<Void, Never> { didChangeSubject.eraseToAnyPublisher() }

    @ObservationIgnored private var untrackedDirectBotValue: Bot? {
        guard !untrackedShowOnlyAttention, untrackedPlace == nil, untrackedSelectedGroup == nil, let bot = untrackedSelectedBot else { return nil }
        return untrackedOpenHerdrHelper?.botID == bot.id ? nil : bot
    }
    var untrackedDirectBot: Bot? { untrackedDirectBotValue }

    @ObservationIgnored private var botSelectionFlags: [UUID: SelectionFlag] = [:]
    @ObservationIgnored private var groupSelectionFlags: [UUID: SelectionFlag] = [:]
    @ObservationIgnored private var activeDirectBotID: UUID?
    @ObservationIgnored private var activeGroupID: UUID?

    private func computeSelectedDirectBotID() -> UUID? {
        untrackedDirectBotValue?.id
    }

    private func computeSelectedGroupID() -> UUID? {
        untrackedShowOnlyAttention || untrackedPlace != nil ? nil : untrackedSelectedGroup?.id
    }

    private func refreshSelectionFlags() {
        let nextHasSampleBot = selectedGroup == nil && selectedBot?.sampleProfile != nil
        if hasSampleBot != nextHasSampleBot { hasSampleBot = nextHasSampleBot }
        let nextHasDetail = coversChat || selectedGroup != nil || selectedBot != nil
        if hasDetail != nextHasDetail { hasDetail = nextHasDetail }
        let nextHasDirectBot = untrackedDirectBotValue != nil
        if hasDirectBot != nextHasDirectBot { hasDirectBot = nextHasDirectBot }
        let nextHasGroup = !coversChat && selectedGroup != nil
        if hasGroup != nextHasGroup { hasGroup = nextHasGroup }
        let nextHasSelectedBot = selectedBot != nil
        if hasSelectedBot != nextHasSelectedBot { hasSelectedBot = nextHasSelectedBot }
        let nextHasActiveHelper: Bool = if !coversChat, selectedGroup == nil, let bot = selectedBot, let helper = openHerdrHelper {
            helper.botID == bot.id
        } else {
            false
        }
        if hasActiveHelper != nextHasActiveHelper { hasActiveHelper = nextHasActiveHelper }
        let nextHasInspector = place != nil ? false : showOnlyAttention
            ? (selectedGroup != nil || selectedBot != nil || inspectorTerminal != nil)
            : (selectedGroup != nil || selectedBot != nil)
        if hasInspector != nextHasInspector { hasInspector = nextHasInspector }
        let nextHasShowingTerminal = inspectorTerminal != nil
        if hasShowingTerminal != nextHasShowingTerminal { hasShowingTerminal = nextHasShowingTerminal }
        let nextIsBotInspectorActive = inspectorTerminal == nil && selectedGroup == nil && selectedBot != nil
        untrackedIsBotInspectorActive = nextIsBotInspectorActive
        if isBotInspectorActive != nextIsBotInspectorActive { isBotInspectorActive = nextIsBotInspectorActive }

        let nextDirectBotID = computeSelectedDirectBotID()
        if activeDirectBotID != nextDirectBotID {
            if let prev = activeDirectBotID { botSelectionFlags[prev]?.isSelected = false }
            if let next = nextDirectBotID { botSelectionFlags[next]?.isSelected = true }
            activeDirectBotID = nextDirectBotID
        }
        let nextGroupID = computeSelectedGroupID()
        if activeGroupID != nextGroupID {
            if let prev = activeGroupID { groupSelectionFlags[prev]?.isSelected = false }
            if let next = nextGroupID { groupSelectionFlags[next]?.isSelected = true }
            activeGroupID = nextGroupID
        }
        onDisplayZoneSync?()
        didChangeSubject.send()
    }

    func isDirectBotSelected(_ botID: UUID) -> Bool {
        if let flag = botSelectionFlags[botID] { return flag.isSelected }
        let selected = computeSelectedDirectBotID() == botID
        let flag = SelectionFlag(selected)
        botSelectionFlags[botID] = flag
        return flag.isSelected
    }

    func isGroupSelected(_ groupID: UUID) -> Bool {
        if let flag = groupSelectionFlags[groupID] { return flag.isSelected }
        let selected = computeSelectedGroupID() == groupID
        let flag = SelectionFlag(selected)
        groupSelectionFlags[groupID] = flag
        return flag.isSelected
    }
}

/// Gates `AppStore` and optional `Bot` change broadcasts for a hosted view.
/// Hidden pooled views suppress all SwiftUI invalidations while away and catch up in one pass when revealed.
@MainActor final class StoreRelay: ObservableObject, Equatable {
    struct RevealOutcome: Equatable {
        let synced: Bool
        let historyChangedWhileHidden: Bool
    }

    unowned let store: AppStore
    weak var bot: Bot?
    weak var parent: StoreRelay?
    private(set) var isActive: Bool
    private var dirtyStore = false
    private var dirtyBot = false
    private var lastSyncedHistoryRevision: Int?
    private var cancellables: Set<AnyCancellable> = []
    private let activeSubject = PassthroughSubject<Bool, Never>()

    init(store: AppStore, bot: Bot? = nil, active: Bool = true, parent: StoreRelay? = nil) {
        self.store = store
        self.bot = bot
        self.parent = parent
        self.isActive = parent?.isActive ?? active
        self.lastSyncedHistoryRevision = bot?.historyRevision

        if let parent {
            parent.objectWillChange
                .sink { [weak self] _ in
                    guard let self else { return }
                    if self.isActive {
                        self.objectWillChange.send()
                    } else {
                        self.dirtyStore = true
                    }
                }
                .store(in: &cancellables)
            parent.activeSubject
                .sink { [weak self] active in
                    self?.setActive(active)
                }
                .store(in: &cancellables)
        } else {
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
        }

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
        activeSubject.send(active)
        guard active else {
            lastSyncedHistoryRevision = bot?.historyRevision
            return RevealOutcome(synced: false, historyChangedWhileHidden: false)
        }
        let currentRevision = bot?.historyRevision
        let historyChanged = currentRevision != lastSyncedHistoryRevision
        let needsSync = dirtyStore || dirtyBot || historyChanged
        dirtyStore = false
        dirtyBot = false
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

/// Fine-grained observable active-state and inspector-tab holder for one pooled `NSHostingView` slot.
@Observable @MainActor final class PooledHostActiveBox {
    var isActive: Bool {
        didSet {
            // A tab change and a bot change can arrive together. Keep the outgoing
            // inspector on its existing content until the pool selects it again.
            if !isActive, infoTab != renderedInfoTab { infoTab = renderedInfoTab }
        }
    }
    var infoTab: AgentInfoTab
    @ObservationIgnored private var renderedInfoTab: AgentInfoTab

    func infoTabForRendering() -> AgentInfoTab {
        renderedInfoTab = infoTab
        return renderedInfoTab
    }

    @ObservationIgnored weak var chatViewport: ChatViewport?
    @ObservationIgnored weak var messageSelection: MessageSelection?

    init(isActive: Bool = true, infoTab: AgentInfoTab = .overview) {
        self.renderedInfoTab = infoTab
        self.isActive = isActive
        self.infoTab = infoTab
    }
}

extension EnvironmentValues {
    @Entry var storeRelay: StoreRelay? = nil
    @Entry var pooledHostActive: Bool = true
    @Entry var pooledHostActiveBox: PooledHostActiveBox? = nil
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
                ObservedBotAndRelayView(bot: bot, parentRelay: envRelay, content: content)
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

@MainActor private final class BotRelayBox: ObservableObject {
    private var cached: StoreRelay?

    func relay(for bot: Bot, parent: StoreRelay) -> StoreRelay {
        if let cached, cached.bot === bot, cached.parent === parent {
            return cached
        }
        cached?.tearDown()
        let created = StoreRelay(store: parent.store, bot: bot, parent: parent)
        cached = created
        return created
    }

    deinit {
        let cached = self.cached
        Task { @MainActor in cached?.tearDown() }
    }
}

private struct ObservedBotAndRelayView<Content: View>: View {
    let bot: Bot
    let parentRelay: StoreRelay
    let content: (StoreRelay) -> Content
    @StateObject private var relayBox = BotRelayBox()

    var body: some View {
        ObservedStoreRelayView(relay: relayBox.relay(for: bot, parent: parentRelay), content: content)
    }
}

private struct StandaloneStoreRelayView<Content: View>: View {
    @EnvironmentObject private var store: AppStore
    let content: (StoreRelay) -> Content
    var body: some View { ObservedStoreRelayView(relay: store.sharedRelay, content: content) }
}

private struct StandaloneBotAndRelayView<Content: View>: View {
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let content: (StoreRelay) -> Content
    var body: some View { ObservedBotAndRelayView(bot: bot, parentRelay: store.sharedRelay, content: content) }
}
