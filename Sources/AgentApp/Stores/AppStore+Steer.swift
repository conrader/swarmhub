import Foundation

/// A steer keeps its receipt until an explicit resend converts its row to a normal user message.
enum SteerKey {
    static let steer = "steer", correction = "correction", explicitNext = "explicitNext"
    static let failedRecipient = "steerFailedRecipient"
    /// Confirmed server task (`serverID:taskID`) that a workspace steer targeted.
    static let targetTask = "steerTargetTask"
    /// Assistant row ID that already showed visible text before this steer was sent.
    static let afterVisibleReply = "steerAfterVisibleReply"
}

/// The plain words.
enum SteerCopy {
    /// Sent before the correction's text (never shown in the bubble).
    static let lead = "(Correction while you were answering:)"
    static let startupWait = "Waiting for the bot to start. If this answer cannot take follow-ups, this sends next."
    static let placeholder = "Add to this answer…"
    static let hint = "Follow-ups go to the current turn. Check the receipt below your message."
    /// Legacy automatic wait caption, used to recover old queues.
    static let afterTurn = "Sends when the current answer ends."
    /// The reason below a failed steer's delivery caption.
    static let endedFirst = "The answer ended first."
    static let sendAsNext = "Send as next message"
    static let notDelivered = "Not delivered"

    /// The caption over a steer or correction bubble; nil for any other message.
    static func caption(_ message: ChatMessage, botName: String? = nil) -> String? {
        switch message.metadata[SteerKey.correction] {
        case "stopping": return "Stopping the answer…"
        case "stopped": return "Stopped the answer and sent your correction"
        case "followup": return "Sent after the answer finished"
        default: break
        }
        switch message.metadata[SteerKey.steer] {
        case nil: return message.metadata[SteerKey.explicitNext] == "1" ? "Requested as the next message" : nil
        case "sent": return "Sending to the current answer…"
        case "queued": return "Accepted · delivery unconfirmed"
        case "uncertain": return "Delivery unconfirmed. Check the chat before sending again."
        case "failed", "draftReturned": return notDelivered
        case "goalContext": return "Saved to goal context"
        case "next": return "Sends as the next message when the answer ends"
        case "sentNext": return "It did not get into that answer, so it was sent as your next message"
        case "delivered": return "Delivered"
        case "server": return "Sent into the bot's current task"
        default: return "Delivery unconfirmed"
        }
    }

    /// Steer failure or unconfirmed notice for the composer banner; ordinary in-flight, queued, delivered, and returned states stay silent.
    static func failureNotice(_ message: ChatMessage) -> String? {
        guard let steer = message.metadata[SteerKey.steer] else { return nil }
        switch steer {
        case "sent", "queued", "next", "delivered", "server", "sentNext", "goalContext", "draftReturned":
            return nil
        default:
            return caption(message)
        }
    }
}

/// Receipts for one specific running reply, including independently steered group members.
struct PendingSteer {
    let conversation: any Conversation
    var bubbles: [ChatMessage] = []
}

extension AppStore {
    // MARK: Entry

    func steer(_ message: ChatMessage, bot: Bot, turn: ConversationTurn,
               retireQueuedSend: (() -> Bool)? = nil) -> Bool {
        if herdrMovingWork.contains(bot.id) {
            presentError("The bot is switching servers. Your message is still in the composer.", reason: .send, bot: bot)
            return false
        }
        guard !bot.isReadOnlyArchive, storeRestoreOffer == nil, turn.botID == bot.id else { return false }
        let conversation = turn.conversation
        let files: [HerdrClient.TaskFile]
        do {
            try validateArtifactAccess(message, botID: bot.id)
            files = try message.attachments.map(attachmentEncoder.taskFile(for:))
            try HerdrClient.TaskFile.validate(files)
        } catch { presentError(error.localizedDescription, reason: .attachment, bot: bot); return false }
        captureAttachments(message, readers: [bot.id])
        guard turn.steerAvailable, !turn.stopping, let backend = turn.backend, turn.assistant != nil else {
            guard retireQueuedSend == nil else { return false }
            conversation.messages.append(message)
            let target = turn.awaitingSteerCapability && !turn.stopping ? turn.startupTarget : nil
            if !waitForTurn(message, in: conversation, reason: target == nil ? TurnWaitCopy.afterAnswer : SteerCopy.startupWait,
                            startupTarget: target, predecessor: predecessorForSend(message, in: conversation)) {
                // Other recipients in a group send may already have accepted their copies.
                guard conversation is GroupChat else { return false }
                markSteerFailure(message, recipient: bot.id)
                conversation.messages.append(message)
                addWarning("The message could not be queued.", in: conversation, after: message)
                save()
            }
            return true
        }
        insertInActiveTurn(message, in: conversation, after: turn.assistant)
        noteFirstSteer()
        message.metadata[SteerKey.steer] = "sent"
        objectWillChange.send(); saveNow()
        if turns.saveFailing || retireQueuedSend?() == false {
            conversation.messages.removeAll { $0 === message }
            message.metadata[SteerKey.steer] = nil
            objectWillChange.send()
            if !turns.saveFailing { saveNow() }
            return false
        }
        deliverSteer(message.modelText.trimmingCharacters(in: .whitespacesAndNewlines), into: conversation,
                     sessionID: turnSessionID(in: conversation, bot: bot), backend: backend, bubble: message, files: files, slot: turn)
        return true
    }

