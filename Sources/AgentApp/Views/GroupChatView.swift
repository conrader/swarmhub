import SwiftUI

/// A group's shared thread: the user's messages and each member's replies under its own avatar.
struct GroupChatView: View {
    @Environment(\.workspaceApprovals) private var approvalInboxes
    @EnvironmentObject private var store: AppStore; @ObservedObject var group: GroupChat
    @State private var draft: String; private var intake: AttachmentIntake { store.attachmentIntake(for: group.id) }
    @StateObject private var viewportBox = ChatViewportBox()
    private var viewport: ChatViewport { viewportBox.viewport }
    private struct ScrollRevealKey: Equatable {
        let groupID: UUID
        let target: ChatMessageLocation?
        let nonce: UInt64
    }

    @State private var selection = MessageSelection()
    private var transcriptActions = ChatTranscriptActions()
    @State private var composerWantsFocus = false
    @Environment(\.grokHistoryExpanded) private var historyExpanded

    init(group: GroupChat, initialDraft: String = "") {
        self.group = group
        _draft = State(initialValue: initialDraft)
    }

    private var jumpToLatest: JumpToLatestButton {
        JumpToLatestButton(scroll: store.chatScroll, conversationID: group.id, viewport: viewport, action: viewport.latest)
    }

    var body: some View {
        let queue = group.transcriptCache.projection(group.messages, revision: group.historyRevision)
        let members = store.members(of: group), shown = queue.transcript
        let _ = viewport.show(group.id, order: queue.order, model: store.chatScroll, rows: shown)
        let commands = members.map { store.approvals(for: $0, in: group, inboxes: approvalInboxes) }
        let appStore = store, groupName = group.name
        let _ = selection.show(rows: shown, order: queue.order, conversation: group.id, body: appStore.transcriptBody) { appStore.copiedMessage($0, botName: groupName) }
        let actions = transcriptActions
        let chatViewport = viewport
        let _ = (selection.onChatKey = { [weak selection] event, window in
            guard let selection else { return false }
            return actions.handleKey(event, window: window, selection: selection, viewport: chatViewport)
        })
        let _ = selection.configureQuote(in: group.id, store: store)
        VStack(spacing: 0) {
            HStack(spacing: 11) {
                ShowSidebarItem()
                GroupAvatarStack(group: group, members: members, size: 28, halo: AppColor.chat, probe: "group_header:\(group.id)")
                Text(group.name).font(.system(size: 15, weight: .semibold)).lineLimit(1)
                Text(members.isEmpty ? "No bots yet" : AppStore.botCount(members.count))
                    .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                Spacer(minLength: 2)
                HStack(spacing: 8) {
                    if let bot = members.first(where: { $0.backend == .herdr }) {
                        ChatTerminalMenuButton(
                            server: store.herdrServer(for: bot),
                            groupID: group.id,
                            label: "Terminals"
                        )
                    }
                    ShowDetailsItem()
                }
            }.padding(.horizontal, ChromeMetrics.headerPadding).frame(height: 54).windowDragStrip(probe: "chat_header").background(AppColor.chat)
            Rectangle().fill(AppColor.separator).frame(height: 0.5)
            // Isolate ScrollView from VStack's sizeThatFits probes so StackLayout gives it the exact remaining frame.
            Color.clear.overlay {
                ScrollViewReader { proxy in
                let _ = viewport.attach(proxy)
                ScrollView {
                    VStack(spacing: 0) {
                        ChatTopMarker()
                        GroupTranscriptRows(
                            group: group,
                            members: members,
                            viewport: viewport,
                            messageHighlight: store.messageHighlight,
                            selection: selection,
                            proxy: proxy,
                            shown: shown,
                            historyExpanded: historyExpanded,
                            findMatches: actions.matches
                        )
                        ChatBottomMarker()
                    }.frame(maxWidth: ReadingMetrics.width).frame(maxWidth: .infinity).trackChatContent(viewport, follow: { !selection.characters.holdsScroll }).messageSelectionContent(selection)
                }.frame(maxWidth: .infinity, maxHeight: .infinity).id(group.id).background(AppColor.chat)
                // ⌘/⇧-click picks rows, ⌘C copies them; another group starts with none picked.
                .messageSelection(selection, viewport: viewport).onChange(of: group.id) { _, _ in selection.clear() }
                .task(id: ScrollRevealKey(groupID: group.id, target: store.scrollTarget, nonce: store.scrollTargetNonce)) {
                    await viewport.reveal(store.scrollTarget, in: store)
                }
                .onChange(of: shown.last?.content) { _, _ in if !selection.characters.holdsScroll { viewport.grew(proxy: proxy) } }
                .background {
                    if let streamingTail = shown.last, streamingTail.isStreaming {
                        StreamingTailScrollFollower(
                            message: streamingTail,
                            isActive: true,
                            canFollow: { !selection.characters.holdsScroll },
                            viewport: viewport,
                            proxy: proxy
                        )
                    }
                }
                .onChange(of: commands) { _, _ in if !selection.characters.holdsScroll { viewport.grew(proxy: proxy) } }
                .onChange(of: shown.count) { old, new in viewport.arrived(new - old, follow: !selection.characters.holdsScroll) }
                .onDisappear { viewport.cancelOpeningExpansion() }
                }
            }
            .overlay(alignment: .topTrailing) {
                actions.bar(rows: shown, revision: group.historyRevision, store: store, viewport: viewport)
            }
            VStack(spacing: 0) {
                reviewTray(members)
                if let guidance = store.helperSteeringDrafts[group.id] {
                    HelperSteeringComposer(draft: guidance, chatID: group.id, jump: jumpToLatest).id(ObjectIdentifier(guidance))
                } else {
                    mentionFeedback.font(.callout).padding(.horizontal)
                    AttachmentComposer(intake: intake) { attachments in
                     let reply = store.replyTo
                     ComposerView(text: $draft, attachments: attachments, jump: jumpToLatest, isStreaming: store.isStreaming(in: group), canStop: store.canStop(in: group), canSteer: store.canSteer(in: group), hint: store.steerHint,
                                 send: { send() }, stop: { store.stop(group) },
                                 dock: ChatComposerDock(queue: queue, decision: nil),
                                 replyPreview: reply.map { "Replying to \(authorName($0)): \(store.displayLine($0))" },
                                 clearReply: { store.replyTo = nil },
                                 hasQueuedChain: store.hasWaitingTurn(in: group),
                                 hasActiveSelection: { selection.hasActiveSelection },
                                 cancelChain: { store.cancelMessageChain(in: group) },
                                 attach: { intake.attach($0, store: store) },
                                 pasteImage: { data, name in if let item = store.prepareAttachment(imageData: data, name: name) { intake.items.append(item) } },
                                 reading: intake.reading, cancelReading: intake.cancel, removeAttachment: { intake.remove($0, store: store) },
                                 mentionMembers: GroupRouting.mentionable(store.routingMembers(of: group)),
                                 todoMentionItems: draft.contains("#") ? store.todoMentionItems(for: group) : [],
                                 onTodoMentionTrigger: { refreshMissingGroupTodos() },
                                 isGroupChat: true,
                                 wantsFocus: composerWantsFocus,
                                 tookFocus: {
                                     composerWantsFocus = false
                                     if store.composerFocusSignal.target == group.id { store.composerFocus = nil }
                                 },
                                 recipient: group.name,
                                 goalCommand: { store.handleGoalCommand($0, in: group) },
                                 voiceMemo: store.meetingRecorder.voiceMemo,
                                 voiceMemoTargetBotID: group.id,
                                 onDeliverVoiceMemo: { result in
                                     Task { @MainActor in
                                         _ = await store.deliverVoiceMemo(result, to: group, recorder: store.meetingRecorder)
                                     }
                                 },
                                 voiceMessage: store.voiceMessage,
                                 voiceMessageTarget: .group(group.id),
                                 voiceMessageTargetName: { store.voiceMessageTargetName(for: $0) })
                    }
                }
            }
            .frame(maxWidth: .infinity).glassGroup(spacing: 4).background(AppColor.chat).layoutPriority(1)
        }.background(AppColor.chat)
            .environment(\.appStoreRef, store.storeRef)
            .environment(\.chatChoiceKeys, actions.choiceKeys)
            .onChange(of: group.id) { _, _ in actions.dismiss() }
            .background(ComposerFocusListener(chatID: group.id, signal: store.composerFocusSignal) { composerWantsFocus = true })
            .dropDestination(for: URL.self) { urls, _ in
                let files = urls.filter(\.isFileURL)
                guard !files.isEmpty else { return false }
                intake.attach(files, store: store); return true
            }
            .onChange(of: draft) { _, value in store.drafts.set(value, for: group.id) }
            .onReceive(store.drafts.$texts.dropFirst()) { texts in
                let stored = texts[group.id] ?? ""
                if draft != stored { draft = stored }
            }
            .onChange(of: store.pendingComposerInsertion) { _, _ in takePendingInsertion() }
            .onAppear { takePendingInsertion() }
            .task(id: group.id) {
                guard store.launchWorkEnabled else { return }
                refreshMissingGroupTodos()
            }
    }

