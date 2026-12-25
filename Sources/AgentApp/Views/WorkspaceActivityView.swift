import SwiftUI

struct TurnAttentionItem: Identifiable, Equatable {
    let messageID: UUID
    let identity: ChatMessageIdentity
    let mark: AttentionMark
    let detail: String
    let preview: String?

    var id: UUID { messageID }
}

struct WorkspaceActivityItem: Identifiable {
    enum Section: String, CaseIterable {
        case attention = "Needs attention", working = "Working", queued = "Queued", unread = "Unread"
    }

    let chat: SidebarChat
    let section: Section
    var detail: String
    var reviews: [WorkspaceReview] = []
    var creations: [HerdrCreationProposal] = []
    var models: [AppStore.PendingHerdrModel] = []
    var sleeps: [AppStore.PendingHerdrSleep] = []
    /// Unanswered choices, unsent messages and Page drafts in the chat, newest first.
    var cards: [OpenCard] = []
    /// Failed/unsent or incomplete turns in this chat, newest first, each carrying its stable message identity.
    var turnItems: [TurnAttentionItem] = []
    var hasChatAction = false
    /// What `hasChatAction` stands for, to dismiss or hide it.
    var chatAction: AttentionMark?
    /// Everything in the chat that Clear All dismisses, also when `chatAction` shows something else first.
    var clearable: [AttentionMark] = []
    /// A reply streams: the row shows its working line live (`LiveWorkingLine`), not this snapshot's `detail`.
    var liveWorking = false
    /// The turn item represented by the primary `activityLink(row)` when `chatAction` is a turn failure.
    var primaryTurnItem: TurnAttentionItem? {
        guard let chatAction, chatAction.kind == .turn else { return nil }
        return turnItems.first { $0.mark == chatAction }
    }
    /// Additional non-dismissed turn items in the same chat beyond `chatAction` (e.g. multiple failed messages).
    var extraTurnItems: [TurnAttentionItem] {
        turnItems.filter { $0.mark != chatAction }
    }
    var actionCount: Int { reviews.count + creations.count + models.count + sleeps.count + cards.count + (hasChatAction ? 1 : 0) + extraTurnItems.count }
    var id: UUID { chat.id }
}

struct WorkspaceReview: Equatable, Identifiable {
    let bot: Bot
    let server: HerdrServer
    let request: HerdrClient.Approval
    var group: GroupChat? = nil
    var id: String { "\(bot.id)-\(server.id)-\(request.id)" }

    /// Advice and the displayed model can arrive after the person opens the request.
    func refers(to other: Self) -> Bool {
        bot.id == other.bot.id && refers(to: other.request, on: other.server)
    }

    func refers(to candidate: HerdrClient.Approval, on server: HerdrServer) -> Bool {
        self.server == server && request.id == candidate.id && request.agent == candidate.agent
            && request.core == candidate.core && request.address == candidate.address && request.provider == candidate.provider
            && request.createdMs == candidate.createdMs && request.tool == candidate.tool
            && request.cwd == candidate.cwd && request.arguments == candidate.arguments
    }
}

extension AppStore {
    func recordCommandDecision(for bot: Bot, server: HerdrServer, subject: String, outcome: String,
                               reviewer: HerdrClient.Approval.Reviewer?, group: GroupChat?) {
        let result = reviewer?.resultText == nil ? nil : reviewer
        let owner = group == nil ? "" : bot.name + " · "
        let entry = AppOnlyLine.line(owner + outcome + " · " + subject)
        entry.commandReview = result
        if let group { group.messages.append(entry) } else { bot.messages.append(entry) }
        recordInboxDecision(for: bot, server: server, subject: subject, outcome: outcome, reviewer: result)
    }

    func recordInboxDecision(for bot: Bot, server: HerdrServer, subject: String, outcome: String,
                             reviewer: HerdrClient.Approval.Reviewer? = nil) {
        let date = now()
        let receipt = InboxDecisionReceipt(botID: bot.id, server: server, subject: subject, outcome: outcome,
                                           reviewer: reviewer, decidedAt: date)
        recentInboxDecisions = [receipt] + recentInboxDecisions.filter { $0.isRecent(at: date) }.prefix(19)
        save()
    }

    func clearRecentInboxDecisions() {
        recentInboxDecisions.removeAll()
        save()
    }

    /// Opens the chat at the card's message.
    func open(_ card: OpenCard, in chat: SidebarChat) {
        chatScroll.prepareForJump(chat.id)
        messageHighlight.clear()
        open(chat, preserveScrollTarget: true)
        requestScrollTarget(ChatMessageLocation(conversation: chat.id, message: card.messageID))
    }

    /// Opens the chat directly at an unsent/failed turn item and highlights that exact message.
    func open(_ turn: TurnAttentionItem, in chat: SidebarChat) {
        open(chat, focusing: turn.identity, highlight: true)
    }

