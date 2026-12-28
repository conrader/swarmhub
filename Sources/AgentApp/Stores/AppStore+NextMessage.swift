import Foundation

/// A failed steer's text (or a review's notes) waiting for the running turn to end. P38 E: kept in the run ledger too
/// (`AppStore+QueueRecovery.swift`); `restored` entries came back from a quit and wait for the launch reconcile.
struct QueuedNextMessage {
    var id = UUID()
    let conversation: any Conversation
    let bubble: ChatMessage
    var kind: NextMessageRecord.Kind = .steer
    var anchorID: UUID
    /// Only the original live reply may take this waiting message as guidance. Relaunch uses the normal queue.
    var startupTarget: StartupSteerTarget?
    var predecessor: QueuePredecessor
    var restored = false
    var submissionAttempts = 0
    init(id: UUID = UUID(), conversation: any Conversation, bubble: ChatMessage, kind: NextMessageRecord.Kind = .steer, anchorID: UUID? = nil,
         predecessor: QueuePredecessor = .conversation, restored: Bool = false) {
        self.id = id; self.conversation = conversation; self.bubble = bubble; self.kind = kind; self.anchorID = anchorID ?? bubble.id
        self.predecessor = predecessor; self.restored = restored
    }
}

struct PendingQueuedSendEdit: Equatable, Sendable {
    let id = UUID()
    let botID: UUID
    let claimID: UUID
}

/// P32 item 9: a steer that was not delivered ("failed") offers "Send as next message". Its text goes out as a normal
/// message in the same chat, thread or group: at once when nothing runs, else once the running turn or round ends.
/// The original user row becomes the trigger for its own turn.
extension AppStore {
    /// The button captures the claim ID so an old click cannot remove a newer send of the same row.
    func waitingDirectClaim(for bubble: ChatMessage) -> QueuedNextMessage? {
        guard storeRestoreOffer == nil, bubble.role == .user, !bubble.isSteer, bubble.metadata[Submission.attempted] == nil,
              bubble.metadata[TurnWaitCopy.key] == "waiting", !turns.inFlightSteers.contains(bubble.id), !turns.submittingDirectFollowUps.contains(bubble.id),
              let next = turns.nextMessages.first(where: { $0.bubble === bubble }),
              next.kind == .turn, next.predecessor != .conversation, let bot = next.conversation as? Bot,
              bots.contains(where: { $0 === bot }), bot.messages.contains(where: { $0 === bubble }),
              !bot.messages.contains(where: { $0.role == .assistant && $0.metadata[TurnKey.forUser] == bubble.id.uuidString })
        else { return nil }
        return next
    }

    func editableQueuedSend(_ claim: QueuedNextMessage) -> Bool {
        let row = claim.bubble
        // Returning a predecessor would also return its dependent sends.
        return waitingDirectClaim(for: row)?.id == claim.id && !row.isDraftSend
            && row.metadata[GoalKey.attempt] == nil && row.metadata[HerdrBotRelay.Key.kind] == nil
            && row.metadata[ChoiceReply.cardKey] == nil
            && !turns.nextMessages.contains { $0.conversation === claim.conversation && $0.predecessor == .message(row.id) }
    }

    func requestQueuedSendEdit(_ claim: QueuedNextMessage) {
        guard editableQueuedSend(claim), let bot = claim.conversation as? Bot else { return }
        pendingQueuedSendEdit = PendingQueuedSendEdit(botID: bot.id, claimID: claim.id)
    }

    func takeQueuedSendForEditing(_ claim: QueuedNextMessage) -> [ChatAttachment]? {
        guard editableQueuedSend(claim), let bot = claim.conversation as? Bot else { return nil }
        let attachments: [ChatAttachment]
        do {
            attachments = try attachmentEncoder.copyForDraft(claim.bubble.attachments)
        } catch {
            presentError(error.localizedDescription, reason: .attachment, bot: bot)
            return nil
        }
        guard cancelQueuedSend(claim, returnWarning: TurnWaitCopy.returnedToComposer) else {
            discardAttachments(attachments)
            return nil
        }
        return attachments
    }

