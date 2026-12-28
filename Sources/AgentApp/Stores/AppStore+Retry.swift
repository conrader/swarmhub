import Foundation

/// Retry sends a reply that was not sent once more, into the same row; rounds a quit interrupted are marked, never resumed.
extension AppStore {
    // MARK: Retry

    func idempotentRetryRow(for user: ChatMessage, in conversation: (any Conversation)?) -> ChatMessage? {
        guard user.role == .user, user.metadata[TurnKey.deliveryRetryTarget] != nil,
              let conversation = conversation ?? self.conversation(containing: user.id), conversation is Bot,
              let row = conversation.messages.last(where: {
                  $0.metadata[TurnKey.forUser] == user.id.uuidString && $0.metadata[TurnKey.deliveryRetryTarget] != nil
              }), canRetry(row, in: conversation) else { return nil }
        return row
    }

    func clearDeliveryRetryTarget(for row: ChatMessage, in conversation: any Conversation) {
        row.metadata[TurnKey.deliveryRetryTarget] = nil
        guard let user = trigger(of: row, in: conversation) else { return }
        if !conversation.messages.contains(where: {
            $0.metadata[TurnKey.forUser] == user.id.uuidString && $0.metadata[TurnKey.deliveryRetryTarget] != nil
        }) {
            user.metadata[TurnKey.deliveryRetryTarget] = nil
        }
    }

    /// Offered on a `notSent` or idle, settled `incomplete` reply row: in a bot chat any such row; in a group only a current member's newest row.
    func canRetry(_ row: ChatMessage) -> Bool {
        guard isRetryableState(row), let conversation = conversation(containing: row.id) else { return false }
        return canRetry(row, in: conversation)
    }

    private func isRetryableState(_ row: ChatMessage) -> Bool {
        guard row.metadata[GoalKey.attempt] == nil, row.role == .assistant else { return false }
        return row.turnState == .notSent || (row.turnState == .incomplete && !row.isStreaming && !row.checkingSavedReply)
    }

    /// `canRetry` for a row already known to be in `conversation`, without searching every chat for it.
    func canRetry(_ row: ChatMessage, in conversation: any Conversation) -> Bool {
        guard isRetryableState(row) else { return false }
        if row.turnState == .incomplete, !isIdle(conversation) { return false }
        guard let user = trigger(of: row, in: conversation),
              DraftCard.permitsLegacyDelivery(user, in: conversation),
              !isSteeredContinuation(row, trigger: user, in: conversation) else { return false }
        if let delivery = HerdrMessageDelivery(user), delivery.blocksRetry {
            // A lost submission receipt has no task ID to look up. Retrying this row still requires
            // the existing duplicate-delivery confirmation. A tracked queue entry owns its own recovery.
            guard delivery == .unconfirmed, row.metadata[TurnKey.ambiguous] == "1", row.deliveryReceipt == nil else { return false }
        }
        if row.turnState == .incomplete && user.isDraftSend { return false }
        if let group = conversation as? GroupChat {
            guard let id = row.authorID, group.memberIDs.contains(id), let bot = bots.first(where: { $0.id == id }),
                  !bot.isReadOnlyArchive, (try? backend(for: bot)) != nil else { return false }
            return row.metadata[TurnKey.deliveryRetryTarget] != nil
                || (row.metadata[TurnKey.why] == "session changed" && needsDuplicateDeliveryConfirmation(row))
                || group.messages.last { $0.role == .assistant && $0.authorID == id } === row
        }
        guard let bot = conversation as? Bot, !bot.isReadOnlyArchive else { return false }
        return (try? backend(for: bot)) != nil
    }