    /// A workspace without live steering keeps the original queue entry and its recipient.
    func keepStartupFollowUpsQueued(for turn: ConversationTurn) {
        guard let target = turn.startupTarget else { return }
        for index in turns.nextMessages.indices where turns.nextMessages[index].startupTarget == target {
            let next = turns.nextMessages[index]
            turns.nextMessages[index].startupTarget = nil
            let rows = next.conversation.messages
            if let position = rows.firstIndex(where: { $0 === next.bubble }),
               rows.indices.contains(position + 1), rows[position + 1].metadata[TurnWaitCopy.key] == "line" {
                rows[position + 1].content = TurnWaitCopy.afterAnswer
            }
        }
    }

    func deliverStartupFollowUps(to bot: Bot, turn: ConversationTurn) {
        guard !turn.stopping, let backend = turn.backend, let reply = turn.assistant, let target = turn.startupTarget else { return }
        let conversation = turn.conversation
        for next in turns.nextMessages where next.startupTarget == target && next.conversation === conversation {
            // A chained startup steer may join this answer only after its predecessor actually did.
            if case .message(let id) = next.predecessor, reply.metadata[TurnKey.forUser] != id.uuidString {
                guard let previous = conversation.messages.first(where: { $0.id == id }),
                      previous.metadata[SteerKey.steer] == "delivered",
                      previous.metadata[TurnReplyText.origin] == steerOrigin(turn)?.uuidString else { continue }
            }
            if next.predecessor == .unknown { continue }
            let message = next.bubble
            guard let index = conversation.messages.firstIndex(where: { $0 === message }),
                  recordNextMessage(next, .submitting) else { return }
            turns.nextMessages.removeAll { $0.id == next.id }
            endWait(message, in: conversation)
            do {
                try validateArtifactAccess(message, botID: bot.id)
                let files = try message.attachments.map(attachmentEncoder.taskFile(for:))
                insertInActiveTurn(message, in: conversation, after: reply, movingFrom: index)
                message.metadata[SteerKey.steer] = "sent"
                deliverSteer(message.modelText.trimmingCharacters(in: .whitespacesAndNewlines), into: conversation,
                             sessionID: turnSessionID(in: conversation, bot: bot), backend: backend, bubble: message,
                             files: files, slot: turn, queued: next)
            } catch {
                markSteerFailure(message, recipient: bot.id)
                addWarning(error.localizedDescription, in: conversation, after: message)
                saveNow()
                if !turns.saveFailing { recordNextMessage(next, .removed) }
            }
        }
    }

    func noteFirstSteer() {
        guard !defaults.bool(forKey: "steerHintShown") else { return }
        defaults.set(true, forKey: "steerHintShown"); steerHint = SteerCopy.hint
    }

    /// The first reply row of `conversation`'s running turn (the key of its steers and parts).
    func streamingTurnOrigin(in conversation: any Conversation) -> UUID? {
        return steerOrigin(turn(in: conversation))
    }

    func steerOrigin(_ turn: ConversationTurn?) -> UUID? {
        guard let row = turn?.assistant else { return nil }
        return turns.parts.first { $0.value === row }?.key ?? row.id
    }

    // MARK: Queued

