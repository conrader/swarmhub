import Combine
import SwiftUI

struct ChatView: View {
    let bot: Bot
    private let initialDraft: String
    private let unfolded: Set<UUID>

    /// `unfolded`: cards that start unfolded (renders); the app starts every card folded.
    init(bot: Bot, initialDraft: String = "", unfolded: Set<UUID> = []) {
        self.bot = bot
        self.initialDraft = initialDraft
        self.unfolded = unfolded
    }

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            PooledChatView(relay: relay, bot: bot, initialDraft: initialDraft, unfolded: unfolded)
        }
    }

    static func openers(_ shown: some Collection<ChatMessage>) -> Set<UUID> {
        var found: Set<UUID> = [], previous: ChatMessage?
        for message in shown where message.role != .system {
            let trigger = message.metadata[TurnKey.forUser]
            if message.role == .assistant,
               previous?.role != .assistant || previous?.authorID != message.authorID ||
               message.metadata["herdrTeamEntry"] != nil || (trigger != nil && trigger != previous?.metadata[TurnKey.forUser]) {
                found.insert(message.id)
            }
            previous = message
        }
        return found
    }

    /// Maps each user question id to the first assistant message whose `replyToID` targets it.
    static func answerByQuestionID(_ shown: some Collection<ChatMessage>) -> [UUID: ChatMessage] {
        var map: [UUID: ChatMessage] = [:]
        for message in shown where message.role == .assistant {
            for questionID in message.answeredQuestionIDs where map[questionID] == nil {
                map[questionID] = message
            }
        }
        return map
    }

    /// Reuses the cached map and overlays any late `replyToID` assigned in place on recent tail turns.
    static func answerMap(cached: [UUID: ChatMessage], tail: ArraySlice<ChatMessage>) -> [UUID: ChatMessage] {
        var extra: [UUID: ChatMessage]?
        for message in tail where message.role == .assistant {
            for questionID in message.answeredQuestionIDs where cached[questionID] == nil {
                if extra == nil { extra = cached }
                if extra?[questionID] == nil { extra?[questionID] = message }
            }
        }
        return extra ?? cached
    }

    /// User message IDs strictly after the latest assistant reply (excluding old pre-migration messages).
    static func awaitingAnswerIDs(_ shown: [ChatMessage]) -> Set<UUID> {
        let start = shown.lastIndex(where: { $0.role == .assistant }).map { $0 + 1 } ?? 0
        guard start < shown.count else { return [] }
        return Set(shown[start...].compactMap { $0.role == .user ? $0.id : nil })
    }

    static func splitRequests(
        _ requests: [HerdrCreationProposal],
        page: ArraySlice<ChatMessage>
    ) -> ([UUID?: [HerdrCreationProposal]], [HerdrCreationProposal]) {
        guard !requests.isEmpty else { return ([:], []) }
        let pageIDs = Set(page.map(\.id))
        let inlineRequests = Dictionary(grouping: requests, by: \.messageID)
        let otherRequests = requests.filter { $0.messageID.map(pageIDs.contains) != true }
        return (inlineRequests, otherRequests)
    }
}