    func queuedSteerTarget(for claim: QueuedNextMessage) -> ConversationTurn? {
        guard editableQueuedSend(claim), let bot = claim.conversation as? Bot,
              turns.nextMessages.first(where: { $0.conversation === bot })?.id == claim.id,
              claim.bubble.replyToID == nil, claim.bubble.attachments.isEmpty,
              claim.bubble.metadata[TurnWaitCopy.promptServer] == nil,
              !claim.bubble.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              !herdrMovingWork.contains(bot.id), !herdrWaits(bot).waits, let turn = turn(in: bot),
              turn.steerAvailable, !turn.stopping, turn.backend != nil, turn.assistant != nil
        else { return nil }
        return turn
    }

    @discardableResult func steerQueuedSend(_ claim: QueuedNextMessage) -> Bool {
        guard let turn = queuedSteerTarget(for: claim), let bot = claim.conversation as? Bot else { return false }
        let guidance = ChatMessage(role: .user, content: claim.bubble.content, authorID: claim.bubble.authorID)
        return steer(guidance, bot: bot, turn: turn) { [self] in
            guard cancelQueuedSend(claim, returnWarning: TurnWaitCopy.promotedToSteer) else { return false }
            claim.bubble.metadata[SteerKey.steer] = "draftReturned"
            save()
            return true
        }
    }

    @discardableResult func cancelQueuedSend(_ claim: QueuedNextMessage, returnWarning: String = TurnWaitCopy.cancelled) -> Bool {
        guard waitingDirectClaim(for: claim.bubble)?.id == claim.id else { return false }
        var returned = [claim], claimIDs: Set<UUID> = [claim.id], bubbleIDs: Set<UUID> = [claim.bubble.id]
        // Resolve only descendants. Cancelling a wait must never launch other ready work.
        for next in turns.nextMessages where next.conversation === claim.conversation {
            guard case .message(let prior) = next.predecessor, bubbleIDs.contains(prior),
                  waitingDirectClaim(for: next.bubble)?.id == next.id,
                  resolvePredecessor(for: next, removing: claimIDs) == .giveBack else { continue }
            returned.append(next)
            claimIDs.insert(next.id)
            bubbleIDs.insert(next.bubble.id)
        }
        func warning(for id: UUID) -> String {
            id == claim.id ? returnWarning : TurnWaitCopy.predecessorNotConfirmed
        }
        if persistenceEnabled {
            do {
                let ledger = try journal()
                let records = try ledger.records(NextMessageRecord.self, kind: Self.nextMessageKind)
                let claims = records.filter { bubbleIDs.contains($0.anchorID) && $0.state != .removed }
                guard claims.count == returned.count, claims.allSatisfy({ claimIDs.contains($0.id) && $0.state == .waiting }) else {
                    throw BackendError.unavailable("The queued send changed. Reopen the chat before trying again.")
                }
                try ledger.putMany(claims.map { record in
                    var copy = record
                    copy.state = .removed
                    copy.returnWarning = warning(for: copy.id)
                    return (id: copy.id.uuidString, value: copy)
                }, kind: Self.nextMessageKind)
            } catch {
                errorMessage = "Could not save the message queue: \(error.localizedDescription)"
                UIClickDiagnostics.shared.recordUIError(
                    domain: "message_queue",
                    error: error.localizedDescription,
                    action: "cancel_queued_send",
                    userVisible: true
                )
                return false
            }
        }
        turns.nextMessages.removeAll { claimIDs.contains($0.id) }
        for next in returned { giveBackBubble(next, warning: warning(for: next.id)) }
        objectWillChange.send()
        save()
        return true
    }

    /// Shown under a failed steer bubble that is not already waiting (a "next" left over from a quit counts as failed).
    func canSendAsNextMessage(_ bubble: ChatMessage, in knownConversation: Conversation? = nil) -> Bool {
        guard bubble.role == .user, let state = bubble.metadata[SteerKey.steer] else { return false }
        let waiting = turns.nextMessages.contains { $0.bubble === bubble }
        return (state == "failed" || state == "next" && !waiting) && (knownConversation ?? conversation(containing: bubble.id)) != nil
    }

    func resendTitle(for bubble: ChatMessage) -> String {
        bubble.metadata[TurnWaitCopy.predecessorRetry] == "1" ? "Retry" : SteerCopy.sendAsNext
    }