    private func refreshMissingGroupTodos() {
        var seen: Set<String> = []
        let servers = store.members(of: group)
            .filter { $0.backend == .herdr }
            .map { store.herdrServer(for: $0) }
            .filter { seen.insert($0.id).inserted }
        for server in servers where store.fleetTodosByServer[server.id] == nil
            && !store.fleetTodosUnsupported.contains(server.id)
            && store.fleetTodosErrors[server.id] == nil {
            Task { await store.refreshFleetTodos(for: server) }
        }
    }

    private func takePendingInsertion() {
        guard let pending = store.pendingComposerInsertion, pending.conversationID == group.id else { return }
        draft = TodoMention.insert(pending.text, into: draft)
        store.pendingComposerInsertion = nil
        store.composerFocus = group.id
    }

    @ViewBuilder private func reviewTray(_ members: [Bot]) -> some View {
        let pending = members.filter { bot in
            let approvals = store.approvals(for: bot, in: group, inboxes: approvalInboxes)
            if !approvals.isEmpty { return viewport.hasLater || viewport.hasMountedLater }
            return store.herdrPrompt(for: bot, in: group) != nil || needsTerminal(bot)
        }
        if !pending.isEmpty {
            VStack(spacing: 2) {
                if pending.count > 1 { Text("\(pending.count) members need review").font(.caption) }
                ViewThatFits(in: .vertical) {
                    reviewCards(pending).fixedSize(horizontal: false, vertical: true)
                    ScrollView { reviewCards(pending) }.accessibilityLabel("Group reviews")
                }.frame(maxHeight: 160)
            }.fixedSize(horizontal: false, vertical: true)
        }
    }