struct PooledChatView: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.pooledHostActive) private var envHostActive
    @Environment(\.pooledHostActiveBox) private var activeBox
    @ObservedObject var relay: StoreRelay
    let bot: Bot
    private let initialDraft: String
    @State private var activeBotID: UUID
    @StateObject private var viewportBox = ChatViewportBox()
    private var viewport: ChatViewport { viewportBox.viewport }
    private struct ScrollRevealKey: Equatable {
        let botID: UUID
        let target: ChatMessageLocation?
        let nonce: UInt64
        let active: Bool
    }

    @State private var selection = MessageSelection()
    @State private var terminal: HerdrTerminalTarget?
    /// Changes only when the chat crosses the height below which its cards must stay small.
    @State private var isLow = false
    private var transcriptActions = ChatTranscriptActions()
    /// The messages between bots that are unfolded, while this chat is on screen.
    @StateObject private var folds: ChatFolds
    @Environment(\.workspaceApprovals) private var approvalInboxes
    @Environment(\.grokHistoryExpanded) private var historyExpanded

    private var store: AppStore { relay.store }

    init(relay: StoreRelay, bot: Bot, initialDraft: String = "", unfolded: Set<UUID> = []) {
        self.relay = relay
        self.bot = bot
        self.initialDraft = initialDraft
        _activeBotID = State(initialValue: bot.id)
        _folds = StateObject(wrappedValue: ChatFolds(open: unfolded))
    }
    /// The model the next turn starts on, while the running session still has another one.
    private var modelChange: ChatHeaderTitle.ModelChange? {
        guard let reading = store.herdrPolling.botBox(for: bot.id).reading, let pending = reading.pendingTarget else { return nil }
        return .init(current: reading.headerModel, next: pending)
    }
    private var jumpToLatest: JumpToLatestButton {
        JumpToLatestButton(scroll: store.chatScroll, conversationID: bot.id, viewport: viewport, action: viewport.latest)
    }

    var body: some View {
        let _ = (ChatScrollProfiler.chatViewBodyCount &+= 1)
        let isHostActive = activeBox?.isActive ?? envHostActive
        let _ = isHostActive ? {
            let box = store.herdrPolling.botBox(for: bot.id)
            return (box.presenceRevision, box.readiness, box.reading, box.helpersRevision)
        }() : nil
        let _ = {
            if bot.transcriptCache.onStructureChange == nil {
                bot.transcriptCache.onStructureChange = { [weak bot] in bot?.objectWillChange.send() }
            }
        }()
        let queue = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
        let shown = queue.transcript
        let _ = (activeBox?.chatViewport = viewport)
        let _ = (activeBox?.messageSelection = selection)
        let _ = (viewport.displayIDMap = queue.coalescedLeadByFollowerID)
        let _ = viewport.show(bot.id, order: queue.order, model: store.chatScroll, rows: shown, revision: bot.historyRevision)
        let commands = store.approvals(for: bot, in: nil, inboxes: approvalInboxes)
        let requests = store.pendingHerdrBots(for: bot)
        let appStore = store, botName = bot.name
        let _ = selection.show(rows: shown, order: queue.order, conversation: bot.id, revision: bot.historyRevision, body: appStore.transcriptBody) { appStore.copiedMessage($0, botName: botName) }
        let actions = transcriptActions
        let chatViewport = viewport
        let _ = (selection.onChatKey = { [weak selection, terminal = $terminal] event, window in
            guard let selection, terminal.wrappedValue == nil else { return false }
            return actions.handleKey(event, window: window, selection: selection, viewport: chatViewport)
        })
        let _ = selection.configureQuote(in: bot.id, store: store, enabled: !bot.isReadOnlyArchive)
        let coding = store.hasActiveCodingAgent(bot)
        let answering = store.isAnswering(bot)
        let session = store.herdrTerminalSession(for: bot)
        VStack(spacing: 0) {
            HStack(spacing: 11) {
                ShowSidebarItem()
                // The bot stands on the message box; an archive has no message box.
                if bot.isReadOnlyArchive {
                    BotAvatar(bot: bot, size: 28, motion: .focus, isWorking: answering, probe: "chat_header",
                              hasActiveCodingAgent: coding, isBrowserBot: store.isBrowserBot(bot), mainBotLabel: store.herdrMainBotLabel(bot))
                }
                ChatHeaderTitle(name: bot.name, title: Bot.isHiddenTitle(bot.title) ? "" : bot.title, modelChange: modelChange) {
                    store.editFromChatHeader(bot, source: "chat_header_title")
                }
                if bot.backend == .herdr, !answering, let readiness = store.herdrReadiness[bot.id],
                   readiness != .ready || (store.herdrPresence(for: bot)?.isActive != true && !store.isWakingUp(bot)) {
                    HerdrReadinessMark(readiness: readiness, reduceMotion: reduceMotion)
                }
                if let members = bot.archivedMembers { Text("Archived group · \(members.joined(separator: ", "))").font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(1) }
                Spacer(minLength: 2)
                HStack(spacing: 8) {
                    if bot.sampleProfile != nil || (bot.backend == .herdr && !bot.isReadOnlyArchive)
                        || store.offersMissions(bot) || session != nil {
                        ChatActionsMenu(store: store, bot: bot, session: session, terminal: $terminal,
                                        usageEntry: store.usageEntry(for: bot))
                            .id(bot.id)
                            .id(isHostActive)
                    }
                    ShowDetailsItem()
                }
            }
            .padding(.horizontal, ChromeMetrics.headerPadding).frame(height: 54).windowDragStrip(probe: "chat_header")
            .background(AppColor.chat)
            Rectangle().fill(AppColor.separator).frame(height: 0.5)
            if store.sleepingWithActiveMission(bot) {
                SleepingMissionWarning(bot: bot)
                    .padding(.horizontal).padding(.vertical, 6)
            } else if store.isSleeping(bot) {
                HStack {
                    Label("Sleeping · Autonomous activity and peer messages are paused. Direct messages still work.", systemImage: "moon.zzz.fill")
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("Wake") {
                        UIClickDiagnostics.shared.recordUIAction(action: "wake_bot", source: "sleeping_banner", botID: bot.id, botName: bot.name)
                        store.setSleeping(false, for: bot)
                    }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .disabled(store.sleepChanges.contains(bot.id))
                }.font(.callout).padding(.horizontal).padding(.vertical, 6)
            }
            if let line = store.herdrFallbackLine(for: bot, now: .now) {
                Label(line, systemImage: "arrow.triangle.branch").font(.callout).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal).padding(.vertical, 6)
                    .accessibilityIdentifier("chat.quotaFallback")
            }
            // Isolate ScrollView from VStack's sizeThatFits probes so StackLayout gives it the exact remaining frame.
            Color.clear.overlay {
                ScrollViewReader { proxy in
                let _ = viewport.attach(proxy)
                ScrollView {
                    VStack(spacing: 0) {
                        ChatTopMarker()
                        ChatTranscriptRows(
                            relay: relay,
                            bot: bot,
                            viewport: viewport,
                            messageHighlight: store.messageHighlight,
                            selection: selection,
                            proxy: proxy,
                            queue: queue,
                            requests: requests,
                            historyExpanded: historyExpanded,
                            findMatches: actions.matches,
                            onJump: { jump(to: $0) }
                        )
                        ChatBottomMarker()
                    }.frame(maxWidth: ReadingMetrics.width).frame(maxWidth: .infinity).trackChatContent(viewport, follow: { !selection.characters.holdsScroll }).messageSelectionContent(selection).environment(\.chatFolds, folds)
                }.frame(maxWidth: .infinity, maxHeight: .infinity).background(AppColor.chat)
                // ⌘/⇧-click picks rows, ⌘C copies them; another conversation starts with none picked.
                .messageSelection(selection, viewport: viewport).onChange(of: bot.id) { _, _ in selection.clear(); folds.state.foldAll() }
                .onChange(of: shown.last?.content) { _, _ in if activeBotID == bot.id, isHostActive, !selection.characters.holdsScroll { viewport.grew(proxy: proxy) } }
                .background {
                    if let streamingTail = shown.last, streamingTail.isStreaming {
                        StreamingTailScrollFollower(
                            message: streamingTail,
                            isActive: activeBotID == bot.id && isHostActive,
                            canFollow: { !selection.characters.holdsScroll },
                            viewport: viewport,
                            proxy: proxy
                        )
                    }
                }
                .onChange(of: commands) { _, _ in if activeBotID == bot.id, isHostActive, !selection.characters.holdsScroll { viewport.grew(proxy: proxy) } }
                .onChange(of: shown.count) { _, new in viewport.observeShownCount(new, for: bot.id, follow: !selection.characters.holdsScroll) }
                .task(id: ScrollRevealKey(botID: bot.id, target: store.scrollTarget, nonce: store.scrollTargetNonce, active: isHostActive)) {
                    guard isHostActive else { return }
                    await viewport.reveal(store.scrollTarget, in: store)
                }
                }
            }
            .overlay(alignment: .topTrailing) {
                actions.bar(rows: shown, revision: bot.historyRevision, store: store, viewport: viewport)
            }
            bottomBar(queue: queue, requests: requests, hasCommands: !commands.isEmpty)
                .background(AppColor.chat)
                .layoutPriority(1)
        }.background(AppColor.chat)
            .environment(\.chatChoiceKeys, bot.isReadOnlyArchive ? nil : actions.choiceKeys)
            .environment(\.chatBotTint, bot.colours).environment(\.chatIsLow, isLow).environment(\.botSaysItsWork, !bot.isReadOnlyArchive)
            .onGeometryChange(for: Bool.self) { $0.size.height < LiveChecklistView.lowChat } action: { isLow = $0 }
            .environment(\.appStoreRef, store.storeRef)
            .sheet(item: $terminal) { target in HerdrTerminalSheet(bot: bot, agent: target.agent, title: target.title) }
            .onChange(of: bot.id) { _, next in
                activeBotID = next
                actions.dismiss()
                terminal = nil
            }
            .dropDestination(for: URL.self) { urls, _ in
                let files = urls.filter(\.isFileURL)
                guard !files.isEmpty, !bot.isReadOnlyArchive else { return false }
                store.attachmentIntake(for: bot.id).attach(files, store: store); return true
            }
            .task(id: bot.id) {
                guard activeBox?.isActive ?? envHostActive else { return }
                UISmokeProbe.renderedChats.insert(bot.id)
                // The chat is on screen: its agent is started ahead of the first message when it has none.
                if bot.backend == .herdr, store.launchWorkEnabled {
                    Task { await store.refreshChatModel(for: bot) }
                    let server = store.herdrServer(for: bot)
                    if store.fleetTodosByServer[server.id] == nil {
                        Task { await store.refreshFleetTodos(for: server) }
                    }
                    await store.herdrChatShown(bot)
                }
                store.refreshSuggestion(for: bot, opened: true)
            }
            .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
                if activeBox?.isActive ?? envHostActive, bot.backend == .herdr, store.launchWorkEnabled { store.herdrChatReturned(bot) }
            }
            .background {
                PooledChatActiveObserver(activeBox: activeBox, envHostActive: envHostActive) { active, isTransition in
                    viewport.setPoolActive(active)
                    selection.setPoolActive(active)
                    if active {
                        let queue = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
                        viewport.syncForPoolReveal(order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: bot.historyRevision, follow: !selection.characters.holdsScroll)
                        UISmokeProbe.renderedChats.insert(bot.id)
                        if isTransition {
                            if bot.backend == .herdr, store.launchWorkEnabled {
                                Task { await store.refreshChatModel(for: bot) }
                                Task { await store.herdrChatShown(bot) }
                            }
                            store.refreshSuggestion(for: bot, opened: true)
                        }
                    } else {
                        actions.dismiss()
                        terminal = nil
                        store.messageHighlight.clear(in: bot.id)
                    }
                }
            }
            .onDisappear { viewport.cancelOpeningExpansion() }
    }
    private func jump(to id: UUID) {
        store.requestScrollTarget(ChatMessageLocation(conversation: bot.id, identity: ChatMessageIdentity(messageID: id), highlight: true))
    }

    /// Under the transcript: whom a reply answers, what waits for the person, and the message box. One group, so
    /// that glass surfaces standing close together are drawn together.
    private func bottomBar(queue: ChatQueuePresentation, requests: [HerdrCreationProposal], hasCommands: Bool) -> some View {
        VStack(spacing: 0) {
            if bot.isReadOnlyArchive {
                jumpToLatest
                Text(bot.retiredBackend.map { "Read-only chat from \($0)." } ?? "Read-only chat from Grok Bot.").font(.system(size: 12)).foregroundStyle(.secondary).padding(14).frame(maxWidth: .infinity)
            } else {
                // What needs the person waits here, above the message box: an agent that asks something in its
                // terminal; and what the main bot asks: new bots (Create or Dismiss), additions to "About you"
                // (Remember or Don't save), and, once, the offer to get to know them.
                VStack(spacing: 8) {
                    if bot.backend == .herdr, store.helperSteeringDrafts[bot.id] != nil {
                        if store.herdrTerminalSession(for: bot) == nil, store.herdrPrompts[bot.id] == nil,
                           store.herdrReadiness[bot.id]?.isBlocked == true {
                            Button("View terminal") { Task { await store.viewHerdrTerminal(for: bot) } }
                                .buttonStyle(.link).font(.caption)
                        }
                        ChatBottomApprovals(bot: bot, server: store.herdrServer(for: bot), hasCommands: hasCommands, viewport: viewport)
                    }
                    if store.createsHerdrBots(bot) {
                        if !bot.messages.isEmpty { HerdrIntroOffer(bot: bot) }
                        HerdrAboutYouCard(bot: bot)
                        if store.helperSteeringDrafts[bot.id] != nil {
                            ChatBottomBotRequests(bot: bot, requests: requests, shown: queue.transcript, viewport: viewport)
                        }
                        HerdrModelChangeCard(manager: bot)
                        HerdrSleepRequestCard(manager: bot)
                    }
                    ChatBottomLiveCards(store: store, bot: bot, terminal: $terminal)
                }.padding(.top, store.createsHerdrBots(bot) || store.herdrPrompts[bot.id] != nil ? 8 : 0).frame(maxWidth: .infinity)
                if let goal = bot.goal, goal.showsStatus {
                    GoalStatusView(bot: bot, goal: goal)
                }
                if bot.sampleProfile != nil, store.helperSteeringDrafts[bot.id] == nil { SampleWalkthroughBar(bot: bot) }
                ChatSummaryFeedback(box: store.herdrPolling.botBox(for: bot.id))
                    .frame(maxWidth: 720)
                if let guidance = store.helperSteeringDrafts[bot.id] {
                    HelperSteeringComposer(draft: guidance, chatID: bot.id, jump: jumpToLatest).id(ObjectIdentifier(guidance))
                } else {
                    ChatComposerHost(relay: relay, bot: bot, initialDraft: initialDraft, viewport: viewport,
                                     jump: jumpToLatest, queue: queue, requests: requests, hasCommands: hasCommands,
                                     hasBlockingOverlay: terminal != nil, hasActiveSelection: { selection.hasActiveSelection })
                }
            }
        }
        .frame(maxWidth: .infinity).glassGroup(spacing: 4)

    }
}