    /// "Send as next message" pressed. False when the bubble is not a failed steer or its chat can't send.
    @discardableResult func sendAsNextMessage(_ bubble: ChatMessage) -> Bool {
        guard canSendAsNextMessage(bubble), let conversation = conversation(containing: bubble.id) else { return false }
        bubble.discardQuickAcknowledgement()
        bubble.metadata[SteerKey.explicitNext] = "1"
        bubble.metadata[SteerKey.steer] = "next"
        guard enqueueNextMessage(QueuedNextMessage(conversation: conversation, bubble: bubble)) else { bubble.metadata[SteerKey.steer] = "failed"; return false }
        bubble.metadata[TurnWaitCopy.predecessorRetry] = nil
        chatScroll.personSent(conversation.id)
        objectWillChange.send(); save()
        sendQueuedNextMessage()
        return true
    }

    /// Sends the oldest waiting text when no turn runs; called again whenever a turn or round ends. A chat that can no
    /// longer send puts its bubble back to "failed" (the button returns) and the next one is tried.
    /// The ledger records submission before dispatch. Restored entries also wait for launch reconciliation.
    /// P39: per chat. Each chat's oldest entry goes once that chat has no turn and the turn limits allow it; a chat's later
    /// entries wait behind its first, and a restored entry holds its own chat only.
    func sendQueuedNextMessage(on workspaceServer: HerdrServer? = nil) {
        guard storeRestoreOffer == nil else { return }
        defer { if workspaceServer == nil { dispatchQueuedGoals() } }
        var held: Set<UUID> = []; var index = 0
        while index < turns.nextMessages.count {
            var next = turns.nextMessages[index]; let key = next.conversation.id
            if let workspaceServer {
                guard let bot = next.conversation as? Bot, herdrServer(for: bot) == workspaceServer,
                      next.kind == .turn, canSubmitToWorkspace(next.bubble, bot: bot) else {
                    held.insert(key); index += 1; continue
                }
            }
            if let bot = next.conversation as? Bot, isSleeping(bot),
               next.bubble.metadata[HerdrBotRelay.Key.kind] != nil || next.bubble.metadata[GoalKey.attempt] != nil {
                index += 1
                continue
            }
            guard !held.contains(key), !next.restored, !turns.submittingDirectFollowUps.contains(next.bubble.id), turns.pendingInterrupts[key] == nil else {
                held.insert(key); index += 1; continue
            }
            // A stale waiting claim can coexist with a Retry or another claim for the same row.
            // Once its own reply exists, the turn (including any Retry) owns delivery.
            if next.kind == .turn, next.conversation is Bot, next.predecessor != .conversation {
                // A reply always lands below its message: walk up from the end only as far as the bubble.
                let id = next.bubble.id.uuidString, bubble = next.bubble
                let hasReply = next.conversation.messages.reversed().prefix { $0 !== bubble }
                    .contains { $0.role == .assistant && $0.metadata[TurnKey.forUser] == id }
                if hasReply || next.bubble.metadata[TurnWaitCopy.key] != "waiting" {
                    endWait(next.bubble, in: next.conversation)
                    objectWillChange.send(); saveNow()
                    guard !turns.saveFailing, recordNextMessage(next, .removed) else { break }
                    turns.nextMessages.remove(at: index)
                    continue
                }
            }
            if !DraftCard.permitsLegacyDelivery(next.bubble, in: next.conversation) {
                let closureWarning = next.bubble.metadata[ChoiceReply.cardKey].flatMap { key in
                    next.conversation.messages.first(where: { $0.id == next.bubble.replyToID && $0.role == .assistant })
                        .flatMap { ChoiceLifecycle.draftClosure(for: $0, key: key) }
                }?.reason(now: now())
                giveBackBubble(next, warning: closureWarning ?? "Email draft held. Review it in the workspace for signed approval.")
                saveNow()
                guard !turns.saveFailing, recordNextMessage(next, .removed) else { return }
                turns.nextMessages.remove(at: index)
                continue
            }
            if next.kind == .turn, let bot = next.conversation as? Bot, canSubmitToWorkspace(next.bubble, bot: bot) {
                // Keep later uploads behind this bot's head, even if it is
                // waiting for a retry. The next pass starts on acknowledgement.
                held.insert(key)
                // A legacy prompt check may already be steering this same message.
                // Its defer drains again after it settles or releases the claim.
                if !turns.checkingPromptQueues.contains(next.id) { uploadSubmission(next, bot: bot) }
                index += 1; continue
            }
            switch resolvePredecessor(for: next) {
            case .ready: break
            case .waiting:
                held.insert(key); index += 1; continue
            case .failed:
                // The earlier message certainly never reached the bot and nothing retries it: the order it guarded is
                // already broken, so this one goes without it (the failed row keeps its Retry) instead of holding the chat.
                var released = next; released.predecessor = .independent
                guard recordNextMessage(released, .waiting) else { held.insert(key); index += 1; continue }
                turns.nextMessages[index] = released; next = released
                addWarning(TurnWaitCopy.predecessorFailed, in: next.conversation, after: next.bubble)
                objectWillChange.send(); save()
            case .giveBack:
                giveBackBubble(next, warning: TurnWaitCopy.predecessorNotConfirmed)
                saveNow()
                guard !turns.saveFailing, recordNextMessage(next, .removed) else { return }
                turns.nextMessages.remove(at: index)
                continue
            }
            guard isIdle(next.conversation), turnCapacityProblem(for: waitingBots(next)) == nil else {
                held.insert(key); index += 1; continue
            }
            if let serverID = next.bubble.metadata[TurnWaitCopy.promptServer], let bot = next.conversation as? Bot {
                checkPromptQueue(next, bot: bot, serverID: serverID)
                held.insert(key); index += 1; continue
            }
            guard recordNextMessage(next, .submitting) else { break }
            turns.nextMessages.remove(at: index)
            if startNextMessage(next) {
                // Retire the queue claim only after the local turn and its retry path are durable.
                // A crash before the save leaves the submission uncertain.
                saveNow()
                guard !turns.saveFailing, recordNextMessage(next, .removed) else { continue }
                held.insert(key); continue
            }
            if turns.saveFailing {
                // Disk commit failed before delivery began: restore the waiting ledger entry rather than retiring it.
                turns.nextMessages.insert(next, at: min(index, turns.nextMessages.count))
                recordNextMessage(next, .waiting)
                break
            }
            recordNextMessage(next, .removed)
            if next.kind == .turn { giveBackBubble(next) } else { next.bubble.metadata[SteerKey.steer] = "failed" }
            objectWillChange.send(); save()
        }
    }