    /// Shows the steer bubble and posts it; it waits for the running step to end. A refusal marks it and says why.
    func deliverSteer(_ value: String, into conversation: any Conversation, sessionID: String, backend activeBackend: any AgentBackend, bubble: ChatMessage? = nil, files: [HerdrClient.TaskFile] = [], slot: ConversationTurn? = nil, queued: QueuedNextMessage? = nil) {
        let message = bubble ?? ChatMessage(role: .user, content: value, metadata: [SteerKey.steer: "sent"])
        let slot = slot ?? turn(in: conversation)
        if bubble == nil { insertInActiveTurn(message, in: conversation, after: slot?.assistant) }
        let recipient = slot?.botID
        if let active = slot?.assistant,
           !active.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || active.turnState == .finished {
            message.metadata[SteerKey.afterVisibleReply] = active.id.uuidString
        }
        if let origin = steerOrigin(slot) {
            message.metadata[TurnReplyText.origin] = origin.uuidString
            turns.steers[origin, default: PendingSteer(conversation: conversation)].bubbles.append(message)
        }
        let goalID = (conversation as? Bot)?.goal.flatMap { $0.state.active ? $0.id : nil }
        let queueServer = (conversation as? Bot).flatMap { usesWorkspaceQueue($0) ? herdrServer(for: $0) : nil }
        // With the message's ID the server keeps a steer and its queued repeat apart from a second message.
        let keyed = queueServer.map { steerQueueServers.contains($0) } ?? false
        turns.inFlightSteers.insert(message.id)
        objectWillChange.send(); save()
        let preceding = slot?.lastSteerDelivery
        let delivery = Task {
            await preceding?.value
            var promotedToNext = false
            defer {
                turns.inFlightSteers.remove(message.id)
                slot?.guidanceReceipts[message.id] = nil
                if let queued {
                    if let slot, isCurrent(slot.token), slot.steerAvailable, let bot = conversation as? Bot {
                        deliverStartupFollowUps(to: bot, turn: slot)
                    }
                }
                if promotedToNext || (queued.map { hasWaitingTurn(in: $0.conversation) } ?? false) {
                    sendQueuedNextMessage()
                }
            }
            var state: NextMessageRecord.State = .removed
            var promotedClaim: QueuedNextMessage?
            do {
                guard steerHeldByTurn(message), let slot, isCurrent(slot.token), !slot.stopping, slot.botID == recipient else {
                    throw BackendError.unavailable(SteerCopy.endedFirst)
                }
                guard let recipient, bots.contains(where: { $0.id == recipient && !$0.isReadOnlyArchive }),
                      storeRestoreOffer == nil else { throw BackendError.unavailable("This recipient is unavailable.") }
                if let group = conversation as? GroupChat,
                   !groups.contains(where: { $0 === group }) || !group.memberIDs.contains(recipient) {
                    throw BackendError.unavailable("This recipient left the group.")
                }
                try validateArtifactAccess(message, botID: recipient)
                if let failure = saveBeforeSending() { throw failure }
                try await HerdrClient.$steerClientID.withValue(keyed ? message.id : nil) {
                    try await activeBackend.steer(sessionID: sessionID, text: value, files: files)
                }
                state = .sent
                message.metadata[SteerKey.steer] = "delivered"
                message.markReceiptDelivered()
                if let bot = conversation as? Bot, let goalID, message.metadata[GoalKey.amendment] == goalID.uuidString, bot.goal?.id == goalID, bot.goal?.state.active == true {
                    bot.goal?.objective += "\nFollow-up: " + value + files.map { "\nAttached file: " + $0.name }.joined()
                }
            } catch {
                for key in turns.steers.keys {
                    turns.steers[key]?.bubbles.removeAll { $0 === message }
                    if turns.steers[key]?.bubbles.isEmpty == true { turns.steers[key] = nil }
                }
                if let bot = conversation as? Bot, let queueServer,
                   keyed || !steerDeliveryIsUncertain(error),
                   queueFailedSteer(message, bot: bot, server: queueServer, error: error) {
                    promotedToNext = true
                } else if isTurnUnavailableSteerError(error),
                   let recipient,
                   canAutoPromoteSteer(message, recipient: recipient, in: conversation) {
                    message.discardQuickAcknowledgement()
                    message.metadata[SteerKey.failedRecipient] = nil
                    message.metadata[TurnReplyText.origin] = nil
                    message.metadata[SteerKey.targetTask] = nil
                    message.metadata[SteerKey.afterVisibleReply] = nil
                    message.metadata[SteerKey.steer] = "next"
                    if conversation is GroupChat, message.metadata[TurnWaitCopy.recipients] == nil {
                        message.metadata[TurnWaitCopy.recipients] = recipient.uuidString
                    }
                    let promoted = QueuedNextMessage(
                        id: queued?.id ?? UUID(),
                        conversation: conversation,
                        bubble: message,
                        kind: .steer,
                        anchorID: queued?.anchorID ?? message.id,
                        predecessor: queued?.predecessor ?? .conversation
                    )
                    if enqueueNextMessage(promoted) {
                        promotedClaim = promoted
                        promotedToNext = true
                        chatScroll.personSent(conversation.id)
                    } else {
                        markSteerFailure(message, recipient: recipient)
                        addWarning(error.localizedDescription, in: conversation, after: message)
                    }
                } else {
                    let uncertain = steerDeliveryIsUncertain(error)
                    state = uncertain ? .uncertain : .removed
                    if uncertain {
                        message.discardQuickAcknowledgement()
                        message.metadata[SteerKey.steer] = "uncertain"
                        addWarning(error.localizedDescription, in: conversation, after: message,
                                   metadata: [TurnKey.deliveryWarningFor: message.id.uuidString])
                    } else {
                        markSteerFailure(message, recipient: recipient)
                        addWarning(error.localizedDescription, in: conversation, after: message)
                    }
                    reconcileUncertainSteers(in: conversation)
                }
            }
            objectWillChange.send(); saveNow()
            if let promoted = promotedClaim {
                if turns.saveFailing {
                    turns.nextMessages.removeAll { $0.id == promoted.id }
                    markSteerFailure(message, recipient: recipient)
                    addWarning(SteerCopy.endedFirst, in: conversation, after: message)
                    promotedToNext = false
                    objectWillChange.send()
                }
            } else if let queued, !turns.saveFailing {
                recordNextMessage(queued, state)
            }
        }
        slot?.lastSteerDelivery = delivery
        if slot?.goalAttempt != nil { slot?.guidanceReceipts[message.id] = delivery }
    }

    func markSteerFailure(_ message: ChatMessage, recipient: UUID?) {
        message.discardQuickAcknowledgement()
        message.metadata[SteerKey.failedRecipient] = recipient?.uuidString
        message.metadata[SteerKey.steer] = "failed"
        message.metadata[TurnReplyText.origin] = nil
        message.metadata[SteerKey.targetTask] = nil
        message.metadata[SteerKey.afterVisibleReply] = nil
    }

