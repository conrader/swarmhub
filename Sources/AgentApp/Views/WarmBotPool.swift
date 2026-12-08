import AppKit
import Combine
import SwiftUI

/// Environment values forwarded from `ContentView` into pooled `NSHostingView` roots so theme,
/// time zone, compact layout, and approval inboxes stay live on active slots without rebuilding `rootView`.
@Observable @MainActor final class PooledEnvironmentBox {
    var colorScheme: ColorScheme
    var timeZone: TimeZone
    var compactWorkspace: Bool
    var visibleWorkspaceDetails: Bool?
    var compactWorkspaceHeight: Bool
    var grokHistoryExpanded: Bool
    var workspaceApprovals: [String: WorkspaceApprovalInbox]

    init(from env: EnvironmentValues) {
        self.colorScheme = env.colorScheme
        self.timeZone = env.timeZone
        self.compactWorkspace = env.compactWorkspace
        self.visibleWorkspaceDetails = env.visibleWorkspaceDetails
        self.compactWorkspaceHeight = env.compactWorkspaceHeight
        self.grokHistoryExpanded = env.grokHistoryExpanded
        self.workspaceApprovals = env.workspaceApprovals
    }

    func sync(from env: EnvironmentValues) {
        if colorScheme != env.colorScheme { colorScheme = env.colorScheme }
        if timeZone != env.timeZone { timeZone = env.timeZone }
        if compactWorkspace != env.compactWorkspace { compactWorkspace = env.compactWorkspace }
        if visibleWorkspaceDetails != env.visibleWorkspaceDetails { visibleWorkspaceDetails = env.visibleWorkspaceDetails }
        if compactWorkspaceHeight != env.compactWorkspaceHeight { compactWorkspaceHeight = env.compactWorkspaceHeight }
        if grokHistoryExpanded != env.grokHistoryExpanded { grokHistoryExpanded = env.grokHistoryExpanded }
        if workspaceApprovals != env.workspaceApprovals { workspaceApprovals = env.workspaceApprovals }
    }
}

/// AppKit container holding cached per-bot `NSHostingView`s and resizing only the currently visible child.
@MainActor final class WarmPoolContainerNSView: NSView {
    enum Kind { case chat, inspector }
    let kind: Kind

    init(kind: Kind) {
        self.kind = kind
        super.init(frame: .zero)
        autoresizesSubviews = false
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    override func layout() {
        super.layout()
        for subview in subviews where !subview.isHidden {
            if subview.frame != bounds {
                subview.frame = bounds
            }
        }
    }
}

/// Manages an LRU pool of hosted `ChatView` and `InfoPanel` views keyed by `bot.id`.
/// Switching between warm bots flips `isHidden` without tearing down or rebuilding SwiftUI / AppKit trees,
/// while hidden slots are completely frozen from `AppStore`, `Bot`, `BotAvatarClock`, and `openingExpandTask` work.
@MainActor final class WarmBotPoolController: ObservableObject {
    static let capacity = 8

    @MainActor private final class HostedSlot {
        let bot: Bot
        let relay: StoreRelay
        let activeBox: PooledHostActiveBox
        let pauseSignal: AvatarPauseSignal
        let envBox: PooledEnvironmentBox
        let host: NSHostingView<AnyView>

        init(bot: Bot, relay: StoreRelay, activeBox: PooledHostActiveBox, pauseSignal: AvatarPauseSignal, envBox: PooledEnvironmentBox, host: NSHostingView<AnyView>) {
            self.bot = bot
            self.relay = relay
            self.activeBox = activeBox
            self.pauseSignal = pauseSignal
            self.envBox = envBox
            self.host = host
        }

        func setActive(_ active: Bool, containerBounds: CGRect, env: EnvironmentValues?, infoTab: AgentInfoTab? = nil) {
            if active {
                if let env { envBox.sync(from: env) }
                if let infoTab, activeBox.infoTab != infoTab {
                    activeBox.infoTab = infoTab
                }
                if !containerBounds.isEmpty, host.frame != containerBounds {
                    host.frame = containerBounds
                }
                host.isHidden = false
                pauseSignal.isPaused = false
                activeBox.isActive = true
                relay.setActive(true)
            } else {
                host.isHidden = true
                pauseSignal.isPaused = true
                activeBox.isActive = false
                relay.setActive(false)
            }
        }