/// Scoped helper-agents and live-checklist cards above the composer, observing only this bot's
/// `HerdrPollingState.BotBox` so helper ticks and streamed live steps never invalidate `ChatView.body`.
private struct ChatBottomLiveCards: View {
    let store: AppStore
    let bot: Bot
    @Binding var terminal: HerdrTerminalTarget?

    var body: some View {
        let box = store.herdrPolling.botBox(for: bot.id)
        let _ = box.helpersRevision
        let helpers = store.herdrHelpers[bot.id]?.inChat ?? []
        let plan = box.livePlan ?? TurnPlan(box.liveSteps)
        let hasCards = (bot.backend == .herdr && !helpers.isEmpty) || plan != nil
        if hasCards {
            VStack(spacing: 8) {
                if bot.backend == .herdr, !helpers.isEmpty {
                    HerdrHelperAgentsCard(helpers: helpers, tint: bot.colours, openTerminal: { helper in
                        terminal = HerdrTerminalTarget(agent: helper.ref, title: "\(bot.name) · \(helper.name)")
                    }, openDetails: { helper in store.open(helper, of: bot) })
                }
                if let plan {
                    LiveChecklistView(plan: plan, tint: bot.colours)
                }
            }
            .padding(.top, store.createsHerdrBots(bot) || store.herdrPrompts[bot.id] != nil ? 0 : 8)
            .frame(maxWidth: .infinity)
        }
    }
}