    func workspaceReviews(in chat: SidebarChat, inboxes: [String: WorkspaceApprovalInbox]) -> [WorkspaceReview] {
        func requests(_ bot: Bot, _ group: GroupChat?) -> [WorkspaceReview] {
            let server = herdrServer(for: bot)
            return approvals(for: bot, in: group, inboxes: inboxes).map {
                WorkspaceReview(bot: bot, server: server, request: $0, group: group)
            }
        }
        switch chat {
        case .bot(let bot): return requests(bot, nil)
        case .group(let group): return members(of: group).flatMap { requests($0, group) }
        }
    }


    func workspaceActivity(inboxes: [String: WorkspaceApprovalInbox] = [:], attentionOnly: Bool = false) -> [WorkspaceActivityItem] {
        let chats = bots.filter { !$0.isHidden }.map(SidebarChat.bot) + groups.filter { !$0.isHidden }.map(SidebarChat.group)
        return chats.compactMap { activityItem(for: $0, inboxes: inboxes, attentionOnly: attentionOnly) }.sorted {
            $0.chat.displayName.localizedStandardCompare($1.chat.displayName) == .orderedAscending
        }
    }

    private func activityItem(for chat: SidebarChat, inboxes: [String: WorkspaceApprovalInbox], attentionOnly: Bool) -> WorkspaceActivityItem? {
        func item(_ section: WorkspaceActivityItem.Section, _ detail: String) -> WorkspaceActivityItem {
            WorkspaceActivityItem(chat: chat, section: section, detail: detail)
        }

        let conversation: any Conversation
        var pending = item(.attention, "")
        pending.reviews = workspaceReviews(in: chat, inboxes: inboxes).filter { review in
            !completedWorkspaceReviews.contains { $0.refers(to: review) } && !isDismissed(.approval(review, in: chat))
        }
        var action: (mark: AttentionMark, detail: String)?
        func offer(_ mark: AttentionMark, _ detail: String) {
            if action == nil, !isDismissed(mark) { action = (mark, detail) }
        }
        switch chat {
        case .bot(let bot):
            conversation = bot
            pending.creations = pendingHerdrBots(for: bot).filter { !isDismissed(.botRequest($0, in: chat)) }
            pending.models = pendingHerdrModels(for: bot).filter { !isDismissed(.model($0, in: chat)) }
            pending.sleeps = pendingHerdrSleepRequests(for: bot).filter { !isDismissed(.sleep($0, in: chat)) }
            if let sample = bot.pendingSampleReview { offer(.sample(sample, in: chat), sample.title) }
            if let prompt = herdrPrompts[bot.id] { offer(.prompt(prompt, of: bot, in: chat), prompt.title) }
            if let goal = bot.goal, goal.state == .waiting { offer(.goal(goal, in: chat), goal.detail.isEmpty ? goal.objective : goal.detail) }
        case .group(let group):
            conversation = group
            for member in members(of: group) {
                if let prompt = herdrPrompt(for: member, in: group) { offer(.prompt(prompt, of: member, in: chat), "\(member.name) · \(prompt.title)") }
            }
        }
        let last = conversation.messages.last(where: { $0.role == .assistant })
        let turnRows = attentionCache.turnAttentionRows(in: chat)
        let messagesByID: [UUID: ChatMessage]? = turnRows.isEmpty ? nil : Dictionary(
            conversation.messages.map { ($0.id, $0) },
            uniquingKeysWith: { first, _ in first }
        )
        func turnPreview(for row: ChatMessage) -> String? {
            func compact(_ text: String) -> String? {
                let single = text
                    .split(whereSeparator: \.isWhitespace)
                    .joined(separator: " ")
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                guard !single.isEmpty else { return nil }
                return single.count > 80 ? String(single.prefix(79)) + "…" : single
            }
            if let own = compact(row.content) { return own }
            if let triggerID = row.metadata[TurnKey.forUser].flatMap(UUID.init(uuidString:)),
               let trigger = messagesByID?[triggerID],
               let text = compact(trigger.content) {
                return text
            }
            if let idx = conversation.messages.lastIndex(where: { $0.id == row.id }), idx > 0 {
                let prev = conversation.messages[idx - 1]
                if prev.role == .user, let text = compact(prev.content) { return text }
            }
            return nil
        }
        for row in turnRows {
            let turn = AttentionMark.turn(row, in: chat)
            if !isDismissed(turn) {
                pending.clearable.append(turn)
                pending.turnItems.append(TurnAttentionItem(
                    messageID: row.id,
                    identity: ChatMessageIdentity(row),
                    mark: turn,
                    detail: row.turnAttentionDetail,
                    preview: turnPreview(for: row)
                ))
            }
            offer(turn, row.turnAttentionDetail)
        }
        pending.chatAction = action?.mark
        var detail = action?.detail
        pending.hasChatAction = detail != nil
        if let review = pending.reviews.first {
            let prefix = review.group == nil ? "" : review.bot.name + " · "
            detail = detail ?? prefix + "Review " + HerdrClient.Approval.visible(review.request.tool)
        }
        if detail == nil, !pending.creations.isEmpty { detail = "Review a bot request" }
        if detail == nil, let offer = pending.sleeps.first { detail = offer.request.sleeping ? "Review a sleep suggestion" : "Review a wake suggestion" }
        if detail == nil, !pending.models.isEmpty { detail = "Review a model change" }
        pending.cards = attentionCache.openCards(in: chat).filter { !isDismissed(.card($0, in: chat)) }
        if detail == nil, let card = pending.cards.first { detail = card.label + " · " + card.title }
        if let detail {
            pending.detail = detail
            return pending
        }
        if let last {
            if !attentionOnly, last.turnState == .stopped, last.metadata[TurnKey.why] == TurnKey.stopPending { return item(.working, "Waiting for stop confirmation…") }
            if !attentionOnly, last.checkingSavedReply, last.turnState == .incomplete, last.deliveryReceipt?.personQueued != true {
                return item(.working, "Checking for a saved reply")
            }
        }
        if attentionOnly { return nil }
        if isStreaming(in: conversation) {
            let line: String?
            switch chat {
            case .bot(let bot): line = workingLine(for: bot)
            case .group(let group): line = workingLine(for: group)
            }
            var working = item(.working, line ?? "Answer in progress")
            working.liveWorking = true
            return working
        }
        if case .bot(let bot) = chat {
            if hasActiveCodingAgent(bot) { return item(.working, "Coding activity") }
            if let goal = bot.goal, goal.state == .running { return item(.working, goal.objective) }
            if let goal = bot.goal, goal.state == .queued { return item(.queued, goal.objective) }
        }
        if let last, last.hidesQueuedReplyPlaceholder, let delivery = herdrDelivery(for: last, in: conversation), delivery == .queued {
            return item(.queued, delivery.line)
        }
        if turns.nextMessages.contains(where: { $0.conversation === conversation }) { return item(.queued, "Message waiting to be sent") }
        guard chat.isUnread else { return nil }
        let preview = SidebarFragment.text(messages: conversation.messages, draft: nil, isWorking: false,
                                           archiveNewest: grokHistory.newestVisible(for: chat.id))
        return item(.unread, preview.isEmpty ? "Marked unread" : preview)
    }
}

