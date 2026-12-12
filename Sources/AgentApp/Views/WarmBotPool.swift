import AppKit
import Combine
import SwiftUI

/// Hosting view subclass that skips SwiftUI layout passes while frozen in the warm pool,
/// avoiding offscreen layout churn and superview invalidation during bot switches, and
/// replays any skipped layout pass once unfrozen.
@MainActor final class PoolableHostingView: NSHostingView<AnyView> {
    let slotBotID: UUID
    let slotKind: WarmPoolContainerNSView.Kind
    var isSlotFrozen = false
    private(set) var needsLayoutWhileFrozen = false

    init(botID: UUID, kind: WarmPoolContainerNSView.Kind, rootView: AnyView) {
        self.slotBotID = botID
        self.slotKind = kind
        super.init(rootView: rootView)
    }

    @MainActor @preconcurrency required dynamic init?(coder aDecoder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    @MainActor @preconcurrency required init(rootView: AnyView) {
        self.slotBotID = UUID()
        self.slotKind = .chat
        super.init(rootView: rootView)
    }

    override var intrinsicContentSize: CGSize {
        CGSize(width: NSView.noIntrinsicMetric, height: NSView.noIntrinsicMetric)
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        if isSlotFrozen || isHidden {
            return nil
        }
        return super.hitTest(point)
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
        guard let event, let window else { return super.acceptsFirstMouse(for: event) }
        // Header/chrome buttons live in the top 54 pt strip and should act on the first click
        // even when returning from another app or popover without requiring a wasted activation click.
        let yFromTop = window.frame.height - event.locationInWindow.y
        if yFromTop >= 0, yFromTop <= 60 { return true }
        return super.acceptsFirstMouse(for: event)
    }

    override func layout() {
        guard !isSlotFrozen else {
            needsLayoutWhileFrozen = true
            return
        }
        needsLayoutWhileFrozen = false
        super.layout()
    }

    func unfreezeAndRestoreLayout(frameChanged: Bool) {
        isSlotFrozen = false
        if needsLayoutWhileFrozen || frameChanged {
            needsLayoutWhileFrozen = false
            needsLayout = true
        }
    }
}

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

    func needsSync(from env: EnvironmentValues) -> Bool {
        colorScheme != env.colorScheme
            || timeZone != env.timeZone
            || compactWorkspace != env.compactWorkspace
            || visibleWorkspaceDetails != env.visibleWorkspaceDetails
            || compactWorkspaceHeight != env.compactWorkspaceHeight
            || grokHistoryExpanded != env.grokHistoryExpanded
            || workspaceApprovals != env.workspaceApprovals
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

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard window != nil else { return }
        needsLayout = true
    }

    override func layout() {
        super.layout()
        for subview in subviews where !subview.isHidden {
            if subview.frame != bounds {
                subview.frame = bounds
            }
        }
    }

    /// Moves `target` to the front of `subviews` in place without detaching it from the window or resetting SwiftUI state.
    func bringToFront(_ target: NSView) {
        guard target.superview === self, subviews.last !== target else { return }
        let targetPtr = Unmanaged.passUnretained(target).toOpaque()
        sortSubviews({ lhs, rhs, context in
            guard let context else { return .orderedSame }
            let front = Unmanaged<NSView>.fromOpaque(context).takeUnretainedValue()
            if lhs === front { return .orderedDescending }
            if rhs === front { return .orderedAscending }
            return .orderedSame
        }, context: targetPtr)
    }
}

/// Manages an LRU pool of hosted `ChatView` and `InfoPanel` views keyed by `bot.id`.
/// Switching between warm bots flips `isHidden` without tearing down or rebuilding SwiftUI / AppKit trees,
/// while hidden slots are completely frozen from `AppStore`, `Bot`, `BotAvatarClock`, and `openingExpandTask` work.
@MainActor final class WarmBotPoolController: ObservableObject {
    static let capacity = 5

    @MainActor private final class HostedSlot {
        let bot: Bot
        let relay: StoreRelay
        let activeBox: PooledHostActiveBox
        let pauseSignal: AvatarPauseSignal
        let envBox: PooledEnvironmentBox
        let host: PoolableHostingView
        private var demoteTask: Task<Void, Never>?