/// Observes `viewport` solely for the transcript rows list so scrolling/sliding never invalidates `ChatView.body`.
private struct ChatTranscriptRows: View {
    @ObservedObject var relay: StoreRelay
    let bot: Bot
    @ObservedObject var viewport: ChatViewport
    @ObservedObject var messageHighlight: ChatMessageHighlightModel
    let selection: MessageSelection
    let proxy: ScrollViewProxy
    let queue: ChatQueuePresentation
    let requests: [HerdrCreationProposal]
    let historyExpanded: Bool
    let findMatches: ChatFindMatches
    let onJump: (UUID) -> Void

    private var store: AppStore { relay.store }

    private func author(of message: ChatMessage) -> Bot? {
        if bot.sampleProfile != nil, let authorID = message.authorID, message.role == .assistant,
           let author = store.bots.first(where: { $0.id == authorID && $0.sampleProfile != nil }) { return author }
        return nil
    }

    var body: some View {
        let shown = queue.transcript
        let current = findMatches.current
        let matchesByRow = Dictionary(grouping: findMatches.matches, by: \.row)
        let page = shown[viewport.mountedRange.clamped(to: 0..<shown.count)]
        let (inlineRequests, _) = ChatView.splitRequests(requests, page: page)
        Group {
            if !viewport.hasMountedEarlier, !viewport.hasEarlier, (bot.grokHistoryCount > 0 || viewport.archivePage != nil) {
                GrokHistoryView(bot: bot, expanded: historyExpanded, page: viewport.archivePage, showPage: viewport.showArchive)
                    .id(viewport.archivePage == nil ? 0 : viewport.revision)
            }
            if bot.messages.isEmpty && bot.grokHistoryCount == 0 { ChatWelcome(bot: bot) }
            if bot.showsReleaseNotesExample && !bot.isDemo && bot.backend == .herdr {
                FirstTaskChoices(entry: store.drafts.entry(for: bot.id), intake: store.attachmentIntake(for: bot.id),
                                 server: store.herdrServer(for: bot)) { store.draftFirstTask($0, for: bot) }
            } else if bot.showsReleaseNotesExample {
                ReleaseNotesExampleButton(entry: store.drafts.entry(for: bot.id)) {
                    store.drafts.set(ReleaseNotesExample.prompt, for: bot.id)
                    store.composerFocus = bot.id
                }
            }
            let answers = ChatView.answerMap(cached: queue.answerByQuestionID, tail: shown.suffix(4))
            let awaitingAnswerIDs = queue.awaitingAnswerIDs
            let pageCoalescing = OutgoingBubbleCoalescer.project(page: page, from: queue.coalescing)
            if viewport.hasEarlier { HistoryPageButton(earlier: true, action: viewport.earlier) }
            let lastShownIndex = shown.isEmpty ? nil : shown.count - 1
            let botID = bot.id
            let botName = bot.name
            ForEach(Array(zip(page.indices, page)), id: \.1.id) { index, message in
                if !pageCoalescing.hiddenIDs.contains(message.id) {
                    let followers = pageCoalescing.followersByLeadID[message.id] ?? []
                    let groupIDs = followers.isEmpty ? [message.id] : [message.id] + followers.map(\.id)
                    let effectiveLastShown = index == lastShownIndex
                        || (lastShownIndex.map { shown[$0].id }.map { lastID in followers.contains { $0.id == lastID } } == true)
                    let groupAnswerMessage: ChatMessage? = message.role == .user
                        ? (answers[message.id] ?? followers.compactMap { answers[$0.id] }.first)
                        : nil
                    let leadReceiptAnswer = message.role == .user
                        ? (queue.receiptAnswerByQuestionID[message.id] ?? answers[message.id])
                        : nil
                    let groupReceiptAnswers: [ChatMessage] = followers.compactMap {
                        queue.receiptAnswerByQuestionID[$0.id] ?? answers[$0.id]
                    }
                    let groupHasFollowingReply = pageCoalescing.hasFollowingAssistantReplyByID.contains(message.id)
                        || followers.contains { pageCoalescing.hasFollowingAssistantReplyByID.contains($0.id) }
                    let groupHighlighted = groupIDs.contains { messageHighlight.isHighlighted($0, in: botID) }
                    let groupProposals = followers.isEmpty
                        ? (inlineRequests[message.id] ?? [])
                        : groupIDs.flatMap { inlineRequests[$0] ?? [] }
                    let groupAwaiting = awaitingAnswerIDs.contains(message.id)
                        || followers.contains { awaitingAnswerIDs.contains($0.id) }
                    let groupFindMatchesByID: [UUID: [ChatFindMatches.Match]] = followers.isEmpty ? [:] : Dictionary(
                        uniqueKeysWithValues: groupIDs.compactMap { id in matchesByRow[id].map { (id, $0) } }
                    )
                    let hasActiveFindMatch = current.map { groupIDs.contains($0.row) } == true
                    MessageRowView(message: message, repliedMessage: message.replyToID.flatMap { id in queue.byID[id] },
                                   answerMessage: groupAnswerMessage,
                                   receiptAnswerMessage: leadReceiptAnswer,
                                   isAfterLatestReply: groupAwaiting,
                                   onJump: onJump,
                                   isHighlighted: groupHighlighted,
                                   actionTarget: .bot(botID: botID), reply: { store.replyTo = message }, author: author(of: message),
                                   reviewBot: bot, proposals: groupProposals,
                                   isLastShown: effectiveLastShown,
                                   botName: botName,
                                   coalescedMessages: followers,
                                   coalescedAnswerMessages: groupReceiptAnswers,
                                   hasFollowingAssistantReply: groupHasFollowingReply,
                                   coalescedFindMatchesByID: groupFindMatchesByID,
                                   currentFindMatch: followers.isEmpty ? nil : current)
                        .equatable()
                        .id(message.id)
                        .chatRow(message.id)
                        .selectableMessage(message.id, coalescedIDs: followers.map(\.id), in: selection)
                        .chatFindRow(message.id,
                                     matches: followers.isEmpty ? matchesByRow[message.id] : nil,
                                     current: current,
                                     deferText: !hasActiveFindMatch && viewport.isTextViewDeferred(at: index, id: message.id, lastShownIndex: lastShownIndex))
                }
            }
            if viewport.hasLater { HistoryPageButton(earlier: false, action: viewport.later) }
            if !viewport.hasLater { AfterFirstAnswer(bot: bot) }
            if bot.backend == .herdr, !bot.isReadOnlyArchive, !viewport.hasLater, !viewport.hasMountedLater, viewport.mountedRange.upperBound >= shown.count {
                HerdrChatApprovals(bot: bot, server: store.herdrServer(for: bot), inTranscript: true)
                    .padding(.horizontal, 16)
            }
        }
        .task(id: ChatViewport.PositionKey(id: bot.id, revision: viewport.revision)) {
            await viewport.position(proxy: proxy)
            guard !Task.isCancelled, let current else { return }
            selection.characters.revealFindMatch(current)
        }
    }
}