struct WorkspaceActivityView: View {
    var attentionOnly = false
    @Environment(\.workspaceCoverage) private var coverage
    @Environment(\.workspaceAttention) private var serverReadings
    @EnvironmentObject private var store: AppStore
    @Environment(\.workspaceApprovals) private var inboxes
    @Environment(\.dismiss) private var dismiss
    @Environment(\.frameClose) private var frameClose
    private var snapshot: WorkspaceAttentionSnapshot { store.attentionCache.snapshot(inboxes) }
    private var items: [WorkspaceActivityItem] { attentionOnly ? snapshot.attention : snapshot.activity }
    @State private var selectedReview: WorkspaceReview?
    @State private var clearedSummary: String?
    /// The last Clear All while Undo is offered.
    @State private var lastClear: AttentionClear?

    private func ciFailures(on server: HerdrServer) -> [HerdrClient.CIFailure] {
        store.pendingCI(on: server, readings: serverReadings)
    }

    private func emailDrafts(on server: HerdrServer) -> [HerdrEmailDraft.Pending] {
        store.pendingEmailDrafts(on: server, readings: serverReadings)
    }

    private func completions(on server: HerdrServer) -> [HerdrClient.JobCompletion] {
        guard !attentionOnly else { return [] }
        return store.visibleCompletions(on: server, readings: serverReadings)
    }

    private var hasItems: Bool {
        !items.isEmpty || servers.contains { !ciFailures(on: $0).isEmpty || !emailDrafts(on: $0).isEmpty }
    }

    /// Something Clear All would dismiss or hide: everything but the approvals a server waits on.
    private var hasClearable: Bool {
        items.contains { $0.actionCount > $0.reviews.count || !$0.clearable.isEmpty } || servers.contains { !ciFailures(on: $0).isEmpty }
    }

    private func clearAll() {
        let clear = store.clearAttention(inboxes: inboxes, readings: serverReadings)
        lastClear = clear
        clearedSummary = clear.result.summary
        AccessibilityNotification.Announcement(clear.result.summary).post()
        Task {
            try? await Task.sleep(for: .seconds(8))
            if lastClear?.id == clear.id { lastClear = nil; clearedSummary = nil }
            let unreviewed = await store.finishClearing(clear)
            guard unreviewed > 0 else { return }
            let problem = "\(unreviewed) couldn’t be marked reviewed"
            clearedSummary = problem
            AccessibilityNotification.Announcement(problem).post()
            try? await Task.sleep(for: .seconds(6))
            if clearedSummary == problem { clearedSummary = nil }
        }
    }

    private func undoClear() {
        guard let clear = lastClear else { return }
        store.undoClear(clear)
        lastClear = nil
        clearedSummary = nil
        AccessibilityNotification.Announcement("Restored \(clear.marks.count)").post()
    }

    private var servers: [HerdrServer] { store.herdrServers.filter { serverReadings[$0.id]?.server == $0 || inboxes[$0.id]?.server == $0 } }

