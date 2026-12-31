import Foundation

/// Reads one chat's state for the list. The rules themselves are in `ChatStanding`, `ListOrder` and `SidebarPlan`.
extension AppStore {
    /// Why a chat needs the person, in the order in which the list names it. nil when nothing waits.
    func need(of chat: SidebarChat) -> ChatFacts.Need? {
        if case .bot(let bot) = chat {
            if let prompt = herdrPrompts[bot.id], !isDismissed(.prompt(prompt, of: bot, in: chat)) { return .prompt(prompt) }
            if let sleep = pendingHerdrSleepRequests(for: bot).first(where: { !isDismissed(.sleep($0, in: chat)) }) { return .sleep(names: sleep.names) }
        }
        if let card = attentionCache.openCards(in: chat).last(where: { !isDismissed(.card($0, in: chat)) }) {
            return .card(card.kind, title: card.title, since: card.date)
        }
        if let row = attentionCache.turnAttentionRows(in: chat).last(where: { !isDismissed(.turn($0, in: chat)) }) {
            if case .bot(let bot) = chat, hasMessageUnderway(bot) { return nil }
            return .unfinished(detail: row.turnAttentionDetail, since: row.createdAt)
        }
        if case .bot(let bot) = chat, hasConfirmedSendFailure(bot), !hasMessageUnderway(bot) {
            return .unfinished(detail: TurnKey.notSentLabel, since: nil)
        }
        return nil
    }

    /// The person's newest message is with the workspace or the bot, and its reply is still to come. Then an older
    /// message that failed does not make the bot wait for the person. Needs Attention lists that one all the same.
    func hasMessageUnderway(_ bot: Bot) -> Bool {
        guard let user = bot.messages.last(where: OpenCardIndex.personWrote),
              let reply = bot.messages.last(where: { $0.role == .assistant && $0.metadata[TurnKey.forUser] == user.id.uuidString })
        else { return false }
        return reply.isStreaming || (reply.turnState == .incomplete && reply.deliveryReceipt != nil && reply.metadata[TurnKey.why] != "error")
    }

    func works(_ chat: SidebarChat) -> Bool {
        switch chat { case .bot(let bot): isWorking(bot); case .group(let group): isStreaming(in: group) }
    }

    /// True after a human message is delivered (non-cancellable) while the bot has not yet entered working/busy,
    /// stopped, errored, replied, or timed out (#todo-7428).
    func isWakingUp(_ bot: Bot, now date: Date = .now) -> Bool {
        guard let user = unansweredMessage(to: bot) else { return false }
        // Authoritative server task status when present.
        if let status = user.workspaceStatus {
            if status.state != "received" { return false }
            return status.isWaking(at: date)
        }
        // Zero-gap client fallback right after delivery before the next roster poll.
        guard let delivery = HerdrMessageDelivery(user), delivery == .sent || delivery == .delivered else {
            return false
        }
        let anchor: Date
        if let confirmedAt = user.workspaceConfirmedAt {
            let sinceConfirmed = confirmedAt.duration(to: .now)
            let secs = Double(sinceConfirmed.components.seconds) + Double(sinceConfirmed.components.attoseconds) / 1e18
            anchor = Date.now.addingTimeInterval(-secs)
        } else {
            anchor = user.createdAt
        }
        let elapsed = date.timeIntervalSince(anchor)
        return elapsed >= 0 && elapsed < ChatStanding.wakingTimeout
    }

    /// True while the person's newest message waits, here or on the workspace, and the bot does not have it yet: the
    /// chat then says that it is queued, not that the bot is ready. After delivery `isWakingUp` takes over.
    func isDeliveryPending(_ bot: Bot) -> Bool {
        guard let user = unansweredMessage(to: bot) else { return false }
        if let status = user.workspaceStatus { return status.isUndelivered }
        if user.isQueuedUserMessage { return true }
        // Only what says so counts: an old message without any delivery state is not waiting.
        return switch HerdrMessageDelivery(user) {
        case .queued, .acknowledged: true
        case .sent, .delivered, .failed, .unknown, .unconfirmed: false
        // The workspace has taken it, and no read since then has dropped its line.
        case nil: user.workspaceConfirmedAt != nil && user.workspaceLine != nil
        }
    }