    private func checkPromptQueue(_ next: QueuedNextMessage, bot: Bot, serverID: String) {
        guard turns.checkingPromptQueues.insert(next.id).inserted else { return }
        let isRetry = !promptQueueChecked.insert(next.id).inserted
        Task { [weak self] in
            if isRetry {
                try? await Task.sleep(for: .seconds(2))
            }
            guard let self else { return }
            // Re-enter the normal drain, which only dispatches claims still in the queue.
            defer {
                turns.checkingPromptQueues.remove(next.id)
                if !turns.nextMessages.contains(where: { $0.id == next.id }) {
                    promptQueueChecked.remove(next.id)
                }
                sendQueuedNextMessage()
            }
            guard turns.nextMessages.contains(where: { $0.id == next.id }) else { return }
            guard bots.contains(bot) else {
                turns.nextMessages.removeAll { $0.id == next.id }
                recordNextMessage(next, .removed)
                return
            }
            let server = herdrServer(for: bot)
            guard server.id == serverID else {
                turns.nextMessages.removeAll { $0.id == next.id }
                giveBack(next)
                save()
                return
            }
            guard let client = try? herdrBackend(for: bot).client, let workspace = try? await client.workspace(),
                  workspace.core != nil, herdrServer(for: bot) == server,
                  turns.nextMessages.contains(where: { $0.id == next.id }) else { return }
            // A bridge upgrade can coincide with a session change. Hand the still
            // waiting claim to the bot queue before comparing legacy session IDs.
            if workspace.botMessageQueue == true { botQueueCores[server] = workspace.core }
            if workspace.botChoiceReply == true { botChoiceReplyServers.insert(server) }
            else { botChoiceReplyServers.remove(server) }
            if workspace.steerQueueFallback == true { steerQueueServers.insert(server) }
            else { steerQueueServers.remove(server) }
            if canSubmitToWorkspace(next.bubble, bot: bot) { return }
            let name = bot.herdrAgentName
            let agent = client.liveAgent(named: name, in: workspace)
            if let core = next.bubble.metadata[TurnWaitCopy.busyCore],
               core != workspace.core || next.bubble.metadata[TurnWaitCopy.busyAddress] != agent?.address
                || next.bubble.metadata[TurnWaitCopy.busyCreated] != agent.map({ String($0.createdMs) }) {
                turns.nextMessages.removeAll { $0.id == next.id }
                giveBack(next)
                save()
                return
            }
            if let agent, next.bubble.metadata[TurnWaitCopy.modelSwitch] == "1" {
                guard agent.isIdleForRollover,
                      (try? await client.approvals(for: name).isEmpty) == true,
                      herdrServer(for: bot) == server, turns.nextMessages.contains(where: { $0.id == next.id }) else { return }
            } else if let agent {
                if agent.status?.state == "working", !next.bubble.isDraftSend, next.bubble.metadata[TurnWaitCopy.explicitQueue] != "1",
                   next.bubble.metadata[TurnWaitCopy.busyCore] != nil,
                   next.bubble.metadata[TurnWaitCopy.steerRefused] == nil, workspace.currentTurnSteer == true, let core = workspace.core {
                    await steerIntoServerTurn(next, bot: bot, agent: agent, core: core, client: client, takesFiles: workspace.attachments == true)
                    return
                }
                guard agent.status?.state == "idle" || agent.status?.state == "done" else { return }
            }
            TurnWaitCopy.clearDestination(of: next.bubble)
            promptQueueChecked.remove(next.id)
        }
    }