    /// Whether the same message can still arrive through the bot's queue. A message the server calls invalid, one it
    /// refuses to take from this Mac and one whose recipient is gone would fail there too.
    func steerFailureCanQueue(_ error: Error) -> Bool {
        switch error {
        case HerdrClient.Failure.http(let code, _), BackendError.http(let code, _):
            code == 404 || code == 408 || code == 409 || code == 429 || code >= 500
        case HerdrClient.Failure.unconfirmedDelivery, is DecodingError, is URLError: true
        case BackendError.unavailable(let reason):
            reason == Self.currentTurnUnavailable || reason == "This session cannot receive a live follow-up."
                || isTurnUnavailableSteerError(error)
        default: false
        }
    }

    static let currentTurnUnavailable = "The current turn is unavailable."

    /// Sends a failed steer to the bot's queue on the server, at once and under the same client ID. The caller makes
    /// sure that this cannot deliver it twice. False when it stays a failed steer; its row is unchanged then.
    func queueFailedSteer(_ message: ChatMessage, bot: Bot, server: HerdrServer, error: Error) -> Bool {
        guard steerFailureCanQueue(error), storeRestoreOffer == nil,
              message.metadata[Self.herdrTaskIDKey] == nil, !message.workspaceRetired,
              usesWorkspaceQueue(bot), herdrServer(for: bot) == server,
              bots.contains(where: { $0 === bot }), bot.messages.contains(where: { $0 === message }) else { return false }
        let keys = [SteerKey.steer, SteerKey.targetTask, SteerKey.afterVisibleReply, SteerKey.failedRecipient, TurnReplyText.origin]
        let saved = keys.map { message.metadata[$0] }
        let status = message.workspaceStatus, line = message.workspaceLine
        for key in keys { message.metadata[key] = nil }
        message.workspaceStatus = nil
        message.workspaceLine = nil
        guard waitForTurn(message, in: bot, reason: "Draft on this Mac · awaiting workspace confirmation",
                          predecessor: .independent) else {
            for (key, value) in zip(keys, saved) { message.metadata[key] = value }
            message.workspaceStatus = status
            message.workspaceLine = line
            return false
        }
        message.discardQuickAcknowledgement()
        armWorkspaceReceipt(message, bot: bot)
        return true
    }

    func steerDeliveryIsUncertain(_ error: Error) -> Bool {
        switch error {
        case BackendError.http(let code, _) where code >= 500: true
        case HerdrClient.Failure.http(let code, _) where code >= 500: true
        case let network as URLError:
            ![.notConnectedToInternet, .cannotFindHost, .cannotConnectToHost, .dnsLookupFailed].contains(network.code)
        case is DecodingError, is CancellationError, HerdrClient.Failure.unconfirmedDelivery: true
        default: false
        }
    }

    /// True when a steer was refused specifically because the running turn ended or is no longer
    /// available (as opposed to an uncertain transport error or a permanent recipient/artifact/session error).
    func isTurnUnavailableSteerError(_ error: Error) -> Bool {
        if steerDeliveryIsUncertain(error) { return false }
        let body: String
        switch error {
        case HerdrClient.Failure.http(409, let message), BackendError.http(409, let message):
            body = message
        case BackendError.unavailable(let message):
            body = message
        default:
            body = error.localizedDescription
        }
        let lower = body.lowercased()
        if lower.contains("recipient is unavailable")
            || lower.contains("left the group")
            || lower.contains("no steerable session")
            || lower.contains("cannot receive this follow-up")
            || lower.contains("file could not be attached")
            || lower.contains("terminal changed")
        {
            return false
        }
        return lower.contains(SteerCopy.endedFirst.lowercased())
            || lower.contains("no longer available")
            || lower.contains("turn ended")
            || lower.contains("answer ended")
            || lower.contains("not ready for live guidance")
    }

    private func canAutoPromoteSteer(_ message: ChatMessage, recipient: UUID, in conversation: any Conversation) -> Bool {
        guard storeRestoreOffer == nil,
              bots.contains(where: { $0.id == recipient && !$0.isReadOnlyArchive }),
              conversation.messages.contains(where: { $0 === message }) else { return false }
        if let group = conversation as? GroupChat {
            guard groups.contains(where: { $0 === group }), group.memberIDs.contains(recipient) else { return false }
        }
        return (try? validateArtifactAccess(message, botID: recipient)) != nil
    }

    /// The bubble still belongs to a running turn's steer bookkeeping.
    func steerHeldByTurn(_ bubble: ChatMessage) -> Bool { turns.steers.values.contains { $0.bubbles.contains { $0 === bubble } } }

    /// A queued one-to-one turn owns the rows below its waiting message, including its eventual reply.
    func insertInActiveTurn(_ message: ChatMessage, in conversation: any Conversation, after active: ChatMessage?, movingFrom index: Int? = nil) {
        var rows = conversation.messages
        let lower = active.flatMap { row in rows.firstIndex { $0 === row } }.map { $0 + 1 } ?? rows.endIndex
        let waiting = conversation is Bot ? rows[lower...].first { $0.metadata[TurnWaitCopy.key] == "waiting" } : nil
        if let index { rows.remove(at: index) }
        let insertion = waiting.flatMap { marker in rows.firstIndex { $0 === marker } }
        rows.insert(message, at: insertion ?? rows.endIndex)
        conversation.messages = rows
    }