/// Observes `viewport.hasLater` locally inside `bottomBar`.
private struct ChatBottomApprovals: View {
    let bot: Bot
    let server: HerdrServer
    let hasCommands: Bool
    @ObservedObject var viewport: ChatViewport

    var body: some View {
        if viewport.hasLater || viewport.hasMountedLater {
            HerdrChatApprovals(bot: bot, server: server).id(bot.id.uuidString + server.id + server.address)
        } else if !hasCommands {
            HerdrPromptCard(bot: bot)
        }
    }
}

/// Splits off-page bot creation requests without subscribing `ChatView.body` to `viewport.mountedRange`.
private struct ChatBottomBotRequests: View {
    let bot: Bot
    let requests: [HerdrCreationProposal]
    let shown: [ChatMessage]
    @ObservedObject var viewport: ChatViewport

    var body: some View {
        if !requests.isEmpty {
            let page = shown[viewport.mountedRange.clamped(to: 0..<shown.count)]
            let (_, otherRequests) = ChatView.splitRequests(requests, page: page)
            HerdrBotRequestCard(manager: bot, proposals: otherRequests)
        }
    }
}

private struct ReleaseNotesExampleButton: View {
    @ObservedObject var entry: ComposerDrafts.Entry
    let activate: () -> Void

    var body: some View {
        if entry.text.isEmpty {
            Button("Draft release notes", action: activate)
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .help("Edit the example changes or send them as written.")
        }
    }
}

/// Hosts composer text, attachments, and focus state in an isolated subtree so typing keystrokes or
/// clearing `composerFocus` never invalidates the enclosing transcript rows.
private struct ChatComposerHost: View {
    @ObservedObject var relay: StoreRelay
    let bot: Bot
    @ObservedObject var viewport: ChatViewport
    let jump: JumpToLatestButton
    let queue: ChatQueuePresentation
    let requests: [HerdrCreationProposal]
    let hasCommands: Bool
    let hasBlockingOverlay: Bool
    let hasActiveSelection: () -> Bool
    @State private var draft: String
    @State private var activeBotID: UUID
    @State private var wantsFocus = false
    @State private var focusRequestID: UInt64 = 0

    private var store: AppStore { relay.store }
    private var intake: AttachmentIntake { store.attachmentIntake(for: bot.id) }

    init(relay: StoreRelay, bot: Bot, initialDraft: String, viewport: ChatViewport, jump: JumpToLatestButton,
         queue: ChatQueuePresentation, requests: [HerdrCreationProposal], hasCommands: Bool,
         hasBlockingOverlay: Bool, hasActiveSelection: @escaping () -> Bool) {
        self.relay = relay
        self.bot = bot
        self.viewport = viewport
        self.jump = jump
        self.queue = queue
        self.requests = requests
        self.hasCommands = hasCommands
        self.hasBlockingOverlay = hasBlockingOverlay
        self.hasActiveSelection = hasActiveSelection
        _draft = State(initialValue: initialDraft)
        _activeBotID = State(initialValue: bot.id)
    }

    var body: some View {
        VStack(spacing: 0) {
            if !bot.isReadOnlyArchive { ChatBotStand(store: store, bot: bot, typing: !draft.isEmpty).modifier(ReadingInset()) }
            messageBox
        }
    }

    private var messageBox: some View {
        AttachmentComposer(intake: intake, content: composer)
        .background(ComposerFocusListener(chatID: bot.id, signal: store.composerFocusSignal) {
            wantsFocus = true
            focusRequestID &+= 1
        })
        .onChange(of: bot.id) { _, next in
            activeBotID = next
            let nextDraft = store.drafts.text(for: next)
            if draft != nextDraft { draft = nextDraft }
            if store.composerFocusSignal.target == next {
                wantsFocus = true
                focusRequestID &+= 1
            } else {
                wantsFocus = false
            }
            takePendingAttachment()
            takePendingInsertion()
            takePendingQueuedEdit()
        }
        .onChange(of: draft) { _, value in
            guard activeBotID == bot.id else { return }
            store.drafts.set(value, for: bot.id)
            if store.turns.bursts[bot.id] != nil {
                let hasInput = !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !intake.items.isEmpty || intake.isReading
                store.noteComposerTyping(bot, hasDraft: hasInput)
            }
        }
        .onReceive(store.drafts.$texts.dropFirst()) { texts in
            let stored = texts[bot.id] ?? ""
            if draft != stored { draft = stored }
        }
        .onReceive(intake.$items.dropFirst()) { items in
            guard store.turns.bursts[bot.id] != nil else { return }
            let hasInput = !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !items.isEmpty || intake.isReading
            store.noteComposerTyping(bot, hasDraft: hasInput)
        }
        .onReceive(intake.$reading.dropFirst()) { reading in
            guard store.turns.bursts[bot.id] != nil else { return }
            let hasInput = !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !intake.items.isEmpty || !reading.isEmpty
            store.noteComposerTyping(bot, hasDraft: hasInput)
        }
        .onChange(of: store.pendingComposerAttachment) { _, _ in takePendingAttachment() }
        .onChange(of: store.pendingComposerInsertion) { _, _ in takePendingInsertion() }
        .onChange(of: store.pendingQueuedSendEdit) { _, _ in takePendingQueuedEdit() }
        .onAppear {
            takePendingAttachment()
            takePendingInsertion()
            takePendingQueuedEdit()
            if store.composerFocusSignal.target == bot.id {
                wantsFocus = true
                focusRequestID &+= 1
            }
        }
    }