    /// The bot is busy with work the app did not start (a check-in, a mission cycle, another bot). Instead of waiting
    /// for that work to end, the message joins it, like a steer into an answer the app started. Its files go with it
    /// when the server's Core stages files (`takesFiles`); otherwise a message with files, or one the server turns
    /// down, keeps waiting.
    private func steerIntoServerTurn(_ next: QueuedNextMessage, bot: Bot, agent: HerdrClient.Agent, core: String, client: HerdrClient, takesFiles: Bool) async {
        let user = next.bubble
        let files: [HerdrClient.TaskFile]
        do {
            guard user.attachments.isEmpty || takesFiles else { return }
            try client.checkLaunchRestrictions(of: agent)
            try validateArtifactAccess(user, botID: bot.id)
            files = try user.attachments.map(attachmentEncoder.taskFile(for:))
            try HerdrClient.TaskFile.validate(files)
        } catch {
            UIClickDiagnostics.shared.recordUIError(
                domain: "steer_into_server_turn",
                error: error.localizedDescription,
                action: "prepare_steer_files",
                botID: bot.id,
                botName: bot.name,
                userVisible: false
            )
            return
        }
        guard next.kind == .turn, tracksPredecessor(of: user, in: bot),
              turn(in: bot) == nil, !turns.inFlightSteers.contains(user.id),
              let index = turns.nextMessages.firstIndex(where: { $0.id == next.id }),
              turns.nextMessages.firstIndex(where: { $0.conversation === bot }) == index,
              recordNextMessage(next, .submitting) else { return }
        turns.inFlightSteers.insert(user.id)
        defer { turns.inFlightSteers.remove(user.id) }
        let outcome: String
        let serverID = herdrServer(for: bot).id
        do {
            if let task = try await client.steerCurrentTurn(of: agent, core: core, text: user.modelText.trimmingCharacters(in: .whitespacesAndNewlines), files: files) {
                user.confirmWorkspaceTask(task, server: serverID)
            }
            outcome = "server"
        } catch where steerDeliveryIsUncertain(error) {
            outcome = "uncertain"
        } catch {
            recordNextMessage(next, .waiting)
            UIClickDiagnostics.shared.recordUIError(
                domain: "steer_into_server_turn",
                error: error.localizedDescription,
                action: "steer_current_turn",
                botID: bot.id,
                botName: bot.name,
                userVisible: false
            )
            if case HerdrClient.Failure.http(409, _) = error {
                // This head holds the bot's queue until the pinned agent is idle.
                user.metadata[TurnWaitCopy.steerRefused] = "1"
                save()
            }
            return
        }
        turns.nextMessages.removeAll { $0.id == next.id }
        endWait(user, in: bot)
        TurnWaitCopy.clearDestination(of: user)
        user.metadata[SteerKey.steer] = outcome
        if outcome == "uncertain" {
            reconcileUncertainSteers(in: bot)
        }
        // Only a confirmed steer lets the next message join the same server work.
        if outcome == "server", let follower = turns.nextMessages.firstIndex(where: { $0.conversation === bot }),
           turns.nextMessages[follower].predecessor == .message(user.id) {
            turns.nextMessages[follower].predecessor = .independent
            recordNextMessage(turns.nextMessages[follower], .waiting)
        }
        objectWillChange.send()
        let saveFailure = await saveNowAsync()
        if saveFailure == nil { recordNextMessage(next, .removed) }
    }