        init(bot: Bot, relay: StoreRelay, activeBox: PooledHostActiveBox, pauseSignal: AvatarPauseSignal, envBox: PooledEnvironmentBox, host: PoolableHostingView) {
            self.bot = bot
            self.relay = relay
            self.activeBox = activeBox
            self.pauseSignal = pauseSignal
            self.envBox = envBox
            self.host = host
        }

        func setActive(_ active: Bool, containerBounds: CGRect, env: EnvironmentValues?, infoTab: AgentInfoTab? = nil, in container: NSView? = nil) {
            if active {
                demoteTask?.cancel()
                demoteTask = nil
                if let env { envBox.sync(from: env) }
                if let infoTab, activeBox.infoTab != infoTab {
                    activeBox.infoTab = infoTab
                }
                if let container, host.superview !== container {
                    container.addSubview(host)
                }
                (container as? WarmPoolContainerNSView)?.bringToFront(host)
                let frameChanged = !containerBounds.isEmpty && host.frame != containerBounds
                if frameChanged {
                    host.frame = containerBounds
                }
                if host.isHidden { host.isHidden = false }
                // Unfreeze BEFORE reactivating the viewport and store relay so
                // `resyncScrollAttachmentAndLayout()` never drops layout while `isSlotFrozen == true`.
                host.unfreezeAndRestoreLayout(frameChanged: frameChanged)
                if pauseSignal.isPaused { pauseSignal.isPaused = false }
                if !activeBox.isActive { activeBox.isActive = true }
                activeBox.messageSelection?.setPoolActive(true)
                activeBox.chatViewport?.setPoolActive(true)
                relay.setActive(true)
            } else {
                resignResponderIfInsideHost()
                if !pauseSignal.isPaused { pauseSignal.isPaused = true }
                if activeBox.isActive { activeBox.isActive = false }
                activeBox.messageSelection?.setPoolActive(false)
                relay.setActive(false)
                if !host.isHidden { host.isHidden = true }
                host.isSlotFrozen = true
                demoteTask?.cancel()
                if let viewport = activeBox.chatViewport {
                    // Demote hidden transcript to compact tail + deferred text views while hidden.
                    // Update viewport state immediately (clearing transient scroll flags), and flush
                    // the hidden host layout on the next main-actor turn off the synchronous switch path.
                    viewport.setPoolActive(false)
                    demoteTask = Task { @MainActor [weak self] in
                        await Task.yield()
                        guard !Task.isCancelled, let self, !self.activeBox.isActive else { return }
                        self.demoteTask = nil
                        self.host.isSlotFrozen = false
                        self.host.needsLayout = true
                        self.host.layoutSubtreeIfNeeded()
                        self.activeBox.chatViewport?.clearPendingAnchorAfterHiddenDemote()
                        self.host.isSlotFrozen = true
                    }
                }
            }
        }

        func tearDown() {
            demoteTask?.cancel()
            demoteTask = nil
            resignResponderIfInsideHost()
            host.isSlotFrozen = false
            activeBox.isActive = false
            activeBox.messageSelection?.setPoolActive(false)
            activeBox.chatViewport?.setPoolActive(false)
            pauseSignal.isPaused = true
            relay.tearDown()
            host.isHidden = true
            host.rootView = AnyView(EmptyView())
            host.needsUpdateConstraints = true
            host.needsLayout = true
            host.layoutSubtreeIfNeeded()
            host.removeFromSuperview()
        }