    /// Whether a steer bubble has been accepted into the active turn (either via direct backend
    /// steer or workspace server steer) and should anchor any subsequent reply below it.
    nonisolated static func isAcceptedSteer(_ message: ChatMessage) -> Bool {
        let state = message.metadata[SteerKey.steer]
        return state == "delivered"
            || state == "server"
            || (state == "sent" && message.workspaceStatus?.state == "steer_accepted")
    }

    /// Confirmed server journal task ID for a user/steer bubble on `serverID`.
    /// Falls back to an active `steer_accepted` workspace status on the same server when the
    /// roster poll beats the POST response. Returns `nil` when unconfirmed or on another server.
    nonisolated static func confirmedUserTaskID(_ message: ChatMessage, serverID: String) -> Int? {
        let prefix = serverID + ":"
        if let key = message.metadata[herdrTaskIDKey] {
            guard key.hasPrefix(prefix) else { return nil }
            return Int(key.dropFirst(prefix.count))
        }
        if let status = message.workspaceStatus, status.state == "steer_accepted" {
            if let pinned = message.metadata[Submission.server], pinned != serverID {
                return nil
            }
            return status.taskId
        }
        return nil
    }

    /// Whether a steer bubble is covered by a saved workspace reply with journal ID `replyID`.
    ///
    /// Requires a confirmed server task ID `< replyID` on `serverID` (unless `allowUnnumberedDelivered`
    /// is opted in for legacy direct-backend `"delivered"` steers that never receive server task IDs).
    /// Rejects steers that belong to a different turn (`TurnReplyText.origin` or `SteerKey.targetTask`),
    /// steers whose server timestamp is at or after the reply's server timestamp, and steers accepted
    /// after an already-finished reply's text was shown.
    nonisolated static func steerCoveredByReply(
        _ message: ChatMessage,
        replyID: Int,
        serverID: String,
        reply: ChatMessage? = nil,
        replyToTaskIDs: [Int] = [],
        replyAtMs: Int64? = nil,
        steerAtMs: Int64? = nil,
        allowUnnumberedDelivered: Bool = false
    ) -> Bool {
        guard isAcceptedSteer(message) else { return false }
        if let taskID = confirmedUserTaskID(message, serverID: serverID) {
            guard taskID < replyID else { return false }
        } else {
            guard allowUnnumberedDelivered,
                  message.metadata[SteerKey.steer] == "delivered",
                  message.metadata[herdrTaskIDKey] == nil,
                  message.metadata[Submission.server] == nil else {
                return false
            }
        }
        if let replyAtMs, let steerAtMs, replyAtMs <= steerAtMs {
            return false
        }
        if !replyToTaskIDs.isEmpty, let target = message.metadata[SteerKey.targetTask] {
            let prefix = serverID + ":"
            guard target.hasPrefix(prefix),
                  let targetID = Int(target.dropFirst(prefix.count)),
                  replyToTaskIDs.contains(targetID) else {
                return false
            }
        }
        if let reply {
            let replyOrigin = reply.metadata[TurnReplyText.origin] ?? reply.id.uuidString
            if let steerOrigin = message.metadata[TurnReplyText.origin], steerOrigin != replyOrigin {
                return false
            }
            if reply.turnState == .finished {
                if message.metadata[SteerKey.afterVisibleReply] == reply.id.uuidString {
                    return false
                }
                if let lastText = reply.lastTextAt, lastText <= message.createdAt {
                    return false
                }
            }
        }
        return true
    }

    /// True when `reply` already showed visible text before `user` was created on this Mac,
    /// so `reply` must stay above `user` rather than moving below it.
    nonisolated static func replyWasShownBefore(_ reply: ChatMessage, user: ChatMessage) -> Bool {
        if user.metadata[SteerKey.afterVisibleReply] == reply.id.uuidString {
            return true
        }
        if reply.turnState == .finished, let lastText = reply.lastTextAt, lastText <= user.createdAt {
            return true
        }
        return false
    }

    /// Returns the immediately preceding assistant row before `user` (crossing only system rows
    /// and steers), or `nil` if another non-steer user message comes first.
    static func immediatelyPrecedingReply(before user: ChatMessage, in messages: [ChatMessage]) -> ChatMessage? {
        guard let index = messages.firstIndex(where: { $0 === user }), index > 0 else { return nil }
        for candidate in messages[..<index].reversed() {
            if candidate.role == .assistant { return candidate }
            if candidate.role == .user && !candidate.isSteer { return nil }
        }
        return nil
    }