    private func startNextMessage(_ next: QueuedNextMessage) -> Bool {
        let user = next.bubble
        guard next.conversation.messages.contains(where: { $0 === user }) else { return false }
        let images: [String]
        do { images = try user.attachments.filter { $0.kind == .image }.map(attachmentEncoder.dataURL(for:)) }
        catch { presentError(error.localizedDescription, reason: .attachment); return false }
        if let group = next.conversation as? GroupChat {
            guard groups.contains(where: { $0 === group }) else { return false }
            let recipients = queuedRecipients(user, in: group)
            guard !recipients.isEmpty, recipients.allSatisfy({ (try? validateArtifactAccess(user, botID: $0)) != nil }) else { return false }
            prepareQueuedRow(next)
            return startGroupRound(group, message: user, recipients: recipients, images: images)
        }
        guard let bot = next.conversation as? Bot, bots.contains(where: { $0 === bot }), !bot.isReadOnlyArchive,
              let activeBackend = try? backend(for: bot),
              (try? validateArtifactAccess(user, botID: bot.id)) != nil else { return false }
        if let attempt = user.metadata[GoalKey.attempt],
           bot.goal?.attempt?.uuidString != attempt || !goalDestinationMatches(bot) { return false }
        prepareQueuedRow(next)
        return startChatTurn(bot: bot, conversation: next.conversation, user: user, images: images, backend: activeBackend)
    }

    private func prepareQueuedRow(_ next: QueuedNextMessage) {
        let conversation = next.conversation, row = next.bubble
        if next.kind == .turn {
            endWait(row, in: conversation)
            return
        }
        // Keep the ID, quote, recipients and attachments when a failed steer becomes a normal turn.
        // Older sentNext receipts have a separate user row and still stay out of model history.
        row.discardQuickAcknowledgement()
        row.metadata[SteerKey.steer] = nil
        if conversation is Bot { row.metadata[TurnWaitCopy.explicitQueue] = "1" }
        conversation.messages.removeAll { $0 === row }
        let index = conversation.messages.firstIndex { $0.metadata[TurnWaitCopy.key] == "waiting" }
        conversation.messages.insert(row, at: index ?? conversation.messages.endIndex)
    }

    /// The bots a queued entry would start a turn for (its chat's owner, or the group members it names).
    private func waitingBots(_ next: QueuedNextMessage) -> [Bot] {
        guard let group = next.conversation as? GroupChat else { return (next.conversation as? Bot).map { [$0] } ?? [] }
        let ids = queuedRecipients(next.bubble, in: group)
        return ids.compactMap { id in bots.first { $0.id == id } }
    }

    private func queuedRecipients(_ bubble: ChatMessage, in group: GroupChat) -> [UUID] {
        let members = routingMembers(of: group)
        if let pinned = bubble.metadata[TurnWaitCopy.recipients] {
            let parts = pinned.components(separatedBy: ",")
            let ids = parts.compactMap(UUID.init(uuidString:))
            guard parts.count == ids.count else { return [] }
            return ids.allSatisfy { id in members.contains { $0.id == id } } ? ids : []
        }
        if bubble.isSteer {
            // Legacy group steers lack a trustworthy recipient once membership changes.
            guard let id = bubble.replyToID, let author = group.messages.first(where: { $0.id == id })?.authorID,
                  members.contains(where: { $0.id == author }) else { return [] }
            return [author]
        }
        return GroupRouting.recipients(of: bubble.content, members: members)
    }