        private func resignResponderIfInsideHost() {
            // Resign any active responder inside this slot before hiding or freezing its hosting view,
            // so AppKit cleanly tears down text input context and editing state.
            if let window = host.window,
               let responder = window.firstResponder as? NSView,
               responder !== window,
               responder.isDescendant(of: host) {
                window.makeFirstResponder(nil)
            }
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
    private var selectionCancellable: AnyCancellable?
    private var selectionEnv: EnvironmentValues?
    private var selectionDetailsVisible = true
    private var drivesChatFromSelection = false
    private var drivesInspectorFromSelection = false
    private var viewUpdateSyncGeneration = 0
    private var chatSyncScheduled = false
    private var inspectorSyncScheduled = false

    init() {
        UIClickDiagnostics.shared.register(warmPool: self)
    }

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
        for (id, slot) in chatSlots where id != targetID && (!slot.host.isHidden || slot.activeBox.isActive) {
            UIClickDiagnostics.shared.recordWarmPoolAnomaly(
                "unhidden_inactive_chat_slot",
                details: ["bot_id": id.uuidString, "target_id": targetID?.uuidString ?? "nil"]
            )
            slot.setActive(false, containerBounds: chatContainer.bounds, env: nil)
        }
        activeChatBotID = targetID
        chatContainer.isHidden = (targetID == nil)

        guard let bot else { return }
        touchLRU(bot.id)

        if let existing = chatSlots[bot.id] {
            existing.setActive(true, containerBounds: chatContainer.bounds, env: env, in: chatContainer)
        } else {
            let slot = makeChatSlot(for: bot, store: store, env: env)
            chatSlots[bot.id] = slot
            slot.host.frame = chatContainer.bounds
            chatContainer.addSubview(slot.host)
        }
        chatContainer.needsLayout = true
        evictOverflowIfNeeded()
    }

    func showInspector(bot: Bot?, infoTab: AgentInfoTab, isVisible: Bool, store: AppStore, env: EnvironmentValues) {
        bindStoreIfNeeded(store)
        reconcileBots(store.bots, in: store)

        let targetID = isVisible ? bot?.id : nil
        if let prevID = activeInspectorBotID, prevID != targetID {
            inspectorSlots[prevID]?.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
        }
        for (id, slot) in inspectorSlots where id != targetID && (!slot.host.isHidden || slot.activeBox.isActive) {
            UIClickDiagnostics.shared.recordWarmPoolAnomaly(
                "unhidden_inactive_inspector_slot",
                details: ["bot_id": id.uuidString, "target_id": targetID?.uuidString ?? "nil"]
            )
            slot.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
        }
        activeInspectorBotID = targetID
        inspectorContainer.isHidden = (targetID == nil)

        guard isVisible, let bot else { return }
        touchLRU(bot.id)

        if let existing = inspectorSlots[bot.id] {
            existing.setActive(true, containerBounds: inspectorContainer.bounds, env: env, infoTab: infoTab, in: inspectorContainer)
        } else {
            let slot = makeInspectorSlot(for: bot, infoTab: infoTab, store: store, env: env)
            inspectorSlots[bot.id] = slot
            slot.host.frame = inspectorContainer.bounds
            inspectorContainer.addSubview(slot.host)
        }
        inspectorContainer.needsLayout = true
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
        selectionDetailsVisible = false
        drivesInspectorFromSelection = false
        chatContainer.isHidden = true
        inspectorContainer.isHidden = true
    }

    func setInspectorVisible(_ visible: Bool) {
        selectionDetailsVisible = visible
        guard !visible else { return }
        drivesInspectorFromSelection = false
        if let prevID = activeInspectorBotID {
            inspectorSlots[prevID]?.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
            activeInspectorBotID = nil
        }
        for (id, slot) in inspectorSlots where !slot.host.isHidden || slot.activeBox.isActive {
            UIClickDiagnostics.shared.recordWarmPoolAnomaly(
                "stray_active_inspector_slot_on_hide",
                details: ["bot_id": id.uuidString]
            )
            slot.setActive(false, containerBounds: inspectorContainer.bounds, env: nil)
        }
        inspectorContainer.isHidden = true
    }

    func evict(_ botID: UUID) {
        if activeChatBotID == botID { activeChatBotID = nil }
        if activeInspectorBotID == botID { activeInspectorBotID = nil }
        chatSlots.removeValue(forKey: botID)?.tearDown()
        inspectorSlots.removeValue(forKey: botID)?.tearDown()
        lruOrder.removeAll { $0 == botID }
    }

    func canMountInitialChatSynchronously(for bot: Bot?) -> Bool {
        guard activeChatBotID == nil else { return false }
        guard let bot else { return true }
        return chatSlots[bot.id] == nil
    }

    func canMountInitialInspectorSynchronously(for bot: Bot?, isVisible: Bool) -> Bool {
        guard activeInspectorBotID == nil else { return false }
        guard isVisible, let bot else { return true }
        return inspectorSlots[bot.id] == nil
    }