        func tearDown() {
            activeBox.isActive = false
            pauseSignal.isPaused = true
            relay.tearDown()
            host.isHidden = true
            host.rootView = AnyView(EmptyView())
            host.removeFromSuperview()
        }
    }

    let chatContainer = WarmPoolContainerNSView(kind: .chat)
    let inspectorContainer = WarmPoolContainerNSView(kind: .inspector)

    private var chatSlots: [UUID: HostedSlot] = [:]
    private var inspectorSlots: [UUID: HostedSlot] = [:]
    private var lruOrder: [UUID] = []
    private(set) var activeChatBotID: UUID?
    private(set) var activeInspectorBotID: UUID?
    private weak var observedStore: AppStore?
    private var botsCancellable: AnyCancellable?

    var hasChatHosts: Bool { !chatSlots.isEmpty }
    var cachedBotIDs: [UUID] { lruOrder }
    var cachedChatCount: Int { chatSlots.count }
    var cachedInspectorCount: Int { inspectorSlots.count }

    func isChatActive(_ botID: UUID) -> Bool { chatSlots[botID]?.activeBox.isActive == true }
    func isInspectorActive(_ botID: UUID) -> Bool { inspectorSlots[botID]?.activeBox.isActive == true }

    private func bindStoreIfNeeded(_ store: AppStore) {
        guard observedStore !== store else { return }
        observedStore = store
        botsCancellable = store.$bots
            .dropFirst()
            .sink { [weak self, weak store] bots in
                guard let self, let store else { return }
                self.reconcileBots(bots, in: store)
            }
    }

    func reconcileBots(_ bots: [Bot], in store: AppStore) {
        let liveByID = Dictionary(uniqueKeysWithValues: bots.map { ($0.id, $0) })
        let pooledIDs = Set(chatSlots.keys).union(inspectorSlots.keys)
        for id in pooledIDs {
            guard let live = liveByID[id] else {
                evict(id)
                continue
            }
            if let chat = chatSlots[id], chat.bot !== live {
                evict(id)
                continue
            }
            if let inspector = inspectorSlots[id], inspector.bot !== live {
                evict(id)
            }
        }
    }

    func showChat(bot: Bot?, store: AppStore, env: EnvironmentValues) {
        bindStoreIfNeeded(store)
        reconcileBots(store.bots, in: store)

        let targetID = bot?.id
        if let prevID = activeChatBotID, prevID != targetID {
            chatSlots[prevID]?.setActive(false, containerBounds: chatContainer.bounds, env: nil)
        }
        activeChatBotID = targetID
        chatContainer.isHidden = (targetID == nil)

        guard let bot else { return }
        touchLRU(bot.id)

        if let existing = chatSlots[bot.id] {
            existing.setActive(true, containerBounds: chatContainer.bounds, env: env)
        } else {
            let slot = makeChatSlot(for: bot, store: store, env: env)
            chatSlots[bot.id] = slot
            slot.host.frame = chatContainer.bounds
            chatContainer.addSubview(slot.host)
        }
        evictOverflowIfNeeded()
    }

    func showInspector(bot: Bot?, infoTab: AgentInfoTab, isVisible: Bool, store: AppStore, env: EnvironmentValues) {
        bindStoreIfNeeded(store)
        reconcileBots(store.bots, in: store)

        let targetID = isVisible ? bot?.id : nil
        if let prevID = activeInspectorBotID, prevID != targetID {
            inspectorSlots[prevID]?.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
        }
        activeInspectorBotID = targetID
        inspectorContainer.isHidden = (targetID == nil)

        guard isVisible, let bot else { return }
        touchLRU(bot.id)

        if let existing = inspectorSlots[bot.id] {
            existing.setActive(true, containerBounds: inspectorContainer.bounds, env: env, infoTab: infoTab)
        } else {
            let slot = makeInspectorSlot(for: bot, infoTab: infoTab, store: store, env: env)
            inspectorSlots[bot.id] = slot
            slot.host.frame = inspectorContainer.bounds
            inspectorContainer.addSubview(slot.host)
        }
        evictOverflowIfNeeded()
    }