    // MARK: P39 turn limit

    /// The user's message is already in `conversation`; it waits there with one line until a turn may start.
    func waitForTurn(_ user: ChatMessage, in conversation: any Conversation, reason: String, startupTarget: StartupSteerTarget? = nil,
                     predecessor: QueuePredecessor = .conversation, initialDraftSend: Bool = false, keepOnFailure: Bool = false) -> Bool {
        if let bot = conversation as? Bot, bot.backend == .herdr, user.metadata[Submission.endpoint] == nil {
            user.metadata[Submission.endpoint] = Self.placeKey(herdrServer(for: bot))
        }
        user.metadata[TurnWaitCopy.key] = "waiting"
        var next = QueuedNextMessage(conversation: conversation, bubble: user, kind: .turn, predecessor: predecessor)
        // Only a freshly appended approval owns the card. A backend prompt refusal can
        // requeue the same bubble after dispatch, with a different claim ID and no ownership.
        if initialDraftSend { user.metadata[TurnWaitCopy.initialDraftClaim] = next.id.uuidString }
        next.startupTarget = startupTarget
        guard enqueueNextMessage(next) else {
            user.metadata[TurnWaitCopy.key] = nil
            user.metadata[TurnWaitCopy.initialDraftClaim] = nil
            if !keepOnFailure { conversation.messages.removeAll { $0 === user } }
            return false
        }
        if let index = conversation.messages.firstIndex(where: { $0 === user }) {
            conversation.messages.insert(ChatMessage(role: .system, content: reason, metadata: [TurnWaitCopy.key: "line"]), at: index + 1)
        }
        objectWillChange.send(); saveNow()
        if turns.saveFailing {
            turns.nextMessages.removeAll { $0.id == next.id }
            endWait(user, in: conversation)
            if !keepOnFailure { conversation.messages.removeAll { $0 === user } }
            recordNextMessage(next, .removed)
            objectWillChange.send()
            return false
        }
        draftReplyIDs[conversation.id] = nil
        return true
    }

    func hasWaitingTurn(in conversation: any Conversation) -> Bool { turns.nextMessages.contains { $0.conversation === conversation } }

    /// Whether the bot currently holds an unsent burst or a flush waiting for its quick acknowledgement.
    func hasHeldBurst(in conversation: any Conversation) -> Bool {
        guard let bot = conversation as? Bot else { return false }
        return turns.bursts[bot.id] != nil || turns.pendingFlushes[bot.id] != nil
    }

    /// Whether Escape has an active turn or any queued/prepared unsent messages to cancel in `conversation`.
    func hasCancelableChain(in conversation: any Conversation) -> Bool {
        canStop(in: conversation)
            || hasWaitingTurn(in: conversation)
            || hasHeldBurst(in: conversation)
    }

    /// Cancels all queued follow-up messages for `conversation` (excluding any steer currently in flight),
    /// returning the number of queued entries cleared.
    @discardableResult func cancelQueuedChain(in conversation: any Conversation) -> Int {
        let matching = turns.nextMessages.filter {
            $0.conversation === conversation && !turns.inFlightSteers.contains($0.bubble.id)
                && !turns.submittingDirectFollowUps.contains($0.bubble.id) && $0.bubble.metadata[Submission.attempted] == nil
        }
        guard !matching.isEmpty else { return 0 }
        let cancelIDs = Set(matching.map(\.id))
        let anchorIDs = Set(matching.map(\.anchorID))
        if persistenceEnabled {
            do {
                let ledger = try journal()
                let records = try ledger.records(NextMessageRecord.self, kind: Self.nextMessageKind)
                let claims = records.filter {
                    (cancelIDs.contains($0.id) || anchorIDs.contains($0.anchorID)) && $0.state != .removed
                }
                if !claims.isEmpty {
                    try ledger.putMany(claims.map { record in
                        var copy = record
                        copy.state = .removed
                        copy.returnWarning = TurnWaitCopy.cancelled
                        return (id: copy.id.uuidString, value: copy)
                    }, kind: Self.nextMessageKind)
                }
            } catch {
                errorMessage = "Could not save the message queue: \(error.localizedDescription)"
                return 0
            }
        }
        turns.nextMessages.removeAll { cancelIDs.contains($0.id) }
        for next in matching {
            giveBackBubble(next, warning: TurnWaitCopy.cancelled)
        }
        objectWillChange.send()
        save()
        return matching.count
    }

