import Foundation

extension AppStore {
    enum Submission {
        static let journalCore = "herdrJournalCore"
        static let replyCore = "submissionReplyCore"
        static let replyID = "submissionReplyID"
        static let choiceCard = "submissionChoiceCard"
        static let endpoint = "submissionEndpoint"
        static let abandoned = "Stopped checking. This message may already have run. Check the original workspace before sending again."
        static let server = "submissionServer"
        static let model = "submissionModel"
        static let template = "submissionTemplate"
        static let reconcileOnly = "submissionReconcileOnly"
        static let legacy = "submissionLegacy"
        static let attempted = "submissionAttempted"
        static let reconnect = "submissionReconnect"
        static let problem = "submissionProblem"
        static let reason = "workspaceWaitReason"

        static func shouldReconcile(_ error: Error) -> Bool {
            switch error {
            case HerdrClient.Failure.personQueueUnconfirmed, HerdrClient.Failure.unconfirmedDelivery, is DecodingError:
                return true
            default:
                return HerdrClient.canResumeRead(after: error)
            }
        }
    }

    func usesWorkspaceQueue(_ bot: Bot) -> Bool {
        guard bot.backend == .herdr, bot.sampleProfile == nil, !bot.isReadOnlyArchive else { return false }
        let server = herdrServer(for: bot)
        guard botQueueCores[server] != nil else { return false }
        if bridgeCoordinates(bot) || launchWorkEnabled { return true }
        guard let copy = TeamSync.copies(in: defaults, server: server.id)[bot.id.uuidString.lowercased()] else { return false }
        return copy.removed != true
    }

    func canSubmitToWorkspace(_ user: ChatMessage, bot: Bot) -> Bool {
        guard user.role == .user, !user.isDraftSend, !user.isDraftApproval,
              user.metadata[ChoiceReply.cardKey] == nil || user.isChoiceReply,
              tracksPredecessor(of: user, in: bot),
              user.metadata[SteerKey.steer] == nil else { return false }
        return user.metadata[Submission.server] != nil || usesWorkspaceQueue(bot)
    }

    func pinSubmission(_ user: ChatMessage, bot: Bot) {
        guard user.metadata[Submission.server] == nil else { return }
        let server = herdrServer(for: bot)
        user.metadata[Submission.server] = user.metadata[TurnWaitCopy.promptServer] ?? server.id
        if user.metadata[Submission.endpoint] == nil { user.metadata[Submission.endpoint] = Self.placeKey(server) }
        let copy = TeamSync.copies(in: defaults, server: herdrServer(for: bot).id)[bot.id.uuidString.lowercased()]
        user.metadata[Submission.model] = TeamSync.localModel(herdrModel(for: bot), copy: copy)
        user.metadata[Submission.template] = herdrTemplate(for: bot) ?? ""
        // Pin the original journal target across retries and launch changes. Local
        // quotes without a workspace identity keep their inline excerpt.
        if let id = user.replyToID, let source = bot.messages.first(where: { $0.id == id && $0.role == .assistant }),
           let journal = HerdrJournalReceipt(source), journal.serverID == server.id,
           let core = source.metadata[Submission.journalCore], !core.isEmpty {
            user.metadata[Submission.replyCore] = core
            user.metadata[Submission.replyID] = String(journal.id)
        }
        if user.isChoiceReply, let key = user.metadata[ChoiceReply.cardKey],
           let id = user.replyToID, let source = bot.messages.first(where: { $0.id == id && $0.role == .assistant }),
           let ordinal = ChoiceLifecycle.cardOrdinal(forKey: key, in: source.content) {
            user.metadata[Submission.choiceCard] = String(ordinal)
        }
    }

    func matchesSubmission(_ user: ChatMessage, server: HerdrServer) -> Bool {
        user.metadata[Submission.server] == server.id && user.metadata[Submission.endpoint] == Self.placeKey(server)
    }