    /// Activity is a place of the main window, where `dismiss` would close the window. Opening a chat has left it already.
    private func leave() { if let frameClose { frameClose() } else { dismiss() } }

    private func close() {
        if attentionOnly {
            if let group = store.selectedGroup { store.open(group) }
            else if let bot = store.selectedBot { store.open(bot, helper: store.openHerdrHelper) }
            else { store.showOnlyAttention = false }
        } else { leave() }
    }

    private func completionRow(_ result: HerdrClient.JobCompletion, on server: HerdrServer) -> some View {
        let bot = store.bots.first { $0.id == UUID(uuidString: result.ownerBotId) && $0.backend == .herdr && store.herdrServer(for: $0) == server }
        return VStack(alignment: .leading, spacing: 3) {
            Text("\(result.ownerName ?? bot?.name ?? result.ownerBotId) · Job \(result.verdict)")
                .font(WorkspaceType.row)
            if let detail = result.outcomeDetail, !detail.isEmpty { Text(detail) }
            Text([server.name, result.delivery, result.blocker].compactMap { $0 }.joined(separator: " · "))
                .font(.callout).foregroundStyle(AppColor.secondaryText)
            if let bot {
                Button("Open \(bot.name) chat") { store.open(bot); leave() }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
            }
        }.padding(6).help(result.id)
            .attentionAction(.job(result, on: server), store: store)
    }

    @ViewBuilder private var coverageStatus: some View {
        if coverage == .checking, let detail = coverage.detail {
            WorkspaceStatus(title: detail)
        }
        ForEach(inboxes.values.filter(\.unavailable).map(\.server).sorted { $0.id < $1.id }) { server in
            Label("Can’t check approvals on \(server.name)", systemImage: "exclamationmark.triangle")
                .font(.callout).foregroundStyle(AppColor.secondaryText).padding(.top, 6)
        }
        ForEach(servers.filter { serverReadings[$0.id]?.unavailable == true && inboxes[$0.id]?.unavailable == false }) { server in
            Label("Can’t check background jobs or CI on \(server.name)", systemImage: "exclamationmark.triangle")
                .font(.callout).foregroundStyle(AppColor.secondaryText).padding(.top, 6)
        }
    }

    private struct ActivitySection: Identifiable {
        let id: WorkspaceActivityItem.Section
        let rows: [WorkspaceActivityItem]
    }

    private var sections: [ActivitySection] {
        WorkspaceActivityItem.Section.allCases.compactMap { section in
            let rows = items.filter { row in
                if attentionOnly, row.actionCount == 1, section == .attention, case .bot(let bot) = row.chat, row.detail == bot.sampleReview?.title { return false }
                return row.section == section
            }
            return rows.isEmpty ? nil : ActivitySection(id: section, rows: rows)
        }
    }

    private func activityLink(_ row: WorkspaceActivityItem) -> some View {
        let primaryTurn = row.section == .attention ? row.primaryTurnItem : nil
        return Button {
            if let primaryTurn {
                store.open(primaryTurn, in: row.chat)
            } else {
                store.open(row.chat)
            }
            if !attentionOnly { leave() }
        } label: {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(row.chat.displayName).font(WorkspaceType.row)
                    Group {
                        if row.liveWorking {
                            liveWorkingLine(row)
                        } else if let preview = primaryTurn?.preview, !preview.isEmpty {
                            Text("\(row.detail) · \(preview)")
                        } else {
                            Text(row.detail)
                        }
                    }.font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(2)
                }
                Spacer()
                if row.chat.isUnread && row.section != .unread {
                    Circle().fill(.tint).frame(width: 7, height: 7)
                }
                Image(systemName: "chevron.right").foregroundStyle(AppColor.secondaryText).accessibilityHidden(true)
            }
            .padding(.horizontal, 10).padding(.vertical, 8)
            .background(AppColor.panel, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityLabel("\(row.chat.displayName), \(row.detail)")
            .accessibilityValue(row.chat.isUnread ? "Unread" : "")
            .modifier(ActivityRowAction(row: row))
    }

    private func turnAttentionLink(_ item: TurnAttentionItem, in row: WorkspaceActivityItem) -> some View {
        let subtitle = item.preview.map { "\(item.detail) · \($0)" } ?? item.detail
        return Button {
            store.open(item, in: row.chat)
            if !attentionOnly { leave() }
        } label: {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(row.chat.displayName).font(WorkspaceType.row)
                    Text(subtitle)
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                        .lineLimit(2)
                }
                Spacer()
                Image(systemName: "chevron.right").foregroundStyle(AppColor.secondaryText).accessibilityHidden(true)
            }
            .padding(.horizontal, 10).padding(.vertical, 8)
            .background(AppColor.panel, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(row.chat.displayName), \(subtitle)")
        .accessibilityIdentifier("workspace.attention.turn.\(item.messageID.uuidString)")
        .attentionAction(item.mark, store: store)
    }