    /// Cancels the active turn (and any held burst) AND clears all queued/prepared follow-up messages
    /// for `conversation`, returning a brief confirmation string for the composer if anything was cancelled.
    @discardableResult func cancelMessageChain(in conversation: any Conversation) -> String? {
        guard hasCancelableChain(in: conversation) else { return nil }
        let hadActiveTurn = canStop(in: conversation)
        let hadHeldBurst = hasHeldBurst(in: conversation)
        let clearedCount = cancelQueuedChain(in: conversation)
        if hadActiveTurn || hadHeldBurst {
            stop(conversation)
        }
        if hadActiveTurn && clearedCount > 0 {
            return clearedCount == 1 ? "Stopped & cleared 1 queued message" : "Stopped & cleared \(clearedCount) queued messages"
        }
        if clearedCount > 0 {
            return clearedCount == 1 ? "Cleared 1 queued message" : "Cleared \(clearedCount) queued messages"
        }
        if hadHeldBurst {
            return "Cleared unsent message"
        }
        return "Stopped"
    }

    /// The message leaves the wait: its marker and the "Waiting" line go.
    func endWait(_ user: ChatMessage, in conversation: any Conversation) {
        user.metadata[TurnWaitCopy.key] = nil
        user.metadata[TurnWaitCopy.initialDraftClaim] = nil
        if let index = conversation.messages.firstIndex(where: { $0 === user }), index + 1 < conversation.messages.endIndex,
           conversation.messages[index + 1].metadata[TurnWaitCopy.key] == "line" { conversation.messages.remove(at: index + 1) }
    }
}

/// P39 6: the line under a message that waits for a free turn.
extension AppStore {
    /// The line on a direct message that waits because its bot is busy with work the app did not start, counted from
    /// when the message first started its turn; nil for any other message, and once its turn starts again.
    func busyWaitLine(for message: ChatMessage, now: Date) -> String? {
        guard message.isQueuedUserMessage, message.metadata[TurnWaitCopy.busyCore] != nil,
              let started = message.metadata[TurnWaitCopy.turnStarted].flatMap(TimeInterval.init).map(Date.init(timeIntervalSince1970:)),
              let bot = conversation(containing: message.id) as? Bot else { return nil }
        return "Waiting for \(bot.name) to finish what it's doing · " + ActivityCopy.duration(now.timeIntervalSince(started))
    }
}

enum TurnWaitCopy {
    static let explicitQueue = "explicitQueue"
    static let initialDraftClaim = "initialDraftWaitID"
    static let recipients = "queuedRecipientIDs"
    static let key = "turnWait"
    static let promptServer = "waitingAtPromptServer"
    static let busy = "Queued until the bot finishes its current task."
    static let modelSwitch = "waitingForModelSwitch"
    static let steerRefused = "currentTurnSteerRefused"
    static let busyCore = "waitingForCore"
    /// When the message first started its turn (seconds since 1970), kept while it waits so its reply row, made again
    /// later, says that time and never reads later than the messages sent while it waited.
    static let turnStarted = "turnStartedAt"
    static let busyAddress = "waitingForAgent"
    static let busyCreated = "waitingForLaunch"
    static func clearDestination(of bubble: ChatMessage) {
        for key in [promptServer, busyCore, busyAddress, busyCreated, modelSwitch, steerRefused] { bubble.metadata[key] = nil }
    }
    static let atPrompt = "Queued until the terminal is ready."
    static let afterAnswer = "Queued as the next message after this answer."
    static let returnedToComposer = "Queued send moved to the composer for editing."
    static let promotedToSteer = "Queued send moved into the current answer."
    static let cancelled = "Queued send cancelled. You can send this message again."
    static let behind = "Waiting: an earlier message in this chat goes first."
    static let predecessorRetry = "predecessorRetry"
    static let predecessorNotConfirmed = "Not sent because the preceding message could not be confirmed. You can send this message again."
    static let notSent = "Not sent: it was still waiting for a free turn."
    static let predecessorFailed = "Sent without waiting for the earlier message, which failed. Retry that one from its row."
}