    /// The local claim covers only the upload. A crash or lost response repeats the same
    /// bot-scoped key. Only the workspace may decide when to start a turn.
    func uploadSubmission(_ next: QueuedNextMessage, bot: Bot) {
        let user = next.bubble
        let server = herdrServer(for: bot)
        guard !turns.saveFailing, !herdrMovingWork.contains(bot.id),
              user.metadata[Submission.problem] == nil,
              let index = turns.nextMessages.firstIndex(where: { $0.id == next.id }),
              turns.submittingDirectFollowUps.insert(user.id).inserted else { return }
        armWorkspaceReceipt(user, bot: bot)
        turns.nextMessages[index].submissionAttempts += 1
        if user.metadata[Submission.server] == nil { user.metadata[Submission.legacy] = "1" }
        pinSubmission(user, bot: bot)
        guard matchesSubmission(user, server: server), saveNow() == nil else {
            turns.submittingDirectFollowUps.remove(user.id)
            user.metadata[Submission.problem] = "Check the original workspace and local storage."
            objectWillChange.send()
            return
        }
        Task { [weak self] in
            guard let self else { return }
            defer { turns.submittingDirectFollowUps.remove(user.id) }
            guard herdrServer(for: bot) == server, matchesSubmission(user, server: server) else {
                user.metadata[Submission.problem] = "Restore the original workspace connection before retrying."
                objectWillChange.send()
                return
            }
            let previouslyAttempted = user.metadata[Submission.attempted] != nil
            do {
                let client = try herdrClient(for: server)
                let lookup = "/api/bots/\(bot.id.uuidString.lowercased())/messages/by-client/\(user.id.uuidString)"
                var reconciled: HerdrClient.MessageDelivery?
                if previouslyAttempted {
                    do { reconciled = try await HerdrClient.withDeliveryTransport { try await client.get(lookup) } }
                    catch HerdrClient.Failure.http(404, _) { /* Repeat only the same durable key. */ }
                }
                var replyTo: (id: Int, core: String)?
                if let id = user.metadata[Submission.replyID].flatMap(Int.init), let core = user.metadata[Submission.replyCore] {
                    replyTo = (id, core)
                }
                let supportsChoiceReply = botChoiceReplyServers.contains(server)
                let choiceReply: HerdrClient.ChoiceReplyPayload?
                let modelText: String
                if user.isChoiceReply {
                    if supportsChoiceReply {
                        choiceReply = HerdrClient.ChoiceReplyPayload(
                            card: user.metadata[Submission.choiceCard].flatMap(Int.init),
                            cardKey: user.metadata[ChoiceReply.cardKey],
                            quote: user.metadata[ChoiceReply.quoteKey]
                        )
                        modelText = user.modelText(includingQuote: false)
                    } else {
                        // Older bot_message_queue servers reject unknown fields and match choice clicks by inline quote.
                        replyTo = nil
                        choiceReply = nil
                        modelText = user.modelText(includingQuote: true)
                    }
                } else {
                    choiceReply = nil
                    modelText = user.modelText(includingQuote: replyTo == nil)
                }
                let text = modelText.isEmpty && !user.attachments.isEmpty ? "Read the attached files." : modelText
                let result: HerdrClient.MessageDelivery
                if let reconciled { result = reconciled }
                else {
                    let reconcileOnly = user.metadata[Submission.reconcileOnly] != nil
                    if !reconcileOnly { try validateArtifactAccess(user, botID: bot.id) }
                    let files = reconcileOnly ? [] : try user.attachments.map(attachmentEncoder.taskFile(for:))
                    try HerdrClient.TaskFile.validate(files)
                    try HerdrClient.validateMessage(text, limit: files.isEmpty ? HerdrClient.messageBytes : 12 * 1024)
                    if !bridgeCoordinates(bot), launchWorkEnabled {
                        guard try await ensureTeam(server) else { throw HerdrClient.Failure.personQueueUnconfirmed }
                    }
                    guard herdrServer(for: bot) == server, bots.contains(where: { $0 === bot }),
                          turns.nextMessages.contains(where: { $0.id == next.id }) else { return }
                    let previous = user.metadata[Self.herdrTaskIDKey]
                    if let previous, !previous.hasPrefix(server.id + ":") { throw HerdrClient.Failure.personQueueUnconfirmed }
                    let legacyID = previous.flatMap { Int($0.dropFirst(server.id.count + 1)) }
                    let legacyTime = user.metadata[Submission.legacy] == nil ? nil : Int64(user.createdAt.timeIntervalSince1970 * 1000)
                    user.metadata[Submission.attempted] = "1"
                    guard saveNow() == nil else { throw CocoaError(.fileWriteUnknown) }
                    let botID = bot.id, userID = user.id
                    let template = user.metadata[Submission.template], model = user.metadata[Submission.model]
                    let queueOnly = user.metadata[TurnWaitCopy.explicitQueue] == "1"
                    result = try await HerdrClient.withDeliveryTransport { [replyTo, choiceReply] in
                        try await client.enqueue(bot: botID, id: userID, text: text, files: files,
                                                 template: template, model: model, replyTo: replyTo, choiceReply: choiceReply,
                                                 legacyTaskID: legacyID, legacyCreatedMs: legacyTime, reconcileOnly: reconcileOnly, queueOnly: queueOnly)
                    }
                }
                guard let task = result.taskId, user.workspaceStatus.map({ $0.taskId == task }) ?? true
                else { throw HerdrClient.Failure.personQueueUnconfirmed }
                guard herdrServer(for: bot) == server, bots.contains(where: { $0 === bot }),
                      let index = bot.messages.firstIndex(where: { $0 === user }),
                      turns.nextMessages.contains(where: { $0.id == next.id }) else { return }
                let row = ChatMessage(role: .assistant, content: "", createdAt: now(),
                                      metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
                let turn = HerdrClient.Turn(core: "", address: "", createdMs: 0, after: task - 1,
                                            launched: false, personQueued: true, taskID: task)
                var receipt = HerdrDeliveryReceipt(server: server.id, turn: turn, text: text)
                receipt.botID = bot.id
                row.deliveryReceipt = receipt
                row.workspaceQuestion = user
                if !user.workspaceRetired && user.workspaceStatus == nil { user.workspaceLine = "Message received." }
                user.confirmWorkspaceTask(task, server: server.id)
                user.metadata[Submission.reconnect] = nil
                endWait(user, in: bot)
                TurnWaitCopy.clearDestination(of: user)
                bot.messages.insert(row, at: index + 1)
                updateHerdrDelivery(.queued, for: row, in: bot)
                turns.nextMessages.removeAll { $0.id == next.id }
                objectWillChange.send()
                if saveNow() == nil { recordNextMessage(next, .removed) }
                recoverAcceptedReply(in: bot, row: row)
                sendQueuedNextMessage()
            } catch {
                let transient = Submission.shouldReconcile(error)
                if TurnOutcome.classify(error: error).ambiguous || transient {
                    user.metadata[Submission.reconnect] = "1"
                    if transient || user.metadata[Submission.attempted] != nil {
                        scheduleSubmissionRetry(id: next.id, failures: next.submissionAttempts, server: server)
                    }
                } else if !previouslyAttempted && user.metadata[Submission.reconcileOnly] == nil {
                    user.metadata[Submission.attempted] = nil
                }
                if user.workspaceStatus == nil { user.workspaceLine = nil }
                user.metadata[Submission.problem] = error.localizedDescription
                objectWillChange.send()
                save()
            }
        }
    }

    /// A single lost request can leave both the network path and the roster healthy.
    /// Re-enter the normal queue so a lost acknowledgement is looked up before another POST.
    private func scheduleSubmissionRetry(id: UUID, failures: Int, server: HerdrServer) {
        guard sendRetryDelays.indices.contains(failures) else { return }
        let delay = sendRetryDelays[failures]
        Task { [weak self, sendRetrySleep] in
            do { try await sendRetrySleep(delay) } catch { return }
            guard let self, !turns.pathDown, !turns.saveFailing, storeRestoreOffer == nil,
                  let next = turns.nextMessages.first(where: { $0.id == id }),
                  next.submissionAttempts == failures + 1, !next.restored,
                  next.bubble.metadata[Submission.problem] != nil,
                  next.bubble.metadata[Submission.reconnect] != nil,
                  let bot = next.conversation as? Bot, bots.contains(where: { $0 === bot }),
                  herdrServer(for: bot) == server, matchesSubmission(next.bubble, server: server) else { return }
            next.bubble.metadata[Submission.problem] = nil
            objectWillChange.send()
            sendQueuedNextMessage(on: server)
        }
    }

    func reconcileSubmissions(on server: HerdrServer? = nil) {
        let pending = turns.nextMessages.filter { item in
            guard item.bubble.metadata[Submission.reconnect] != nil else { return false }
            guard let server else { return true }
            return item.bubble.metadata[Submission.server] == server.id
        }
        guard !turns.nextMessages.isEmpty, server != nil || !pending.isEmpty else { return }
        for item in pending { item.bubble.metadata[Submission.problem] = nil }
        sendQueuedNextMessage(on: server)
    }

    func retrySubmission(_ user: ChatMessage) {
        user.metadata[Submission.problem] = nil
        objectWillChange.send()
        sendQueuedNextMessage()
    }

    func abandonSubmission(_ user: ChatMessage) {
        guard storeRestoreOffer == nil, user.metadata[Submission.problem] != nil,
              user.metadata[Submission.attempted] != nil, !turns.submittingDirectFollowUps.contains(user.id),
              let next = turns.nextMessages.first(where: { $0.bubble === user && $0.kind == .turn }),
              !next.conversation.messages.contains(where: { $0.metadata[TurnKey.forUser] == user.id.uuidString }),
              recordNextMessage(next, .removed, returnWarning: Submission.abandoned) else { return }
        turns.nextMessages.removeAll { $0.id == next.id }
        user.retireWorkspaceStatus()
        giveBackBubble(next, warning: Submission.abandoned)
        objectWillChange.send()
        if saveNow() == nil { sendQueuedNextMessage() }
    }

    func canCancelSubmission(_ user: ChatMessage, in conversation: (any Conversation)? = nil) -> Bool {
        guard user.role == .user,
              HerdrMessageDelivery(user) == .queued,
              user.metadata[Submission.server] != nil,
              !user.workspaceRetired,
              let bot = (conversation as? Bot) ?? (self.conversation(containing: user.id) as? Bot),
              let receipt = bot.messages.first(where: { $0.metadata[TurnKey.forUser] == user.id.uuidString })?.deliveryReceipt,
              receipt.taskID != nil, receipt.botID == bot.id,
              receipt.server == herdrServer(for: bot).id else { return false }
        return true
    }

    func serverQueuedCancelTarget(in messages: [ChatMessage], conversation: (any Conversation)? = nil) -> ChatMessage? {
        messages.reversed().first { canCancelSubmission($0, in: conversation) }
    }

    func cancelSubmission(_ user: ChatMessage) {
        guard let bot = conversation(containing: user.id) as? Bot,
              let receipt = bot.messages.first(where: { $0.metadata[TurnKey.forUser] == user.id.uuidString })?.deliveryReceipt,
              let task = receipt.taskID, receipt.botID == bot.id,
              receipt.server == herdrServer(for: bot).id else { return }
        Task {
            do {
                let server = herdrServer(for: bot)
                guard matchesSubmission(user, server: server), receipt.server == server.id else {
                    errorMessage = "Restore the original workspace connection before cancelling."
                    return
                }
                let client = try herdrClient(for: server)
                let result: HerdrClient.CancelResult = try await client.post("/api/bots/\(bot.id.uuidString.lowercased())/messages/\(task)/cancel", [:])
                if result.cancelled {
                    user.retireWorkspaceStatus()
                    objectWillChange.send()
                }
                else { errorMessage = "The workspace could no longer cancel this message." }
            } catch { errorMessage = error.localizedDescription }
        }
    }
}