    func deactivateAll() {
        if let prevID = activeChatBotID {
            chatSlots[prevID]?.setActive(false, containerBounds: chatContainer.bounds, env: nil)
            activeChatBotID = nil
        }
        if let prevID = activeInspectorBotID {
            inspectorSlots[prevID]?.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
            activeInspectorBotID = nil
        }
        chatContainer.isHidden = true
        inspectorContainer.isHidden = true
    }

    func setInspectorVisible(_ visible: Bool) {
        guard !visible, let prevID = activeInspectorBotID else { return }
        inspectorSlots[prevID]?.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
        activeInspectorBotID = nil
        inspectorContainer.isHidden = true
    }

    func evict(_ botID: UUID) {
        if activeChatBotID == botID { activeChatBotID = nil }
        if activeInspectorBotID == botID { activeInspectorBotID = nil }
        chatSlots.removeValue(forKey: botID)?.tearDown()
        inspectorSlots.removeValue(forKey: botID)?.tearDown()
        lruOrder.removeAll { $0 == botID }
    }

    func tearDownAll() {
        botsCancellable?.cancel()
        botsCancellable = nil
        activeChatBotID = nil
        activeInspectorBotID = nil
        for slot in chatSlots.values { slot.tearDown() }
        for slot in inspectorSlots.values { slot.tearDown() }
        chatSlots.removeAll()
        inspectorSlots.removeAll()
        lruOrder.removeAll()
    }

    private func touchLRU(_ botID: UUID) {
        if let idx = lruOrder.firstIndex(of: botID) {
            if idx == lruOrder.count - 1 { return }
            lruOrder.remove(at: idx)
        }
        lruOrder.append(botID)
    }

    private func evictOverflowIfNeeded() {
        while lruOrder.count > Self.capacity {
            guard let candidate = lruOrder.first(where: { $0 != activeChatBotID && $0 != activeInspectorBotID }) else { break }
            evict(candidate)
        }
    }

    private func makeChatSlot(for bot: Bot, store: AppStore, env: EnvironmentValues) -> HostedSlot {
        let relay = StoreRelay(store: store, bot: bot, active: true)
        let activeBox = PooledHostActiveBox(isActive: true)
        let pauseSignal = AvatarPauseSignal(isPaused: false)
        let envBox = PooledEnvironmentBox(from: env)
        let root = PooledChatHostRoot(
            bot: bot,
            initialDraft: store.drafts.text(for: bot.id),
            store: store,
            relay: relay,
            activeBox: activeBox,
            pauseSignal: pauseSignal,
            envBox: envBox
        )
        let host = NSHostingView(rootView: AnyView(root))
        return HostedSlot(bot: bot, relay: relay, activeBox: activeBox, pauseSignal: pauseSignal, envBox: envBox, host: host)
    }

    private func makeInspectorSlot(for bot: Bot, infoTab: AgentInfoTab, store: AppStore, env: EnvironmentValues) -> HostedSlot {
        let relay = StoreRelay(store: store, bot: bot, active: true)
        let activeBox = PooledHostActiveBox(isActive: true, infoTab: infoTab)
        let pauseSignal = AvatarPauseSignal(isPaused: false)
        let envBox = PooledEnvironmentBox(from: env)
        let root = PooledInspectorHostRoot(
            bot: bot,
            store: store,
            relay: relay,
            activeBox: activeBox,
            pauseSignal: pauseSignal,
            envBox: envBox
        )
        let host = NSHostingView(rootView: AnyView(root))
        return HostedSlot(bot: bot, relay: relay, activeBox: activeBox, pauseSignal: pauseSignal, envBox: envBox, host: host)
    }
}

private struct PooledChatHostRoot: View {
    let bot: Bot
    let initialDraft: String
    let store: AppStore
    let relay: StoreRelay
    let activeBox: PooledHostActiveBox
    let pauseSignal: AvatarPauseSignal
    let envBox: PooledEnvironmentBox
    @AppStorage("accent") private var accent = AppTheme.defaultAccent