    private func composer(attachments: Binding<[ChatAttachment]>) -> ComposerView {
        let decision = pendingDecision
        let notice = store.herdrComposerNotice(for: bot)
        let reply = store.draftReplyIDs[bot.id].flatMap { queue.byID[$0] }
        let dock = ChatComposerDock(queue: queue, decision: decision)
        let session = !store.isStreaming(in: bot) && store.usesWorkspaceQueue(bot) && !store.herdrWaits(bot).waits
            ? store.herdrPresence(for: bot)?.steerableSession : nil
        return ComposerView(text: $draft, attachments: attachments, jump: jump, isStreaming: store.isStreaming(in: bot) || session != nil, canStop: store.canStop(in: bot), isStopping: store.isStopping(bot), canSteer: store.canSteer(in: bot) || session != nil, awaitingSteer: store.turn(in: bot)?.awaitingSteerCapability == true, hint: store.steerHint ?? store.herdrFirstReplyHint(for: bot),
                     send: { send(steerSession: session) }, stop: {
                         UIClickDiagnostics.shared.recordUIAction(action: "stop_turn", source: "composer_stop", botID: bot.id, botName: bot.name)
                         store.stop(bot)
                     },
                     queueFollowUp: bot.backend == .herdr ? { send(queueFollowUp: true) } : nil,
                     workspaceQueued: store.isWorkspaceQueued(in: bot) || session != nil,
                     deliveryNotice: notice,
                     dismissDeliveryNotice: store.canDismissHerdrDeliveryNotice(for: bot) ? { store.dismissHerdrDeliveryNotice(for: bot) } : nil,
                     openDeliveryTerminal: decision == nil ? openDeliveryTerminal : nil,
                     dock: dock,
                     replyPreview: reply.map { "Replying to \($0.role == .user ? "you" : bot.name): \(store.displayLine($0))" },
                     clearReply: { store.draftReplyIDs[bot.id] = nil },
                     hasQueuedChain: store.hasWaitingTurn(in: bot) || store.hasHeldBurst(in: bot),
                     hasBlockingOverlay: hasBlockingOverlay,
                     hasActiveSelection: hasActiveSelection,
                     cancelChain: {
                         UIClickDiagnostics.shared.recordUIAction(action: "cancel_chain", source: "composer_cancel_chain", botID: bot.id, botName: bot.name)
                         return store.cancelMessageChain(in: bot)
                     },
                     attach: attach, pasteImage: { data, name in if let item = store.prepareAttachment(imageData: data, name: name) { intake.items.append(item) } },
                     reading: intake.reading, cancelReading: intake.cancel, removeAttachment: { intake.remove($0, store: store) },
                     mentionMembers: store.directMentionMembers,
                     todoMentionItems: draft.contains("#") ? store.todoMentionItems(for: bot) : [],
                     onTodoMentionTrigger: {
                         guard bot.backend == .herdr else { return }
                         let server = store.herdrServer(for: bot)
                         if store.fleetTodosByServer[server.id] == nil,
                            !store.fleetTodosUnsupported.contains(server.id),
                            store.fleetTodosErrors[server.id] == nil {
                             Task { await store.refreshFleetTodos(for: server) }
                         }
                     },
                     isGroupChat: false,
                     manageActions: store.createsHerdrBots(bot) ? [.newBot, .getToKnowMe] : [],
                     manage: { action in if let updated = action.insertingRequest(in: draft) { draft = updated } else if store.startHerdrIntro(for: bot, again: true) { store.chatScroll.personSent(bot.id) } },
                     wantsFocus: wantsFocus,
                     focusRequestID: focusRequestID,
                     tookFocus: {
                         wantsFocus = false
                         if store.composerFocusSignal.target == bot.id { store.composerFocus = nil }
                     },
                     recipient: bot.name,
                     offersGoal: bot.offersChatGoal, suggestion: store.suggestion(for: bot), sampleChat: bot.sampleProfile != nil,
                     makeSampleScreenshot: bot.sampleProfile == nil ? nil : {
                         SampleScreenshot.png.flatMap { store.prepareAttachment(imageData: $0, name: SampleScreenshot.name) }
                     },
                     goalCommand: { command in
                         let notice = store.handleGoalCommand(command, in: bot, attachments: intake.items)
                         if case .start = command, notice == nil { intake.items = []; store.replyTo = nil }
                         if notice == nil { store.chatScroll.personSent(bot.id) }
                         return notice
                     },
                     voiceMemo: store.meetingRecorder.voiceMemo,
                     voiceMemoTargetBotID: bot.id,
                     onDeliverVoiceMemo: { result in
                         Task { @MainActor in
                             _ = await store.deliverVoiceMemo(result, to: bot, recorder: store.meetingRecorder)
                         }
                     },
                     voiceMessage: store.voiceMessage,
                     voiceMessageTarget: .bot(bot.id),
                     voiceMessageTargetName: { store.voiceMessageTargetName(for: $0) },
                     statusBar: composerStatusBar)
    }

    private var composerStatusBar: AnyView? {
        guard bot.sampleProfile != nil || (bot.backend == .herdr && !bot.isReadOnlyArchive) else { return nil }
        return AnyView(ComposerModelQuotaBar(store: store, bot: bot).id(bot.id))
    }