    /// A split reply (or empty placeholder moved below delivered guidance) shares its original prompt's `forUser`.
    /// Retrying it would replay the original prompt without the later guidance.
    private func isSteeredContinuation(_ row: ChatMessage, trigger: ChatMessage, in conversation: any Conversation) -> Bool {
        if row.continuedAt != nil { return true }
        if let part = row.metadata[TurnKey.part], part != "1" { return true }
        guard let rowIndex = conversation.messages.firstIndex(where: { $0 === row }) else { return false }
        if let forUser = row.metadata[TurnKey.forUser],
           conversation.messages[..<rowIndex].contains(where: { $0.role == .assistant && $0.authorID == row.authorID && $0.metadata[TurnKey.forUser] == forUser }) {
            return true
        }
        if conversation is Bot, let userIndex = conversation.messages[..<rowIndex].firstIndex(where: { $0 === trigger }) {
            let intervened = conversation.messages[(userIndex + 1)..<rowIndex]
            if intervened.contains(where: { $0.role == .user && $0.metadata[SteerKey.steer] == "delivered" }) { return true }
        }
        return false
    }

    /// The user row a reply row answers.
    func trigger(of row: ChatMessage, in conversation: any Conversation) -> ChatMessage? {
        if let id = row.metadata[TurnKey.forUser].flatMap(UUID.init(uuidString:)), let user = conversation.messages.first(where: { $0.id == id }) { return user }
        guard let index = conversation.messages.firstIndex(where: { $0.id == row.id }) else { return nil }
        return conversation.messages[..<index].last { $0.role == .user && !$0.isSteer && $0.presentation == .text }
    }

    /// Retry on a `notSent` or `incomplete` row: claims the chat's slot and sends the message it answers again, into the same row.
    /// A row whose message may have reached the server (`ambiguous` or `incomplete`) needs a second tap to confirm.
    func needsDuplicateDeliveryConfirmation(_ row: ChatMessage) -> Bool {
        HerdrClient.DeliveryTarget.decode(row.metadata[TurnKey.deliveryRetryTarget]) == nil
            && (row.turnState == .incomplete || row.metadata[TurnKey.ambiguous] == "1")
    }

    func retry(_ row: ChatMessage, sendAnyway: Bool = false) {
        guard canRetry(row), let conversation = conversation(containing: row.id), isIdle(conversation) else { return }
        let group = conversation as? GroupChat
        guard let bot = group.flatMap({ _ in row.authorID.flatMap { id in bots.first { $0.id == id } } }) ?? (conversation as? Bot),
              let trigger = trigger(of: row, in: conversation) else { return }
        if needsDuplicateDeliveryConfirmation(row), row.metadata[TurnKey.retry] != "confirm", !sendAnyway {
            row.metadata[TurnKey.retry] = "confirm"; return
        }
        if let full = turnCapacityProblem(for: [bot]) { presentError(full, reason: .capacity, bot: bot); return }
        guard let activeBackend = try? backend(for: bot) else { return }
        let payload: (images: [String], files: [HerdrClient.TaskFile])
        do {
            try validateArtifactAccess(trigger, botID: bot.id)
            payload = try attachmentEncoder.retryPayload(trigger.attachments, workspace: activeBackend is HerdrBackend)
        } catch {
            addWarning("\(bot.name): \(error.localizedDescription) Nothing was sent.", in: conversation, after: row)
            save()
            return
        }
        let ledger = "\(ObjectIdentifier(conversation).hashValue)|\(bot.id)|\(trigger.id)"
        guard turns.retryLedger.insert(ledger).inserted else { return }
        let run = group.map { GroupRun(groupID: $0.id) }
        let turn = beginTurn(in: conversation, bot: bot, assistant: row, groupRun: run), token = turn.token
        row.metadata[TurnKey.retry] = nil
        if let bot = conversation as? Bot { dismissHerdrDeliveryNotice(for: bot) }
        chatScroll.personSent(conversation.id)
        objectWillChange.send()
        turn.task = Task { [weak self] in
            guard let self else { return }
            await performRetry(row, bot: bot, trigger: trigger, conversation: conversation, group: group, run: run, token: token, activeBackend: activeBackend, images: payload.images, files: payload.files)
            turns.retryLedger.remove(ledger)
            releaseSlot(token)
            objectWillChange.send(); save()
        }
    }