    func driveChatFromSelection(store: AppStore, env: EnvironmentValues, deferObservableMutations: Bool = false) {
        bindStoreIfNeeded(store)
        selectionEnv = env
        drivesChatFromSelection = true
        bindSelectionIfNeeded(store)
        let target = store.workspaceSelection.untrackedDirectBot
        if !deferObservableMutations {
            showChat(bot: target, store: store, env: env)
            return
        }
        if isChatSynchronized(with: target, env: env) {
            return
        }
        guard !chatSyncScheduled else { return }
        chatSyncScheduled = true
        let generation = viewUpdateSyncGeneration
        DispatchQueue.main.async { [weak self, weak store] in
            guard let self, let store, self.viewUpdateSyncGeneration == generation else { return }
            self.chatSyncScheduled = false
            guard self.drivesChatFromSelection, let env = self.selectionEnv else { return }
            self.showChat(bot: store.workspaceSelection.untrackedDirectBot, store: store, env: env)
        }
    }

    func driveInspectorFromSelection(detailsVisible: Bool, store: AppStore, env: EnvironmentValues, deferObservableMutations: Bool = false) {
        bindStoreIfNeeded(store)
        selectionEnv = env
        selectionDetailsVisible = detailsVisible
        drivesInspectorFromSelection = true
        bindSelectionIfNeeded(store)
        let sel = store.workspaceSelection
        let target = sel.untrackedSelectedBot
        let infoTab = sel.untrackedInfoTab
        let isVisible = detailsVisible && sel.untrackedIsBotInspectorActive
        if !deferObservableMutations {
            showInspector(
                bot: target,
                infoTab: infoTab,
                isVisible: isVisible,
                store: store,
                env: env
            )
            return
        }
        if isInspectorSynchronized(with: target, infoTab: infoTab, isVisible: isVisible, env: env) {
            return
        }
        guard !inspectorSyncScheduled else { return }
        inspectorSyncScheduled = true
        let generation = viewUpdateSyncGeneration
        DispatchQueue.main.async { [weak self, weak store] in
            guard let self, let store, self.viewUpdateSyncGeneration == generation else { return }
            self.inspectorSyncScheduled = false
            guard self.drivesInspectorFromSelection, let env = self.selectionEnv else { return }
            let sel = store.workspaceSelection
            self.showInspector(
                bot: sel.untrackedSelectedBot,
                infoTab: sel.untrackedInfoTab,
                isVisible: self.selectionDetailsVisible && sel.untrackedIsBotInspectorActive,
                store: store,
                env: env
            )
        }
    }

    private func isChatSynchronized(with target: Bot?, env: EnvironmentValues) -> Bool {
        let targetID = target?.id
        guard activeChatBotID == targetID, chatContainer.isHidden == (targetID == nil) else { return false }
        guard let target else { return true }
        guard let slot = chatSlots[target.id], slot.bot === target else { return false }
        let frameMatches = chatContainer.bounds.isEmpty || slot.host.frame == chatContainer.bounds
        return !slot.envBox.needsSync(from: env)
            && slot.activeBox.isActive
            && !slot.pauseSignal.isPaused
            && !slot.host.isHidden
            && !slot.host.isSlotFrozen
            && frameMatches
            && slot.host.superview === chatContainer
    }

    private func isInspectorSynchronized(with target: Bot?, infoTab: AgentInfoTab, isVisible: Bool, env: EnvironmentValues) -> Bool {
        let targetID = isVisible ? target?.id : nil
        guard activeInspectorBotID == targetID, inspectorContainer.isHidden == (targetID == nil) else { return false }
        guard isVisible, let target else { return true }
        guard let slot = inspectorSlots[target.id], slot.bot === target else { return false }
        let frameMatches = inspectorContainer.bounds.isEmpty || slot.host.frame == inspectorContainer.bounds
        return !slot.envBox.needsSync(from: env)
            && slot.activeBox.infoTab == infoTab
            && slot.activeBox.isActive
            && !slot.pauseSignal.isPaused
            && !slot.host.isHidden
            && !slot.host.isSlotFrozen
            && frameMatches
            && slot.host.superview === inspectorContainer
    }