    /// Moves a single unsplit reply row below any immediately following covered steers (and any
    /// later non-steer user rows that precede `replyID` in the server journal), preserving journal
    /// order between user messages. Retires workspace status and marks read ONLY on covered steers.
    ///
    /// Never moves a split reply part (`TurnKey.part != nil` or followed by another assistant row
    /// with the same `TurnReplyText.origin`) or text already shown before the steer. Idempotent.
    @discardableResult
    static func repositionReplyAfterCoveredSteers(
        _ reply: ChatMessage,
        replyID: Int,
        serverID: String,
        replyToTaskIDs: [Int] = [],
        replyDate: Date? = nil,
        replyAtMs: Int64? = nil,
        taskAtMs: [Int: Int64] = [:],
        in messages: inout [ChatMessage]
    ) -> Bool {
        guard reply.role == .assistant,
              reply.metadata[TurnKey.part] == nil,
              let index = messages.firstIndex(where: { $0 === reply }) else {
            return false
        }
        let origin = reply.metadata[TurnReplyText.origin] ?? reply.id.uuidString
        if messages[(index + 1)...].contains(where: {
            $0.role == .assistant && $0.metadata[TurnReplyText.origin] == origin
        }) {
            return false
        }
        var following: [ChatMessage] = []
        for candidate in messages[(index + 1)...] {
            if candidate.role == .system {
                following.append(candidate)
                continue
            }
            guard candidate.role == .user else { break }
            if replyWasShownBefore(reply, user: candidate) { break }
            if candidate.metadata[SteerKey.steer] != nil {
                if let candidateOrigin = candidate.metadata[TurnReplyText.origin], candidateOrigin != origin {
                    break
                }
                following.append(candidate)
            } else if let taskID = confirmedUserTaskID(candidate, serverID: serverID), taskID < replyID {
                // Keep journal order between user messages: a later user message that precedes
                // this reply in the journal stays above the reply.
                following.append(candidate)
            } else {
                break
            }
        }
        func coversSteer(_ message: ChatMessage) -> Bool {
            let steerAt = confirmedUserTaskID(message, serverID: serverID).flatMap { taskAtMs[$0] }
            return steerCoveredByReply(
                message,
                replyID: replyID,
                serverID: serverID,
                reply: reply,
                replyToTaskIDs: replyToTaskIDs,
                replyAtMs: replyAtMs,
                steerAtMs: steerAt
            )
        }
        func precedesReplyInJournal(_ message: ChatMessage) -> Bool {
            if coversSteer(message) { return true }
            guard message.role == .user, message.metadata[SteerKey.steer] == nil,
                  let taskID = confirmedUserTaskID(message, serverID: serverID), taskID < replyID else {
                return false
            }
            if let replyAtMs, let userAt = taskAtMs[taskID], replyAtMs <= userAt {
                return false
            }
            return true
        }
        guard let anchor = following.last(where: precedesReplyInJournal),
              let anchorIndex = messages.firstIndex(where: { $0 === anchor }),
              anchorIndex > index else {
            return false
        }
        for candidate in following {
            if coversSteer(candidate) {
                candidate.retireWorkspaceStatus()
                candidate.markReceiptRead()
            }
            if candidate === anchor { break }
        }
        let movedAt = max(replyDate ?? reply.transcriptDate, anchor.createdAt)
        reply.continuedAt = max(reply.continuedAt ?? .distantPast, movedAt)
        messages.remove(at: index)
        messages.insert(reply, at: anchorIndex)
        return true
    }

    /// Retires workspace status and marks read on covered steers immediately preceding a newly
    /// inserted reply row (already positioned after them in journal order).
    static func retireCoveredSteersPreceding(
        _ reply: ChatMessage,
        replyID: Int,
        serverID: String,
        replyToTaskIDs: [Int] = [],
        replyAtMs: Int64? = nil,
        taskAtMs: [Int: Int64] = [:],
        in messages: [ChatMessage]
    ) {
        guard reply.role == .assistant,
              let index = messages.firstIndex(where: { $0 === reply }),
              index > 0 else {
            return
        }
        for candidate in messages[..<index].reversed() {
            if candidate.role == .system { continue }
            guard candidate.role == .user else { break }
            if candidate.metadata[SteerKey.steer] != nil {
                let steerAt = confirmedUserTaskID(candidate, serverID: serverID).flatMap { taskAtMs[$0] }
                if steerCoveredByReply(
                    candidate,
                    replyID: replyID,
                    serverID: serverID,
                    reply: reply,
                    replyToTaskIDs: replyToTaskIDs,
                    replyAtMs: replyAtMs,
                    steerAtMs: steerAt
                ) {
                    candidate.retireWorkspaceStatus()
                    candidate.markReceiptRead()
                }
            } else if let taskID = confirmedUserTaskID(candidate, serverID: serverID), taskID < replyID {
                continue
            } else {
                break
            }
        }
    }

    /// Called on new visible output. A receipt alone (or a replay of the same snapshot)
    /// doesn't create a reply. Multiple confirmations before any output share a continuation.
    func continueAfterSteer(origin: ChatMessage, row: ChatMessage) -> ChatMessage? {
        guard row.turnState != .stopped, var pending = turns.steers[origin.id] else { return nil }
        guard let anchor = pending.bubbles.last(where: { Self.isAcceptedSteer($0) }) else { return nil }
        for delivered in pending.bubbles where Self.isAcceptedSteer(delivered) {
            delivered.markReceiptRead()
            delivered.retireWorkspaceStatus()
        }
        pending.bubbles.removeAll { Self.isAcceptedSteer($0) }
        turns.steers[origin.id] = pending.bubbles.isEmpty ? nil : pending

        let conversation = pending.conversation
        guard conversation.messages.contains(where: { $0 === anchor }),
              let index = conversation.messages.firstIndex(where: { $0 === row }) else { return nil }
        let next = replyPartAfterGuidance(row, origin: origin.id.uuidString, at: now())
        insertInActiveTurn(next, in: conversation, after: row, movingFrom: next === row ? index : nil)
        if next !== row {
            turns.parts[origin.id] = next
            runningTurns.values.first { $0.conversation === conversation && $0.assistant === row }?.assistant = next
        }
        return next
    }