    private func needsTerminal(_ bot: Bot) -> Bool {
        let current = store.runningTurns.values.first { $0.conversation === group && $0.botID == bot.id }
        return current?.assistant?.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:))?.needsPerson == true
    }

    private func reviewCards(_ pending: [Bot]) -> some View {
        VStack(spacing: 8) {
            ForEach(pending) { bot in
                if !store.approvals(for: bot, in: group, inboxes: approvalInboxes).isEmpty {
                    HerdrChatApprovals(bot: bot, server: store.herdrServer(for: bot), group: group)
                } else if store.herdrPrompt(for: bot, in: group) != nil {
                    HerdrPromptCard(bot: bot, group: group)
                } else {
                    Button("View terminal") {
                        Task { await store.viewHerdrTerminal(for: bot, sessionID: store.turnSessionID(in: group, bot: bot)) }
                    }.buttonStyle(.link).font(.caption)
                }
            }
        }.padding(.top, 8).modifier(ReadingInset())
    }

    private func authorName(_ message: ChatMessage) -> String {
        message.role == .user ? "you" : message.authorID.flatMap { id in store.bots.first { $0.id == id }?.name } ?? "bot"
    }
    private var mentionAudience: GroupRouting.MentionAudience {
        guard store.isIdle(group), store.draftReplyIDs[group.id] == nil else { return .none }
        return GroupRouting.audience(for: draft, members: store.routingMembers(of: group))
    }

    @ViewBuilder private var mentionFeedback: some View {
        switch mentionAudience {
        case .none: EmptyView()
        case .ambiguous: Text("Choose a member from the @ list to include their #id.")
        case .resolved(let names): Text("Sending to " + names.joined(separator: ", "))
        case .unresolved(let ids):
            let presented = draft
            Text(GroupRouting.unresolvedWarning)
            Button("Send to everyone") {
                guard draft == presented else { return }
                send(confirmed: ids)
            }.disabled(ids.isEmpty || intake.isReading)
        }
    }

    private func send(confirmed: [UUID]? = nil) {
        let value = draft, items = intake.items
        guard !intake.isReading, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !items.isEmpty else { return }
        if let confirmed {
            guard mentionAudience == .unresolved(confirmed) else { return }
        } else if case .unresolved = mentionAudience { return }
        // As in a bot's chat: no workspace read before the bubble; each member's turn checks that its server takes files.
        submit(value, items: items, confirmed: confirmed)
    }

    private func submit(_ value: String, items: [ChatAttachment], confirmed: [UUID]?) {
        viewport.latest() // Sending always returns to the newest, wherever the person was reading.
        ComposerSendCoordinator.submit(
            text: value,
            attachments: items,
            clear: {
                draft = ""
                intake.items = []
                store.drafts.set("", for: group.id)
            },
            dispatch: { text, attachments in
                MessageFlights.following(newest: { group.messages.last { $0.role == .user }?.id }) {
                    store.send(text: text, attachments: attachments, to: group, recipientIDs: confirmed)
                }
            },
            restore: { text, attachments in
                ComposerSendCoordinator.restoreIfEmpty(text: text, attachments: attachments, into: &draft, attachments: &intake.items)
                if !draft.isEmpty { store.drafts.set(draft, for: group.id) }
            }
        )
    }
}