    /// True while the workspace says that the bot works on the person's newest message and Core does not show it at work
    /// (between two steps, or before the next roster). The message then says "Working on your message.", so nothing in the
    /// chat may say that the bot is ready. The workspace drops the status with the answer, and that ends it here too.
    func isAtNewestMessage(_ bot: Bot) -> Bool {
        guard let status = unansweredMessage(to: bot)?.workspaceStatus else { return false }
        return status.state == "working" && !status.final
    }

    /// What the chat header says about the bot's agent; nil when it says nothing.
    func headerReadiness(for bot: Bot) -> HerdrAgentReadiness? {
        guard bot.backend == .herdr, !isAnswering(bot) else { return nil }
        let readiness = herdrReadiness[bot.id]
        if let readiness, readiness != .ready { return readiness }
        // Waking comes before queued, as in `ChatBotStand`.
        guard !isWakingUp(bot) else { return nil }
        if isDeliveryPending(bot) { return .queued }
        guard !isAtNewestMessage(bot) else { return nil }
        guard readiness == .ready, herdrPresence(for: bot)?.isActive != true else { return nil }
        return .ready
    }

    /// The person's newest message to a bot that neither works, stops nor needs them, while nothing has come back for it.
    private func unansweredMessage(to bot: Bot) -> ChatMessage? {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive,
              !isWorking(bot), !herdrStoppingBots.contains(bot.id),
              need(of: .bot(bot)) == nil else { return nil }
        let messages = bot.messages
        guard let lastUserIndex = messages.lastIndex(where: { $0.role == .user }) else { return nil }
        let user = messages[lastUserIndex]
        guard OutgoingMessageReceipt.isHumanOutgoing(user),
              !OutgoingMessageReceipt.isFailed(user),
              !user.workspaceRetired,
              user.turnState != .stopped,
              user.turnState != .notSent else { return nil }
        // Any assistant reply after this user message with real content, activity, finish, stop, or error ends waking.
        for message in messages[(lastUserIndex + 1)...] where message.role == .assistant {
            if message.turnState == .finished || message.turnState == .stopped || message.turnState == .notSent {
                return nil
            }
            if !message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                || message.activity != nil || message.publishedResults != nil || !message.attachments.isEmpty {
                return nil
            }
        }
        return user
    }

    func listPlace(of chat: SidebarChat) -> ListPlace {
        ChatStanding.place(need: need(of: chat) != nil, works: works(chat), unread: chat.isUnread, sleeping: sleeps(chat))
    }

    /// Only a bot sleeps; a group rests.
    func sleeps(_ chat: SidebarChat) -> Bool {
        if case .bot(let bot) = chat { isSleeping(bot) } else { false }
    }

    /// The bot that stands over the list: the server's main bot, or the coordinator of the sample team. Its role says so,
    /// never its name.
    var sidebarMainBot: Bot? { herdrMainBot(on: theHerdrServer) ?? bots.first(where: SampleWorkspace.isCoordinator) }

    /// The list as it is drawn now. ⌘1 to ⌘9 read the same one.
    var sidebarPlan: SidebarPlan {
        let _ = sidebarArranger.releases
        for bot in bots { let box = herdrPolling.botBox(for: bot.id); _ = (box.presenceRevision, box.helpersRevision) }
        let entries = sidebarLayout.chats.map { ListOrder.Entry(id: $0.id, place: listPlace(of: $0)) }
        return SidebarPlan(order: sidebarArranger.arrange(entries, at: now()), organisation: sidebar, main: sidebarMainBot?.id)
    }

    /// The chat behind ⌘1 to ⌘9.
    func visibleChat(number: Int) -> SidebarChat? {
        let visible = sidebarPlan.visible
        guard visible.indices.contains(number - 1) else { return nil }
        return sidebarLayout.chats.first { $0.id == visible[number - 1] }
    }