    private var openDeliveryTerminal: (() -> Void)? {
        let reply = store.turn(in: bot)?.assistant ?? bot.messages.last { $0.role == .assistant }
        guard reply?.turnState != .finished,
              reply?.metadata[HerdrMessageDelivery.runtimeWarningKey] != nil,
              store.herdrTerminalSession(for: bot) != nil else { return nil }
        return { Task { await store.viewHerdrTerminal(for: bot) } }
    }

    private var pendingDecision: ChatComposerDecision? {
        guard bot.backend == .herdr else { return nil }
        let page = queue.transcript[viewport.mountedRange.clamped(to: 0..<queue.transcript.count)]
        let (_, offPageRequests) = ChatView.splitRequests(requests, page: page)
        let prompt = store.herdrPrompt(for: bot, in: nil)
        let blocked = store.herdrReadiness[bot.id]?.isBlocked == true
        let deliveryBlocked = store.herdrWaits(bot).waits
        let offPageApproval = hasCommands && (viewport.hasLater || viewport.hasMountedLater
                                              || viewport.mountedRange.upperBound < queue.transcript.count)
        if hasCommands, !offPageApproval, prompt == nil, offPageRequests.isEmpty {
            return ChatComposerDecision(summary: "A command is waiting for approval", deliveryBlocked: deliveryBlocked,
                                        actionTitle: "Show approval", action: viewport.latest)
        }
        if hasCommands || prompt != nil || !offPageRequests.isEmpty {
            let refresh: (() async -> Void)?
            if prompt != nil, store.launchWorkEnabled {
                refresh = { await store.refreshHerdrPrompt(for: bot) }
            } else {
                refresh = nil
            }
            return ChatComposerDecision(
                summary: hasCommands ? "A command is waiting for approval" : prompt?.title ?? "A bot creation request is waiting",
                deliveryBlocked: deliveryBlocked,
                refreshPromptSince: prompt?.since,
                refreshPrompt: refresh,
                details: AnyView(VStack(spacing: 6) {
                    if offPageApproval {
                        HerdrChatApprovals(bot: bot, server: store.herdrServer(for: bot))
                    } else if hasCommands {
                        Button("Show approval", action: viewport.latest)
                    }
                    if prompt != nil { HerdrPromptCard(bot: bot, refreshesPrompt: false) }
                    if !offPageRequests.isEmpty {
                        HerdrBotRequestCard(manager: bot, proposals: offPageRequests)
                    }
                })
            )
        }
        if blocked {
            return ChatComposerDecision(summary: "The workspace terminal is waiting", deliveryBlocked: deliveryBlocked,
                                        actionTitle: "Open terminal",
                                        action: { Task { await store.viewHerdrTerminal(for: bot) } })
        }
        return nil
    }

    private var canUseQueuedDraft: Bool {
        draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && intake.items.isEmpty
            && !intake.isReading && store.draftReplyIDs[bot.id] == nil
    }

    private func takePendingQueuedEdit() {
        guard let pending = store.pendingQueuedSendEdit, pending.botID == bot.id else { return }
        store.pendingQueuedSendEdit = nil
        guard canUseQueuedDraft,
              let claim = store.turns.nextMessages.first(where: { $0.id == pending.claimID && $0.conversation === bot }),
              let items = store.takeQueuedSendForEditing(claim) else { return }
        intake.items = items
        store.draftReplyIDs[bot.id] = claim.bubble.replyToID
        store.drafts.set(claim.bubble.content, for: bot.id)
        draft = claim.bubble.content
        store.composerFocus = bot.id
    }

    /// Media tab -> Attach puts a saved document into this chat's composer.
    private func takePendingAttachment() {
        guard let pending = store.pendingComposerAttachment, pending.botID == bot.id else { return }
        intake.items.append(pending.attachment); store.pendingComposerAttachment = nil
    }
    /// Right-panel Todos -> `#` puts a todo mention into this chat's composer and focuses it.
    private func takePendingInsertion() {
        guard let pending = store.pendingComposerInsertion, pending.conversationID == bot.id else { return }
        draft = TodoMention.insert(pending.text, into: draft)
        store.pendingComposerInsertion = nil
        store.composerFocus = bot.id
    }
    private func attach(_ urls: [URL]) {
        UIClickDiagnostics.shared.recordUIAction(action: "attach_files", source: "chat_composer", botID: bot.id, botName: bot.name, details: ["count": String(urls.count)])
        intake.attach(urls, store: store)
    }
    private func send(queueFollowUp: Bool = false, steerSession: WorkspaceSteerTarget? = nil) {
        guard store.openConversation === bot else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "composer_send",
                source: "chat_composer",
                reason: "open_conversation_mismatch",
                botID: bot.id,
                botName: bot.name,
                details: ["open_conversation": store.openConversation?.id.uuidString ?? "nil"]
            )
            return
        }
        let value = draft, items = intake.items
        // Enter on an empty composer sends the lines held from a quick burst at once.
        if value.isEmpty, items.isEmpty, store.turns.bursts[bot.id] != nil || store.turns.pendingFlushes[bot.id] != nil {
            UIClickDiagnostics.shared.recordUIAction(action: "flush_burst", source: "chat_composer", botID: bot.id, botName: bot.name)
            store.flushBurst(for: bot, settle: true); return
        }
        guard !intake.isReading else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "composer_send",
                source: "chat_composer",
                reason: "attachments_still_reading",
                botID: bot.id,
                botName: bot.name
            )
            return
        }
        guard !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !items.isEmpty else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "composer_send",
                source: "chat_composer",
                reason: "empty_draft",
                botID: bot.id,
                botName: bot.name
            )
            return
        }
        // The bubble shows at once. Whether the server takes files is checked by the turn itself, which reads the
        // workspace anyway (`HerdrClient.deliver`), and a refusal shows on the message's row.
        submit(value, items: items, queueFollowUp: queueFollowUp, steerSession: steerSession)
    }

    private func submit(_ value: String, items: [ChatAttachment], queueFollowUp: Bool, steerSession: WorkspaceSteerTarget? = nil) {
        viewport.latest() // Sending always returns to the newest, wherever the person was reading.
        // Clear immediately on submit (WhatsApp-style), restoring only if send fails and no newer draft was typed.
        let accepted = ComposerSendCoordinator.submit(
            text: value,
            attachments: items,
            clear: {
                draft = ""
                intake.items = []
                store.drafts.set("", for: bot.id)
            },
            dispatch: { text, attachments in
                MessageFlights.following(newest: { bot.messages.last { $0.role == .user }?.id }) {
                    store.send(text: text, attachments: attachments, queueFollowUp: queueFollowUp, steerSession: steerSession)
                }
            },
            restore: { text, attachments in
                ComposerSendCoordinator.restoreIfEmpty(text: text, attachments: attachments, into: &draft, attachments: &intake.items)
                if !draft.isEmpty { store.drafts.set(draft, for: bot.id) }
            }
        )
        if accepted {
            UIClickDiagnostics.shared.recordUIAction(
                action: "composer_send",
                source: "chat_composer",
                botID: bot.id,
                botName: bot.name,
                details: ["attachments": String(items.count)]
            )
        } else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "composer_send",
                source: "chat_composer",
                reason: "store_send_rejected",
                botID: bot.id,
                botName: bot.name
            )
        }
    }
}