/// Observes `viewport` solely for the group transcript rows list so scrolling never invalidates `GroupChatView.body`.
private struct GroupTranscriptRows: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var group: GroupChat
    let members: [Bot]
    @ObservedObject var viewport: ChatViewport
    @ObservedObject var messageHighlight: ChatMessageHighlightModel
    let selection: MessageSelection
    let proxy: ScrollViewProxy
    let shown: [ChatMessage]
    let historyExpanded: Bool
    let findMatches: ChatFindMatches

    var body: some View {
        let current = findMatches.current
        let matchesByRow = Dictionary(grouping: findMatches.matches, by: \.row)
        Group {
            if !viewport.hasMountedEarlier, !viewport.hasEarlier, (group.grokHistoryCount > 0 || viewport.archivePage != nil) {
                GrokHistoryView(archiveID: group.id, count: group.grokHistoryCount, ownerName: group.name, expanded: historyExpanded, page: viewport.archivePage, showPage: viewport.showArchive)
                    .id(viewport.archivePage == nil ? 0 : viewport.revision)
            }
            if group.messages.isEmpty {
                Text("Message everyone, or address one bot with @name.").font(.caption).foregroundStyle(.secondary).padding(.vertical, 12)
            }
            if viewport.hasEarlier { HistoryPageButton(earlier: true, action: viewport.earlier) }
            let page = shown[viewport.mountedRange.clamped(to: 0..<shown.count)]
            let lastShownIndex = shown.isEmpty ? nil : shown.count - 1
            ForEach(Array(zip(page.indices, page)), id: \.1.id) { index, message in
                GroupMessageRow(message: message, author: message.authorID.flatMap { id in store.bots.first { $0.id == id } },
                                repliedMessage: message.replyToID.flatMap { id in group.messages.first { $0.id == id } },
                                isHighlighted: messageHighlight.isHighlighted(message.id, in: group.id),
                                groupID: group.id)
                    .id(message.id)
                    .chatRow(message.id)
                    .selectableMessage(message.id, in: selection)
                    .chatFindRow(message.id, matches: matchesByRow[message.id], current: current,
                                 deferText: viewport.isTextViewDeferred(at: index, id: message.id, lastShownIndex: lastShownIndex))
            }
            if viewport.hasLater { HistoryPageButton(earlier: false, action: viewport.later) }
            if !viewport.hasLater, !viewport.hasMountedLater, viewport.mountedRange.upperBound >= shown.count {
                ForEach(members) { bot in
                    if bot.backend == .herdr {
                        HerdrChatApprovals(bot: bot, server: store.herdrServer(for: bot), group: group, inTranscript: true)
                            .padding(.horizontal, 16)
                    }
                }
            }
        }
        .task(id: ChatViewport.PositionKey(id: group.id, revision: viewport.revision)) {
            await viewport.position(proxy: proxy)
            guard !Task.isCancelled, let current else { return }
            selection.characters.revealFindMatch(current)
        }
    }
}

/// A member's reply carries its avatar and name; user and system lines render as in a one-bot chat.
private struct GroupMessageRow: View {
    @EnvironmentObject private var store: AppStore
    let message: ChatMessage; let author: Bot?; let repliedMessage: ChatMessage?; var isHighlighted = false; let groupID: UUID
    var body: some View {
        MessageView(message: message, repliedMessage: repliedMessage, isHighlighted: isHighlighted,
                    actionTarget: message.authorID.map { .group(groupID: groupID, botID: $0) },
                    reply: { store.replyTo = message }, author: author, showsRemovedAuthor: author == nil)
    }
}