    private func performRetry(_ row: ChatMessage, bot: Bot, trigger: ChatMessage, conversation: any Conversation, group: GroupChat?, run: GroupRun?, token: UUID,
                              activeBackend: any AgentBackend, images: [String], files: [HerdrClient.TaskFile]) async {
        guard !Task.isCancelled, isCurrent(token), !(run?.stopped ?? false),
              row.turnState == .notSent || row.turnState == .incomplete else { return }
        if let group, let run {
            group.activeMemberID = bot.id
            await groupTurn(bot: bot, group: group, run: run, token: token, images: images, trigger: trigger, reusing: row, preparedFiles: files)
            return
        }
        let priorReply = ReplySnapshot(row)
        priorReply.prepareForRetry(row)
        if let herdr = activeBackend as? HerdrBackend { row.metadata[TurnKey.agent] = herdr.client.sendTransportStatus.code }
        if let failure = saveBeforeSending() {
            restoreRefusedRetry(row, snapshot: priorReply, failure: failure, bot: bot, in: conversation)
            return
        }
        let herdr = activeBackend is HerdrBackend
        let history = chatHistory(conversation, upTo: trigger, excluding: row, inlineFiles: !herdr)
        await runChatTurn(bot: bot, conversation: conversation, assistant: row, history: history, images: herdr ? [] : images, systemPrompt: bot.outboundPersona,
                          backend: activeBackend, token: token, files: files)
    }

    struct ReplySnapshot {
        let state: TurnState
        let metadata: [String: String]
        let content: String
        let activity: ToolActivity?
        let publishedResults: HerdrReplyResults?
        let lastTextAt: Date?
        let deliveryReceipt: HerdrDeliveryReceipt?
        let runSummary: RunSummary?

        init(_ row: ChatMessage) {
            state = row.turnState ?? .notSent
            metadata = row.metadata
            content = row.content
            activity = row.activity
            publishedResults = row.publishedResults
            lastTextAt = row.lastTextAt
            deliveryReceipt = row.deliveryReceipt
            runSummary = row.runSummary
        }

        func prepareForRetry(_ row: ChatMessage) {
            row.content = ""
            row.activity = nil
            row.publishedResults = nil
            row.lastTextAt = nil
            row.deliveryReceipt = nil
            row.runSummary = nil
            row.turnState = .incomplete
            row.isStreaming = true
            [TurnKey.why, TurnKey.ambiguous, TurnKey.retry, TurnKey.end, TurnKey.agent, TurnKey.acceptedAt, "status"].forEach { row.metadata[$0] = nil }
        }

        func restore(_ row: ChatMessage) {
            row.content = content
            row.activity = activity
            row.publishedResults = publishedResults
            row.lastTextAt = lastTextAt
            row.deliveryReceipt = deliveryReceipt
            row.runSummary = runSummary
            row.metadata = metadata
            row.turnState = state
            row.isStreaming = false
        }
    }

    func restoreRefusedRetry(_ row: ChatMessage, snapshot: ReplySnapshot, failure: BackendError, bot: Bot, in conversation: any Conversation) {
        snapshot.restore(row)
        addWarning("\(bot.name): \(failure.localizedDescription) The retry did not start.", in: conversation, after: row)
    }

    func releaseSlot(_ token: UUID) {
        guard turn(token: token) != nil else { return }
        endTurn(token)
        sendQueuedNextMessage()
    }

    // MARK: Launch recovery

    /// Groups whose round was on disk at launch: everyone not asked gets
    /// a `notSent` row (why `quit`) and one line. Nothing is sent. A group whose own turn already runs is left alone.
    func recoverInterruptedRounds() {
        for group in groups where turns.roundsAtLaunch.contains(group.id) && isIdle(group) {
            guard let round = group.round else { continue }
            var remaining = round.remaining
            if let active = round.active, !group.messages.contains(where: { $0.authorID == active && $0.metadata[TurnKey.forUser] == round.userMessageID.uuidString }) {
                remaining.insert(active, at: 0)
            }
            let trigger = group.messages.first { $0.id == round.userMessageID } ?? group.messages.last { $0.role == .user }
            if let trigger { markSkipped(remaining, in: group, trigger: trigger, why: "quit") }
            group.round = nil
        }
        turns.roundsAtLaunch = []
        save()
    }
}