private struct PooledChatActiveObserver: View {
    let activeBox: PooledHostActiveBox?
    let envHostActive: Bool
    let onChange: (Bool, Bool) -> Void

    var body: some View {
        let active = activeBox?.isActive ?? envHostActive
        Color.clear.onChange(of: active, initial: true) { old, next in
            onChange(next, old != next)
        }
    }
}

// Keep presentations and usage observation local to the selected bot. Replacing
// this view also isolates late model-check completions from the next chat.
private struct ChatActionsMenu: View {
    @Environment(\.openWindow) private var openWindow
    let store: AppStore
    let bot: Bot
    let session: HerdrClient.AgentRef?
    @Binding var terminal: HerdrTerminalTarget?
    @ObservedObject var usageEntry: BotUsageEntry
    @State private var modelFailure: String?
    @State private var showingContext = false

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        let _ = store.herdrPolling.botBox(for: bot.id).presenceRevision
        let usage = usageEntry.usage ?? store.herdrPresence(for: bot)?.usage
        let context = ComposerContextUsageReading(usage: usage)
        return HoverButtonSurface { hovered in
            Menu {
                if let profile = bot.sampleProfile {
                    Menu("Model") {
                        ForEach(profile.models, id: \.self) { model in
                            Button(model) { store.selectSampleModel(model, for: bot) }
                        }
                    }
                } else if bot.backend == .herdr, !bot.isReadOnlyArchive {
                    ChatModelButton(store: store, bot: bot, failure: $modelFailure)
                    if let reading = context {
                        Button("Context · \(reading.percent)%") { showingContext = true }
                            .help(HoverHelp.contextWindow(percent: reading.percent, used: reading.contextTokens, window: reading.windowTokens))
                            .accessibilityIdentifier("composer.contextUsage")
                    }
                    if let cost = usage?.estimatedCost { Text("Estimated cost · \(cost)") }
                }
                if store.offersMissions(bot) {
                    Button("Mission…", systemImage: "flag") { openMission() }
                        .accessibilityIdentifier("chat.bot.mission")
                }
                Button(SimpleCopy.changeNameOrAvatar, systemImage: "pencil") { editBot() }
                    .accessibilityIdentifier("chat.bot.editInMenu")
                if let session {
                    let server = store.herdrServer(for: bot)
                    let target = LiveTerminal(agent: session, title: bot.name)
                    let hasTerminal = store.herdrPresence(for: bot)?.hasTerminal != false
                    Divider()
                    Button(hasTerminal ? "Preview Live Output" : "Session Activity", systemImage: "sidebar.right") {
                        store.previewInInspector(.init(server: server, target: target))
                    }
                    .accessibilityIdentifier("chat.terminal")
                    if hasTerminal {
                        Button("Open Interactive Terminal…", systemImage: "terminal") {
                            terminal = HerdrTerminalTarget(agent: session)
                        }
                    }
                    Button("Pop Out Floating Window", systemImage: "pip.enter") {
                        openWindow(value: TerminalBrowserRequest(server: server, target: target, floating: true))
                    }
                    Button("All Fleet Terminals…", systemImage: "macwindow.on.rectangle") {
                        openWindow(value: TerminalBrowserRequest(server: server))
                    }
                }
            } label: {
                Image(systemName: "ellipsis.circle")
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(hovered ? .primary : .secondary)
                    .frame(width: 28, height: 28)
                    .background(hovered ? Color.primary.opacity(0.055) : Color.clear, in: shape)
                    .contentShape(shape)
            }
            .menuStyle(.button).buttonStyle(.plain)
            .menuIndicator(.hidden)
            .frame(width: 28, height: 28)
            .help("More actions")
            .accessibilityLabel("More actions")
            .accessibilityIdentifier("chat.actions")
            .accessibilityValue(store.liveMission(for: bot) != nil ? "Active" : "")
            .accessibilityActions {
                if bot.backend == .herdr, !bot.isReadOnlyArchive, bot.sampleProfile == nil {
                    Button("Model settings…") { store.openInfoTab(.model) }
                    if let context {
                        Button("Context window usage · \(context.percent)%") { showingContext = true }
                    }
                }
                if store.offersMissions(bot) { Button("Mission…") { openMission() } }
                Button(SimpleCopy.changeNameOrAvatar) { editBot() }
                if let session {
                    Button("Preview Live Output") {
                        store.previewInInspector(.init(server: store.herdrServer(for: bot),
                                                       target: LiveTerminal(agent: session, title: bot.name)))
                    }
                }
            }
            .alert("Couldn’t switch model", isPresented: Binding(get: { modelFailure != nil }, set: { if !$0 { modelFailure = nil } })) {
                Button("OK") { modelFailure = nil }
            } message: { Text(modelFailure ?? "") }
            .chromeProbe("chat_actions")
            .popover(isPresented: $showingContext) {
                ComposerContextUsage(store: store, bot: bot, usageEntry: usageEntry)
            }
        }
    }

    private func editBot() { store.editFromChatHeader(bot, source: "chat_header_menu") }

    private func openMission() {
        UIClickDiagnostics.shared.recordUIAction(action: "open_mission_editor", source: "chat_header_mission", botID: bot.id, botName: bot.name)
        store.missionEditor = MissionEditorRequest(bot: bot.id)
    }
}