    private func bindSelectionIfNeeded(_ store: AppStore) {
        guard selectionCancellable == nil else { return }
        selectionCancellable = store.workspaceSelection.didChangePublisher.sink { [weak self, weak store] in
            guard let self, let store, let env = self.selectionEnv else { return }
            let sel = store.workspaceSelection
            if self.drivesChatFromSelection, !self.isChatSynchronized(with: sel.untrackedDirectBot, env: env) {
                self.showChat(bot: sel.untrackedDirectBot, store: store, env: env)
            }
            if self.drivesInspectorFromSelection {
                // A tab change may immediately precede a bot switch. Coalesce changes to
                // the current inspector, but still reveal a different bot synchronously.
                if let id = self.activeInspectorBotID, id == sel.untrackedSelectedBot?.id,
                   sel.untrackedIsBotInspectorActive, self.inspectorSlots[id]?.activeBox.infoTab != sel.untrackedInfoTab {
                    self.driveInspectorFromSelection(detailsVisible: self.selectionDetailsVisible, store: store,
                                                     env: env, deferObservableMutations: true)
                    return
                }
                self.showInspector(
                    bot: sel.untrackedSelectedBot,
                    infoTab: sel.untrackedInfoTab,
                    isVisible: self.selectionDetailsVisible && sel.untrackedIsBotInspectorActive,
                    store: store,
                    env: env
                )
            }
        }
    }

    func tearDownAll() {
        UIClickDiagnostics.shared.unregister(warmPool: self)
        botsCancellable?.cancel()
        botsCancellable = nil
        selectionCancellable?.cancel()
        selectionCancellable = nil
        selectionEnv = nil
        drivesChatFromSelection = false
        drivesInspectorFromSelection = false
        viewUpdateSyncGeneration &+= 1
        chatSyncScheduled = false
        inspectorSyncScheduled = false
        observedStore = nil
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
        let host = PoolableHostingView(botID: bot.id, kind: .chat, rootView: AnyView(root))
        host.sizingOptions = []
        host.safeAreaRegions = []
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
        let host = PoolableHostingView(botID: bot.id, kind: .inspector, rootView: AnyView(root))
        host.sizingOptions = []
        host.safeAreaRegions = []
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
    @AppStorage private var accent: String

    init(
        bot: Bot,
        initialDraft: String,
        store: AppStore,
        relay: StoreRelay,
        activeBox: PooledHostActiveBox,
        pauseSignal: AvatarPauseSignal,
        envBox: PooledEnvironmentBox
    ) {
        self.bot = bot
        self.initialDraft = initialDraft
        self.store = store
        self.relay = relay
        self.activeBox = activeBox
        self.pauseSignal = pauseSignal
        self.envBox = envBox
        self._accent = AppStorage(wrappedValue: AppTheme.defaultAccent, "accent", store: store.defaults)
    }

    var body: some View {
        PooledChatView(relay: relay, bot: bot, initialDraft: initialDraft)
            .environment(\.storeRelay, relay)
            .environment(\.appStoreRef, store.storeRef)
            .environment(\.botAvatarPauseSignal, pauseSignal)
            .environment(\.pooledHostActiveBox, activeBox)
            .environment(\.colorScheme, envBox.colorScheme)
            .environment(\.timeZone, envBox.timeZone)
            .environment(\.compactWorkspace, envBox.compactWorkspace)
            .environment(\.visibleWorkspaceDetails, envBox.visibleWorkspaceDetails)
            .environment(\.compactWorkspaceHeight, envBox.compactWorkspaceHeight)
            .environment(\.grokHistoryExpanded, envBox.grokHistoryExpanded)
            .environment(\.workspaceApprovals, envBox.workspaceApprovals)
            .tint(AppTheme.accentColor(for: accent))
            .defaultAppStorage(store.defaults)
            .ignoresSafeArea(.container, edges: .top)
    }
}

private struct PooledInspectorHostRoot: View {
    let bot: Bot
    let store: AppStore
    let relay: StoreRelay
    let activeBox: PooledHostActiveBox
    let pauseSignal: AvatarPauseSignal
    let envBox: PooledEnvironmentBox
    @AppStorage private var accent: String