    /// Live and restored turns use the same part IDs, tool history and delivery receipt.
    func replyPartAfterGuidance(_ row: ChatMessage, origin: String, at: Date) -> ChatMessage {
        if row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, row.activity == nil, row.publishedResults == nil, row.attachments.isEmpty {
            row.continuedAt = at
            return row
        }

        let number = Int(row.metadata[TurnKey.part] ?? "1") ?? 1
        row.metadata[TurnReplyText.origin] = origin
        row.metadata[TurnKey.part] = String(number)
        row.isStreaming = false; row.turnState = .finished; row.metadata[TurnKey.why] = nil; row.metadata["status"] = nil; row.metadata[TurnKey.agent] = nil
        if var activity = row.activity, activity.current == nil { activity.finish(at: at); row.activity = activity }
        var metadata = [TurnKey.part: String(number + 1), TurnReplyText.origin: origin]
        metadata[TurnKey.forUser] = row.metadata[TurnKey.forUser]
        metadata[GoalKey.attempt] = row.metadata[GoalKey.attempt]
        metadata[GroupRouting.contextThrough] = row.metadata[GroupRouting.contextThrough]
        let next = ChatMessage(role: .assistant, content: "", createdAt: at, isStreaming: true, metadata: metadata, authorID: row.authorID, turnState: .incomplete)
        next.deliveryReceipt = row.deliveryReceipt
        row.deliveryReceipt = nil
        return next
    }

    /// Returns the final reply row and settles its steers before the caller saves the turn.
    func endTurnParts(_ assistant: ChatMessage, end: TurnEnd) -> ChatMessage {
        let reply = turns.parts.removeValue(forKey: assistant.id) ?? assistant
        turns.steers[assistant.id] = nil
        return reply
    }

    static let herdrLastSaidAtKey = "herdrLastSaidAt"

    /// Records the server timestamp of a confirmed `"said"` reply on `assistant` unless `replyToId`
    /// explicitly correlates that reply to a non-steer user message.
    static func recordHerdrReplyTimestamp(_ at: Date, on assistant: ChatMessage, replyToId: Int?, serverID: String, in messages: [ChatMessage]) {
        if let replyToId {
            let key = herdrTaskIDValue(serverID: serverID, taskID: replyToId)
            if let owner = messages.last(where: { $0.role == .user && $0.metadata[herdrTaskIDKey] == key }),
               !owner.isSteer && !owner.isCorrection {
                return
            }
        }
        let stamp = at.timeIntervalSince1970
        let existing = assistant.metadata[herdrLastSaidAtKey].flatMap(TimeInterval.init) ?? 0
        if stamp > existing {
            assistant.metadata[herdrLastSaidAtKey] = String(stamp)
        }
    }

    /// Reconciles `"uncertain"` or `"queued"` steers (and removes their paired delivery-unconfirmed
    /// warning rows) once a subsequent non-empty assistant reply or explicit reply correlation
    /// confirms the bot received and answered them. Also clears stale `TurnKey.ambiguous` state
    /// on superseded `.notSent` rows for the same user message.
    @discardableResult
    func reconcileUncertainSteers(in conversation: any Conversation) -> Bool {
        let rows = conversation.messages
        guard !rows.isEmpty else { return false }

        let correlatedUserIDs: Set<UUID> = Set(rows.compactMap { row in
            guard row.role == .assistant,
                  row.turnState != .notSent,
                  !row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  let replyToID = row.replyToID else { return nil }
            return replyToID
        })

        var indicesToRemove = IndexSet()
        var reconciledUserIDs = Set<UUID>()
        var reconciledSteerIDs = Set<UUID>()
        var changed = false

        for index in rows.indices {
            let row = rows[index]
            if row.role == .user,
               let steerState = row.metadata[SteerKey.steer],
               steerState == "uncertain" || steerState == "queued" {
                let confirmed = correlatedUserIDs.contains(row.id)
                    || hasOriginConfirmedReply(for: row, in: rows)
                    || hasSubsequentAssistantReply(after: index, for: row, in: rows, isGroup: conversation is GroupChat)
                guard confirmed else { continue }

                row.metadata[SteerKey.steer] = row.metadata[TurnReplyText.origin] != nil ? "delivered" : "server"
                row.metadata[SteerKey.failedRecipient] = nil
                reconciledUserIDs.insert(row.id)
                reconciledSteerIDs.insert(row.id)
                changed = true

                var scan = index + 1
                while scan < rows.count, rows[scan].role == .system {
                    let warning = rows[scan]
                    if warning.metadata[TurnKey.deliveryWarningFor] == row.id.uuidString
                        || (warning.metadata[TurnKey.deliveryWarningFor] == nil
                            && (warning.content == HerdrClient.Failure.unconfirmedDelivery.errorDescription
                                || warning.content == ReconcileNote.uncertainQueuePrefix + row.content)) {
                        indicesToRemove.insert(scan)
                    }
                    scan += 1
                }
            } else if row.role == .assistant,
                      (row.turnState == .notSent && row.metadata[TurnKey.ambiguous] == "1"
                       || row.turnState == .finished && row.metadata[TurnKey.why] == "later"),
                      let userIDString = row.metadata[TurnKey.forUser],
                      let userID = UUID(uuidString: userIDString) {
                let proof = confirmedDelivery(for: userID, failedRow: row, in: rows, isGroup: conversation is GroupChat)
                if proof == nil {
                    // Older clients inferred delivery from an unrelated later assistant row.
                    if row.turnState == .finished {
                        row.turnState = .notSent
                        row.metadata[TurnKey.why] = "error"
                        row.metadata[TurnKey.ambiguous] = "1"
                        changed = true
                    }
                    continue
                }
                let why = proof == .coalesced ? "later" : nil
                guard row.turnState != .finished || row.metadata[TurnKey.why] != why else { continue }
                [TurnKey.ambiguous, TurnKey.retry, TurnKey.end, TurnKey.deliveryRetryTarget].forEach { row.metadata[$0] = nil }
                row.turnState = .finished
                row.metadata[TurnKey.why] = why
                trigger(of: row, in: conversation)?.metadata[TurnKey.deliveryRetryTarget] = nil
                updateHerdrDelivery(.delivered, for: row, in: conversation)
                reconciledUserIDs.insert(userID)
                changed = true

                var scan = index + 1
                while scan < rows.count, rows[scan].role == .system {
                    let warning = rows[scan]
                    if warning.metadata[TurnKey.deliveryWarningFor] == userIDString
                        || (warning.metadata[TurnKey.deliveryWarningFor] == nil
                            && warning.content == HerdrClient.Failure.unconfirmedDelivery.errorDescription) {
                        indicesToRemove.insert(scan)
                    }
                    scan += 1
                }
            }
        }

        if !reconciledUserIDs.isEmpty {
            let reconciledIDStrings = Set(reconciledUserIDs.map(\.uuidString))
            for index in rows.indices where rows[index].role == .system {
                if let owner = rows[index].metadata[TurnKey.deliveryWarningFor], reconciledIDStrings.contains(owner) {
                    indicesToRemove.insert(index)
                }
            }
        }

        retireUncertainNextMessages(for: reconciledSteerIDs)

        if !indicesToRemove.isEmpty {
            for idx in indicesToRemove.sorted(by: >) {
                conversation.messages.remove(at: idx)
            }
            changed = true
        }
        if changed {
            if let bot = conversation as? Bot { bot.objectWillChange.send() }
            else if let group = conversation as? GroupChat { group.objectWillChange.send() }
            objectWillChange.send()
        }
        return changed
    }