    var body: some View {
        PooledChatView(relay: relay, bot: bot, initialDraft: initialDraft)
            .environment(\.storeRelay, relay)
            .environment(\.appStoreRef, store.storeRef)
            .environment(\.botAvatarPauseSignal, pauseSignal)
            .environment(\.pooledHostActive, activeBox.isActive)
            .environment(\.colorScheme, envBox.colorScheme)
            .environment(\.timeZone, envBox.timeZone)
            .environment(\.compactWorkspace, envBox.compactWorkspace)
            .environment(\.visibleWorkspaceDetails, envBox.visibleWorkspaceDetails)
            .environment(\.compactWorkspaceHeight, envBox.compactWorkspaceHeight)
            .environment(\.grokHistoryExpanded, envBox.grokHistoryExpanded)
            .environment(\.workspaceApprovals, envBox.workspaceApprovals)
            .tint(AppTheme.accentColor(for: accent))
            .defaultAppStorage(store.defaults)
    }
}

private struct PooledInspectorHostRoot: View {
    let bot: Bot
    let store: AppStore
    let relay: StoreRelay
    let activeBox: PooledHostActiveBox
    let pauseSignal: AvatarPauseSignal
    let envBox: PooledEnvironmentBox
    @AppStorage("accent") private var accent = AppTheme.defaultAccent

    var body: some View {
        PooledInfoPanel(relay: relay, bot: bot, activeBox: activeBox)
            .environment(\.storeRelay, relay)
            .environment(\.appStoreRef, store.storeRef)
            .environment(\.botAvatarPauseSignal, pauseSignal)
            .environment(\.pooledHostActive, activeBox.isActive)
            .environment(\.inspectorVisible, activeBox.isActive)
            .environment(\.colorScheme, envBox.colorScheme)
            .environment(\.timeZone, envBox.timeZone)
            .environment(\.compactWorkspace, envBox.compactWorkspace)
            .environment(\.visibleWorkspaceDetails, envBox.visibleWorkspaceDetails)
            .environment(\.compactWorkspaceHeight, envBox.compactWorkspaceHeight)
            .environment(\.grokHistoryExpanded, envBox.grokHistoryExpanded)
            .environment(\.workspaceApprovals, envBox.workspaceApprovals)
            .tint(AppTheme.accentColor(for: accent))
            .defaultAppStorage(store.defaults)
    }
}

struct WarmChatPoolRepresentable: NSViewRepresentable {
    let controller: WarmBotPoolController
    let store: AppStore
    let activeBot: Bot?

    func makeNSView(context: Context) -> WarmPoolContainerNSView {
        controller.showChat(bot: activeBot, store: store, env: context.environment)
        return controller.chatContainer
    }

    func updateNSView(_ nsView: WarmPoolContainerNSView, context: Context) {
        controller.showChat(bot: activeBot, store: store, env: context.environment)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: WarmPoolContainerNSView, context: Context) -> CGSize? {
        CGSize(
            width: max(ChromeMetrics.chatWidthWithInspector, proposal.width ?? ChromeMetrics.chatWidthWithInspector),
            height: proposal.height ?? 600
        )
    }
}

struct WarmInspectorPoolRepresentable: NSViewRepresentable {
    let controller: WarmBotPoolController
    let store: AppStore
    let activeBot: Bot?
    let infoTab: AgentInfoTab
    let isVisible: Bool

    func makeNSView(context: Context) -> WarmPoolContainerNSView {
        controller.showInspector(bot: activeBot, infoTab: infoTab, isVisible: isVisible, store: store, env: context.environment)
        return controller.inspectorContainer
    }

    func updateNSView(_ nsView: WarmPoolContainerNSView, context: Context) {
        controller.showInspector(bot: activeBot, infoTab: infoTab, isVisible: isVisible, store: store, env: context.environment)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: WarmPoolContainerNSView, context: Context) -> CGSize? {
        CGSize(
            width: max(ChromeMetrics.infoWidth.min, proposal.width ?? ChromeMetrics.infoWidth.ideal),
            height: proposal.height ?? 600
        )
    }
}