    init(
        bot: Bot,
        store: AppStore,
        relay: StoreRelay,
        activeBox: PooledHostActiveBox,
        pauseSignal: AvatarPauseSignal,
        envBox: PooledEnvironmentBox
    ) {
        self.bot = bot
        self.store = store
        self.relay = relay
        self.activeBox = activeBox
        self.pauseSignal = pauseSignal
        self.envBox = envBox
        self._accent = AppStorage(wrappedValue: AppTheme.defaultAccent, "accent", store: store.defaults)
    }

    var body: some View {
        PooledInfoPanel(relay: relay, bot: bot, activeBox: activeBox)
            .environment(\.storeRelay, relay)
            .environment(\.appStoreRef, store.storeRef)
            .environment(\.botAvatarPauseSignal, pauseSignal)
            .environment(\.pooledHostActiveBox, activeBox)
            .environment(\.colorScheme, envBox.colorScheme)
            .environment(\.timeZone, envBox.timeZone)
            .environment(\.compactWorkspace, envBox.compactWorkspace)
            .environment(\.visibleWorkspaceDetails, envBox.visibleWorkspaceDetails)
            .environment(\.compactWorkspaceHeight, envBox.compactWorkspaceHeight)
            .environment(\.grokHistoryExpanded, envBox.grokHistoryExpanded)
            .environment(\.workspaceApprovals, envBox.workspaceApprovals)
            .tint(AppTheme.accentColor(for: accent))
            .defaultAppStorage(store.defaults)
            .ignoresSafeArea(.container, edges: .top)
    }
}

struct SelectionWarmChatPoolRepresentable: NSViewRepresentable {
    let controller: WarmBotPoolController
    let store: AppStore
    var detailsVisible: Bool? = nil
    var compact: Bool? = nil

    private func resolvedEnvironment(_ env: EnvironmentValues) -> EnvironmentValues {
        var resolved = env
        if let detailsVisible { resolved.visibleWorkspaceDetails = detailsVisible }
        if let compact { resolved.compactWorkspace = compact }
        return resolved
    }

    func makeNSView(context: Context) -> WarmPoolContainerNSView {
        let deferMutations = !controller.canMountInitialChatSynchronously(for: store.workspaceSelection.untrackedDirectBot)
        controller.driveChatFromSelection(
            store: store,
            env: resolvedEnvironment(context.environment),
            deferObservableMutations: deferMutations
        )
        return controller.chatContainer
    }

    func updateNSView(_ nsView: WarmPoolContainerNSView, context: Context) {
        controller.driveChatFromSelection(
            store: store,
            env: resolvedEnvironment(context.environment),
            deferObservableMutations: true
        )
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: WarmPoolContainerNSView, context: Context) -> CGSize? {
        CGSize(
            width: max(ChromeMetrics.chatWidthWithInspector, proposal.width ?? ChromeMetrics.chatWidthWithInspector),
            height: proposal.height ?? 600
        )
    }
}

struct SelectionWarmInspectorPoolRepresentable: NSViewRepresentable {
    let controller: WarmBotPoolController
    let store: AppStore
    let detailsVisible: Bool

    func makeNSView(context: Context) -> WarmPoolContainerNSView {
        let sel = store.workspaceSelection
        let isVisible = detailsVisible && sel.untrackedIsBotInspectorActive
        let deferMutations = !controller.canMountInitialInspectorSynchronously(for: sel.untrackedSelectedBot, isVisible: isVisible)
        controller.driveInspectorFromSelection(detailsVisible: detailsVisible, store: store, env: context.environment, deferObservableMutations: deferMutations)
        return controller.inspectorContainer
    }

    func updateNSView(_ nsView: WarmPoolContainerNSView, context: Context) {
        controller.driveInspectorFromSelection(detailsVisible: detailsVisible, store: store, env: context.environment, deferObservableMutations: true)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: WarmPoolContainerNSView, context: Context) -> CGSize? {
        CGSize(
            width: max(ChromeMetrics.infoWidth.min, proposal.width ?? ChromeMetrics.infoWidth.ideal),
            height: proposal.height ?? 600
        )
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