    private enum ConfirmedDelivery: Equatable { case direct, coalesced }

    private func confirmedDelivery(for userID: UUID, failedRow: ChatMessage,
                                   in rows: [ChatMessage], isGroup: Bool) -> ConfirmedDelivery? {
        let userIDString = userID.uuidString
        var direct = false
        for reply in rows where reply !== failedRow && reply.role == .assistant
            && reply.turnState != .notSent && !reply.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            if isGroup, let authorID = failedRow.authorID, reply.authorID != authorID { continue }
            if reply.sharedWorkspaceQuestionIDs.contains(userID) { return .coalesced }
            if reply.metadata[TurnKey.forUser] == userIDString || reply.replyToID == userID {
                direct = true
            }
        }
        return direct ? .direct : nil
    }

    private func hasOriginConfirmedReply(for steerRow: ChatMessage, in rows: [ChatMessage]) -> Bool {
        guard let origin = steerRow.metadata[TurnReplyText.origin] else { return false }
        let steerTime = steerRow.createdAt.timeIntervalSince1970
        return rows.contains { row in
            row.role == .assistant
                && row.turnState != .notSent
                && row.turnState != .incomplete
                && (row.id.uuidString == origin || row.metadata[TurnReplyText.origin] == origin)
                && !row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                && (row.metadata[Self.herdrLastSaidAtKey].flatMap(TimeInterval.init).map { $0 > steerTime } == true)
        }
    }

    private func hasSubsequentAssistantReply(after index: Int, for anchorRow: ChatMessage, in rows: [ChatMessage], isGroup: Bool) -> Bool {
        let targetUserID: UUID? = anchorRow.role == .user
            ? anchorRow.id
            : anchorRow.metadata[TurnKey.forUser].flatMap(UUID.init(uuidString:))
        let anchorOrigin = anchorRow.metadata[TurnReplyText.origin]
        let targetAuthorID: UUID? = {
            guard isGroup else { return nil }
            if anchorRow.role == .assistant { return anchorRow.authorID }
            if let anchorOrigin,
               let author = rows.first(where: { $0.id.uuidString == anchorOrigin })?.authorID {
                return author
            }
            return rows[..<index].last(where: { $0.role == .assistant })?.authorID
        }()
        for next in rows[(index + 1)...] {
            if next.role == .user && !next.isSteer && !next.isCorrection {
                return false
            }
            if next.role == .assistant,
               next.turnState != .notSent,
               next.turnState != .incomplete,
               !next.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                if let targetAuthorID, next.authorID != targetAuthorID { continue }
                if let replyToID = next.replyToID, replyToID != targetUserID { continue }
                if let forUser = next.metadata[TurnKey.forUser], forUser != targetUserID?.uuidString { continue }
                if let anchorOrigin, let nextOrigin = next.metadata[TurnReplyText.origin], nextOrigin != anchorOrigin { continue }
                return true
            }
        }
        return false
    }
}
