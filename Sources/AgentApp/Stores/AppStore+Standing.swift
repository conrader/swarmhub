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
}