    /// Tool and status events publish on their chat, not on the attention snapshot, so the line observes the chat.
    @ViewBuilder private func liveWorkingLine(_ row: WorkspaceActivityItem) -> some View {
        switch row.chat {
        case .bot(let bot): LiveWorkingLine(chat: bot) { store.workingLine(for: bot) ?? row.detail }
        case .group(let group): LiveWorkingLine(chat: group) { store.workingLine(for: group) ?? row.detail }
        }
    }

    private func cardLink(_ card: OpenCard, in row: WorkspaceActivityItem) -> some View {
        AttentionOpenCardView(card: card, row: row)
            .accessibilityIdentifier("workspace.attention.card.\(card.kind.rawValue)")
            .attentionAction(.card(card, in: row.chat), store: store)
    }

    private var visibleDecisions: [(InboxDecisionReceipt, Bot)] {
        guard attentionOnly else { return [] }
        let date = store.now()
        return store.recentInboxDecisions.compactMap { receipt in
            guard receipt.isRecent(at: date), let bot = store.bots.first(where: { $0.id == receipt.botID }), !bot.isHidden,
                  store.herdrServer(for: bot) == receipt.server else { return nil }
            return (receipt, bot)
        }
    }

    private func decisionRow(_ receipt: InboxDecisionReceipt, bot: Bot) -> some View {
        HStack(alignment: .top, spacing: 8) {
            BotAvatar(bot: bot, size: 20)
            VStack(alignment: .leading, spacing: 3) {
                Text(verbatim: bot.name).font(.callout.weight(.semibold))
                Text(verbatim: receipt.subject).font(.callout).lineLimit(2).textSelection(.enabled)
                if let reviewer = receipt.reviewer { CommandReviewNote(reviewer: reviewer) }
                Label(receipt.outcome, systemImage: "checkmark.circle").font(.callout.weight(.medium))
            }
        }.frame(maxWidth: .infinity, alignment: .leading).reviewCard(inInbox: true, tint: bot.colours)
    }

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    @ViewBuilder private var content: some View {
        let _ = !attentionOnly ? (store.herdrPolling.fleet.presenceRevision, store.herdrPolling.fleet.helpersRevision) : (0, 0)
        let receipts = visibleDecisions
        // Keep Undo reachable after applying the last pending suggestion removes its activity row.
        let confirmed = attentionOnly ? snapshot.restoreManagers : []
        let samples = attentionOnly ? snapshot.samples : []
        let cleared = coverage == .complete && items.isEmpty && servers.allSatisfy {
            ciFailures(on: $0).isEmpty && emailDrafts(on: $0).isEmpty && completions(on: $0).isEmpty
        }
        VStack(alignment: .leading, spacing: 0) {
            if attentionOnly {
                HStack(spacing: 11) {
                    ShowSidebarItem()
                    HStack(spacing: 8) {
                        Image(systemName: "tray")
                            .font(.system(size: 15, weight: .medium))
                            .foregroundStyle(.tint)
                            .accessibilityHidden(true)
                        VStack(alignment: .leading, spacing: 1) {
                            Text("Needs Attention")
                                .font(.system(size: 14, weight: .semibold))
                                .accessibilityAddTraits(.isHeader)
                            Text("Choices, messages to send, approvals and failed checks across your bots")
                                .font(.caption)
                                .foregroundStyle(AppColor.secondaryText)
                        }
                        .lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    HStack(spacing: 8) {
                        if let clearedSummary {
                            Text(clearedSummary).font(.callout).foregroundStyle(AppColor.secondaryText).accessibilityIdentifier("workspace.attention.cleared")
                        }
                        if lastClear != nil {
                            Button("Undo") { undoClear() }
                                .buttonStyle(.appleSecondary)
                                .accessibilityIdentifier("workspace.attention.undoClear")
                        }
                        AttentionHiddenButton(inboxes: inboxes, readings: serverReadings, controlSize: .regular)
                        if hasItems {
                            Button("Clear All") { clearAll() }
                                .buttonStyle(.appleSecondary)
                                .disabled(!hasClearable)
                                .help("Dismiss failed sends and checks, and hide the rest until it changes. Approvals waiting for you stay.")
                                .accessibilityIdentifier("workspace.attention.clearAll")
                        }
                        if store.selectedGroup != nil || store.selectedBot != nil || store.inspectorTerminal != nil {
                            ShowDetailsItem()
                        }
                        Button("Done") { close() }
                            .buttonStyle(.appleProminent)
                            .keyboardShortcut(.cancelAction)
                    }
                }
                .padding(.horizontal, ChromeMetrics.headerPadding)
                .frame(height: 54)
                .windowDragStrip(probe: "chat_header")
                .background(AppColor.chat)
                Rectangle().fill(AppColor.separator).frame(height: 0.5)
            } else {
                FrameHeader(title: L10n.tr("Activity"), subtitle: L10n.tr("Chats with pending work or unread messages"), symbol: AppCommand.activity.icon) { EmptyView() }
                Rectangle().fill(AppColor.separator).frame(height: 0.5).accessibilityHidden(true)
            }
            if coverage != .checking, let detail = coverage.detail {
                Label(detail, systemImage: "exclamationmark.triangle")
                    .font(WorkspaceType.detail)
                    .foregroundStyle(AppColor.secondaryText)
                    .padding(.horizontal)
                    .padding(.vertical, 6)
                    .accessibilityIdentifier("workspace.coverage.warning")
            }
            Group {
                if cleared && receipts.isEmpty && samples.isEmpty && confirmed.isEmpty {
                    WorkspaceStatus(title: attentionOnly ? "No pending items" : "No chat activity",
                                    symbol: AppCommand.activity.icon,
                                    detail: attentionOnly ? "Requests, interrupted replies and failed checks appear here." : "Chats with pending work or unread messages appear here.")
                        .padding().frame(maxWidth: 400)
                } else {
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: attentionOnly ? 10 : 3) {
                            coverageStatus
                            if cleared {
                                Label("No pending items", systemImage: "checkmark.circle").padding(.vertical, 8)
                            }
                            if servers.contains(where: { !emailDrafts(on: $0).isEmpty }) {
                                Text("Email drafts").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader).padding(.top, 10)
                                ForEach(servers) { server in
                                    ForEach(emailDrafts(on: server)) { draft in
                                        WorkspacePendingEmailDraftCard(server: server, draft: draft) { bot in
                                            store.open(bot)
                                            if !attentionOnly { leave() }
                                        }
                                        .attentionAction(.emailDraft(draft, on: server), store: store)
                                    }
                                }
                            }
                            if servers.contains(where: { !ciFailures(on: $0).isEmpty }) {
                                Text("Failed pull request checks").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader).padding(.top, 10)
                                ForEach(servers) { server in
                                    ForEach(ciFailures(on: server)) { failure in
                                        WorkspaceCIFailureRow(server: server, failure: failure)
                                    }
                                }
                            }
                            if servers.contains(where: { !completions(on: $0).isEmpty }) {
                                Text("Background job results").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader).padding(.top, 10)
                                ForEach(servers) { server in
                                    ForEach(completions(on: server)) { result in
                                        completionRow(result, on: server)
                                    }
                                }
                            }
                            ForEach(sections) { section in
                                if !attentionOnly {
                                    HStack {
                                        Text(section.id.rawValue).font(WorkspaceType.heading)
                                        Text("\(section.rows.count)").foregroundStyle(AppColor.secondaryText).monospacedDigit()
                                    }.accessibilityElement(children: .combine).accessibilityAddTraits(.isHeader)
                                        .padding(.top, 10)
                                }
                                ForEach(section.rows) { row in
                                    let reviews = row.reviews

                                    if !attentionOnly || row.hasChatAction {
                                        activityLink(row)
                                    }
                                    if !attentionOnly, case .bot(let bot) = row.chat, let review = bot.pendingSampleReview {
                                        SampleReviewCard(bot: bot, review: review)
                                    }
                                    if row.section == .attention {
                                        if attentionOnly {
                                            ForEach(row.extraTurnItems) { item in turnAttentionLink(item, in: row) }
                                            ForEach(row.cards) { card in cardLink(card, in: row) }
                                        }
                                        if attentionOnly, case .bot(let manager) = row.chat, store.createsHerdrBots(manager) {
                                            ForEach(row.creations) { proposal in
                                                HerdrBotRequestCard(manager: manager, showsCreatedBots: false, inInbox: true, proposals: [proposal])
                                                    .attentionAction(.botRequest(proposal, in: row.chat), store: store)
                                            }
                                            ForEach(row.sleeps) { proposal in
                                                HerdrSleepRequestCard(manager: manager, inInbox: true, proposals: [proposal], showsRecords: false)
                                                    .attentionAction(.sleep(proposal, in: row.chat), store: store)
                                            }
                                            HerdrSleepRequestCard(manager: manager, inInbox: true, proposals: [])
                                            ForEach(row.models) { proposal in
                                                HerdrModelChangeCard(manager: manager, proposals: [proposal])
                                                    .attentionAction(.model(proposal, in: row.chat), store: store)
                                            }
                                        }
                                        ForEach(reviews) { review in
                                            let inspecting = selectedReview?.refers(to: review) == true
                                            if attentionOnly || inspecting {
                                                HerdrApprovalReview(request: review.request, server: review.server, bot: review.bot, group: review.group,
                                                                    openInboxChat: attentionOnly ? { store.open(row.chat) } : nil,
                                                                    inboxChatName: row.chat.displayName,
                                                                    inspect: attentionOnly && !inspecting ? { selectedReview = review } : nil,
                                                                    keyboardDecisions: inspecting) {
                                                    store.completedWorkspaceReviews.append(review)
                                                    if selectedReview?.refers(to: review) == true { selectedReview = nil }
                                                }.id(review.id).reviewCard(inInbox: attentionOnly, tint: review.bot.colours)
                                                    .attentionAction(.approval(review, in: row.chat), store: store)
                                            } else {
                                                VStack(alignment: .leading, spacing: 3) {
                                                    if let command = review.request.commandPreview {
                                                        Text(command).font(.callout.monospaced()).lineLimit(2)
                                                    }
                                                    if let reviewer = review.request.reviewer, let name = reviewer.botName,
                                                       reviewer.assessment != nil, reviewer.problem == nil {
                                                        Text("Reviewed by " + HerdrClient.Approval.visible(name))
                                                            .font(.caption).foregroundStyle(AppColor.secondaryText)
                                                    }
                                                    Button("Inspect \(HerdrClient.Approval.visible(review.request.tool)) request") {
                                                        selectedReview = review
                                                    }.buttonStyle(.appleSecondary).controlSize(.small)
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            ForEach(confirmed) { manager in
                                HerdrSleepRequestCard(manager: manager, inInbox: true, proposals: [])
                            }
                            if cleared && receipts.isEmpty && !samples.isEmpty {
                                Text("Recent decisions").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                            }
                            ForEach(samples) { bot in
                                if let review = bot.sampleReview {
                                    SampleReviewCard(bot: bot, review: review, openChat: { store.open(.bot(bot)) })
                                        .reviewCard(inInbox: true, tint: bot.colours)
                                        .attentionAction(.sample(review, in: .bot(bot)), store: store)
                                }
                            }
                            if !receipts.isEmpty {
                                HStack {
                                    Text("Recent decisions").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                                    Spacer()
                                    Button("Clear") { store.clearRecentInboxDecisions() }
                                        .buttonStyle(.appleSecondary)
                                        .controlSize(.small).accessibilityHint("Clear recent decisions from Needs Attention")
                                }.padding(.vertical, 6)
                                ForEach(receipts, id: \.0.id) { receipt, bot in decisionRow(receipt, bot: bot) }
                            }
                        }.padding(.horizontal).padding(.bottom)
                    }
                    .accessibilityIdentifier("workspace.activity.scroll")
                }
            }.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(AppColor.chat)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(attentionOnly ? "workspace.attention" : "workspace.activity")
        .task(id: store.recentInboxDecisions.map(\.id)) {
            guard attentionOnly else { return }
            store.pruneExpiredInboxDecisions()
            if let oldest = store.recentInboxDecisions.compactMap(\.decidedAt).min() {
                let delay = oldest.addingTimeInterval(86_400).timeIntervalSince(store.now())
                do { try await Task.sleep(for: .seconds(max(0, delay))) } catch { return }
                store.pruneExpiredInboxDecisions()
            }
        }
    }
}

/// A Working row's line, redrawn when its chat publishes.
private struct LiveWorkingLine<Chat: ObservableObject>: View {
    @ObservedObject var chat: Chat
    let line: () -> String
    var body: some View { Text(line()) }
}

/// Interactive open card rendered right inside Needs Attention so the person can read the question and pick an option
/// directly on this screen, or jump into the chat for fuller context.
private struct AttentionOpenCardView: View {
    @EnvironmentObject private var store: AppStore
    let card: OpenCard
    let row: WorkspaceActivityItem

    private var bot: Bot? {
        switch row.chat {
        case .bot(let bot): return bot
        case .group: return card.authorID.flatMap { id in store.bots.first { $0.id == id } }
        }
    }

    private var conversation: any Conversation {
        switch row.chat {
        case .bot(let bot): return bot
        case .group(let group): return group
        }
    }

    private var target: ConversationActionTarget? {
        switch row.chat {
        case .bot(let bot): return .bot(botID: bot.id)
        case .group(let group):
            guard let authorID = card.authorID else { return nil }
            return .group(groupID: group.id, botID: authorID)
        }
    }

    private var heading: String {
        let author: String? = if case .group = row.chat { bot?.name } else { nil }
        return [row.chat.displayName, author].compactMap { $0 }.joined(separator: " · ")
    }

    private var sourceMessage: ChatMessage? {
        conversation.messages.first { $0.id == card.messageID }
    }

    private func blockIndex(prefix: String) -> Int? {
        guard card.key.hasPrefix(prefix) else { return nil }
        return Int(card.key.dropFirst(prefix.count))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                if let bot {
                    BotAvatar(bot: bot, size: 22)
                }
                Text(verbatim: heading).font(.callout.weight(.semibold))
                Text(card.label)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(AppColor.secondaryText)
                    .padding(.horizontal, 7).padding(.vertical, 2)
                    .background(AppColor.raised, in: Capsule())
                Spacer(minLength: 4)
                Button {
                    store.open(card, in: row.chat)
                } label: {
                    Label("Open chat", systemImage: "arrow.up.right")
                }
                .buttonStyle(.appleGhost)
                .controlSize(.small)
                .help("Open this message in \(row.chat.displayName)")
            }

            if let message = sourceMessage, let target {
                interactiveBody(message: message, target: target)
            } else {
                fallbackSummary
            }
        }
        .reviewCard(inInbox: true, tint: bot?.colours ?? .app)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(heading), \(card.label): \(card.title)")
    }

    @ViewBuilder private func interactiveBody(message: ChatMessage, target: ConversationActionTarget) -> some View {
        let shownContent = message.content
        let blocks = ChatCardParser.parseVisibleReply(shownContent)
        switch card.kind {
        case .choice:
            if let index = blockIndex(prefix: "picked."), blocks.indices.contains(index),
               case .choices(let prompt, let options, _, let recommended) = blocks[index] {
                let status = store.choiceStatus(message, target: target, key: card.key, binary: ChoiceReply.isYesNo(options))
                let closed = store.choiceClosure(message, target: target, key: card.key)
                let questionText: String = {
                    if !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return prompt }
                    if index > 0, case .markdown(let lead) = blocks[index - 1] {
                        return lead.trimmingCharacters(in: .whitespacesAndNewlines)
                    }
                    return card.title
                }()
                ChoicesCard(
                    prompt: questionText,
                    options: options.map { ChatChoiceOption(label: $0, reply: $0) },
                    picked: status.picked ?? message.metadata[card.key],
                    enabled: status.enabled,
                    recommended: ChoiceFallback.marked(recommended, serverLevel: store.serverLevel(target)),
                    closed: closed,
                    askAgain: store.askedChoiceAgain(message, target: target, key: card.key) ? nil : {
                        store.askChoiceAgain(target: target, source: message, key: card.key, question: ChoiceLifecycle.questions(in: shownContent)[card.key] ?? questionText)
                    }
                ) { answer in
                    store.performCardAction(target: target, sourceID: message.id, index: index,
                                            expected: blocks[index], choice: answer, shownContent: shownContent)
                }
            } else {
                fallbackSummary
            }

        case .multipleChoice:
            if let index = blockIndex(prefix: "picked."), blocks.indices.contains(index),
               case .multiChoices(let prompt, let options) = blocks[index] {
                let status = store.choiceStatus(message, target: target, key: card.key, binary: false)
                let closed = store.choiceClosure(message, target: target, key: card.key)
                let questionText = prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? card.title : prompt
                MultipleChoiceCard(
                    prompt: questionText,
                    options: options,
                    picked: status.picked ?? message.metadata[card.key],
                    enabled: status.enabled,
                    closed: closed
                ) { answer in
                    store.performCardAction(target: target, sourceID: message.id, index: index,
                                            expected: blocks[index], choice: answer, shownContent: shownContent)
                }
            } else {
                fallbackSummary
            }

        case .inferredChoice:
            if let options = ChatChoiceInference.options(in: shownContent) {
                let status = store.choiceStatus(message, target: target, key: card.key, binary: ChoiceReply.isYesNo(options.map(\.label)))
                let excerpt = inferredQuestionExcerpt(from: shownContent)
                ChoicesCard(
                    prompt: excerpt.isEmpty ? card.title : excerpt,
                    options: options,
                    picked: status.picked ?? message.metadata[card.key],
                    enabled: status.enabled
                ) { answer in
                    store.answerInferredChoice(target: target, source: message, shownContent: shownContent, answer: answer)
                }
            } else {
                fallbackSummary
            }

        case .message:
            if let index = blockIndex(prefix: "draftSent."), blocks.indices.contains(index),
               case .draft(let draft) = blocks[index] {
                DraftCardView(message: message, target: target, index: index, draft: draft, shownContent: shownContent)
            } else {
                fallbackSummary
            }

        case .pageDraft:
            if let index = blockIndex(prefix: "pageReview."), blocks.indices.contains(index),
               case .pageDraft(let draft) = blocks[index] {
                let status = store.choiceStatus(message, target: target, key: card.key, binary: false)
                let prose: [TranscriptText.Prose] = {
                    var projection = TranscriptText()
                    return projection.prose(draft.markdown)
                }()
                PageDraftCard(
                    draft: draft,
                    title: TranscriptText.Run(value: AttributedString(draft.title), offset: 0),
                    prose: prose,
                    canShorten: message.metadata[SampleWalkthrough.draftMarker] != "short",
                    picked: status.picked ?? message.metadata[card.key],
                    enabled: !message.isStreaming && status.enabled
                ) { decision in
                    store.performCardAction(target: target, sourceID: message.id, index: index,
                                            expected: blocks[index], pageDecision: decision, shownContent: shownContent)
                }
            } else {
                fallbackSummary
            }
        }
    }

    private func inferredQuestionExcerpt(from content: String) -> String {
        let lines = SwarmhubBlock.visibleText(content)
            .components(separatedBy: "\n")
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
        return lines.suffix(4).joined(separator: "\n")
    }

    private var fallbackSummary: some View {
        Button {
            store.open(card, in: row.chat)
        } label: {
            HStack {
                Text(verbatim: card.title).font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(3).multilineTextAlignment(.leading)
                Spacer()
                Image(systemName: "chevron.right").foregroundStyle(AppColor.secondaryText).accessibilityHidden(true)
            }.contentShape(Rectangle())
        }.buttonStyle(.plain)
    }
}