    func facts(for chat: SidebarChat, draft: String, now date: Date) -> ChatFacts {
        let archive = grokHistory.newestVisible(for: chat.id)
        let newest = chat.latestMessageDate(archive: archive)
        var facts = ChatFacts(need: need(of: chat), works: works(chat), unread: chat.isUnread, sleeping: sleeps(chat), draft: draft,
                              lastDate: newest == .distantPast ? nil : newest)
        switch chat {
        case .bot(let bot):
            let turn = runningTurns.values.first { $0.botID == bot.id && !$0.stopping }
            facts.workingSince = turn?.assistant?.createdAt
            // Without a line the list says "Working": the bot's own agent is at a turn that this app did not start.
            facts.workingLine = workingLine(for: bot, now: date) ?? (hasWorkingHelper(bot) ? L10n.tr("Its helpers are working") : nil)
            facts.workingLineMatters = turn?.assistant?.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:))
                .map { $0.isSendTransport || $0 == .reconnecting || $0.needsPerson || $0.isFailing } ?? false
            facts.lastLine = restingLine(for: bot, archive: archive, now: date)
        case .group(let group):
            facts.workingSince = turn(in: group)?.assistant?.createdAt
            facts.workingLine = workingLine(for: group, now: date)
            facts.lastLine = SidebarFragment.text(messages: group.messages, draft: nil, isWorking: false, archiveNewest: archive,
                                                  author: { id in id.flatMap { id in self.bots.first { $0.id == id }?.name } })
        }
        return facts
    }

    /// The second line of a bot that neither works nor asks: a limit that is in force, else the newest message.
    private func restingLine(for bot: Bot, archive: ArchivedMessage?, now date: Date) -> String {
        if !bot.isUnread {
            if let line = herdrFallbackLine(for: bot, now: date) { return line }
            if let cap = bot.sessionCapCents {
                guard let amount = herdrPresence(for: bot)?.usage?.opencodeCostUsd ?? usageEntry(for: bot).usage?.opencodeCostUsd, amount.isFinite, amount > 0 else { return HerdrBotRequest.capLabel(cap) }
                let spent = amount < 0.0001 ? "<0.0001" : amount.formatted(.number.precision(.fractionLength(2...4)))
                return "$" + spent + " / $" + (Decimal(cap) / 100).formatted(.number.precision(.fractionLength(2)))
            }
        }
        if let line = bot.sampleSidebarDetail { return line }
        if bot.isDemo { return SimpleCopy.sampleLabel }
        return bot.transcriptCache.sidebarFragment(messages: bot.messages, revision: bot.historyRevision, draft: "", isWorking: false,
                                                   archiveNewest: archive, working: nil)
    }

    // MARK: - Live UI-vs-Server State Consistency Auditing (#todo-8504)

    /// Captures one bot's current UI standing alongside a fresh server workspace snapshot for
    /// `UIStateConsistencyAuditor` (zero network I/O, zero MainActor blocking).
    func botStandingSnapshot(
        for bot: Bot,
        workspace: HerdrClient.Workspace,
        directAgent: HerdrClient.Agent?,
        groupInTurn: Bool = false,
        now date: Date = Date()
    ) -> UIStateConsistencyAuditor.BotStandingSnapshot {
        let chat = SidebarChat.bot(bot)
        let works = isWorking(bot)
        let needsYou = need(of: chat) != nil
        let sleeping = isSleeping(bot)
        let waking = !works && !needsYou && isWakingUp(bot, now: date)
        let queued = !works && !needsYou && !waking && isDeliveryPending(bot)
        let atMessage = !works && !needsYou && !waking && !queued && isAtNewestMessage(bot)

        let uiStanding: UIStateConsistencyAuditor.BotStandingSnapshot.UIStanding
        if needsYou {
            uiStanding = .needsYou
        } else if works || atMessage {
            uiStanding = .working
        } else if waking {
            uiStanding = .waking
        } else if queued {
            uiStanding = .queued
        } else if sleeping {
            uiStanding = .sleeping
        } else if herdrReadiness[bot.id]?.isStarting == true || herdrReadiness[bot.id]?.isBlocked == true {
            uiStanding = .other
        } else {
            uiStanding = .ready
        }

        let localTurn = runningTurns.values.first { $0.botID == bot.id && !$0.stopping }
        let uiWorkingSince = localTurn?.assistant?.createdAt

        let hasLiveHelperOnServer = directAgent.map { direct in
            workspace.agents.contains { $0.isLive && $0.parent == direct.ref }
        } ?? false

        let botTasks = (workspace.taskStatuses ?? []).filter {
            !$0.final && UUID(uuidString: $0.bot) == bot.id
        }
        let taskWorking = botTasks.contains { $0.state == "working" }
        let serverHasActiveTurn = (directAgent?.isInTurn == true)
            || groupInTurn
            || taskWorking
            || hasWorkingHelper(bot)
            || hasLiveHelperOnServer
        let serverIsStartingOrBlocked = (directAgent?.isStarting == true) || (directAgent?.status?.state == "blocked")

        let undeliveredTasks = botTasks.filter {
            $0.isUndelivered || $0.state == "received" || $0.state == "queued_behind_active_work"
        }
        var serverHasPendingMessage = !undeliveredTasks.isEmpty
        var oldestUndeliveredAt: Date?

        if !undeliveredTasks.isEmpty {
            let messagesByID = Dictionary(
                bot.messages.filter { $0.role == .user }.map { ($0.id, $0) },
                uniquingKeysWith: { first, _ in first }
            )
            for task in undeliveredTasks {
                let candidateDate: Date?
                if let clientUUID = UUID(uuidString: task.clientId), let msg = messagesByID[clientUUID] {
                    candidateDate = msg.createdAt
                } else if let deliveredMs = task.deliveredMs, deliveredMs > 0 {
                    candidateDate = Date(timeIntervalSince1970: Double(deliveredMs) / 1000.0)
                } else {
                    candidateDate = nil
                }
                if let candidateDate {
                    oldestUndeliveredAt = oldestUndeliveredAt.map { min($0, candidateDate) } ?? candidateDate
                }
            }
        }

        if !serverHasPendingMessage {
            let localQueuedDates = bot.messages.compactMap { msg -> Date? in
                guard msg.role == .user,
                      !msg.workspaceRetired,
                      OutgoingMessageReceipt.isHumanOutgoing(msg),
                      !OutgoingMessageReceipt.isFailed(msg),
                      msg.turnState != .stopped,
                      msg.turnState != .notSent else { return nil }
                if msg.isQueuedUserMessage || msg.workspaceStatus?.isUndelivered == true {
                    return msg.createdAt
                }
                return nil
            }
            if let earliestLocal = localQueuedDates.min() {
                serverHasPendingMessage = true
                oldestUndeliveredAt = oldestUndeliveredAt.map { min($0, earliestLocal) } ?? earliestLocal
            }
        }

        return UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: bot.id,
            botName: bot.name,
            uiStanding: uiStanding,
            uiWorkingSince: uiWorkingSince,
            serverHasActiveTurn: serverHasActiveTurn,
            serverHasPendingMessage: serverHasPendingMessage,
            oldestUndeliveredMessageAt: oldestUndeliveredAt,
            serverIsStartingOrBlocked: serverIsStartingOrBlocked,
            serverAgentState: directAgent?.status?.state,
            serverTaskState: botTasks.first?.state
        )
    }

    /// Captures unread-badge vs foreground-visibility state for all non-archived bots.
    func botUnreadSnapshots(isAppInBackground: Bool? = nil) -> [UIStateConsistencyAuditor.BotUnreadSnapshot] {
        let background = isAppInBackground ?? AppForeground.shared.isBackground
        return bots.filter { !$0.isReadOnlyArchive && !$0.isHidden }.map { bot in
            UIStateConsistencyAuditor.BotUnreadSnapshot(
                botID: bot.id,
                botName: bot.name,
                unreadCount: bot.unreadCount,
                isVisibleInActiveForegroundChat: !background && showsDirectChat(bot)
            )
        }
    }

    /// Audits foreground unread badge consistency and records any contradictions through `diagnostics`.
    @discardableResult
    func auditForegroundUnreadConsistency(
        now date: Date? = nil,
        isAppInBackground: Bool? = nil,
        diagnostics: UIClickDiagnostics = .shared
    ) -> [UIStateConsistencyAuditor.Finding] {
        diagnostics.auditBotUnreads(botUnreadSnapshots(isAppInBackground: isAppInBackground), now: date ?? now())
    }
}
