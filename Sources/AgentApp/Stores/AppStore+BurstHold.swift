import Foundation
import OSLog

/// Lines sent to a bot in a quick burst, not yet sent: they are in the chat (marked `burstHeld`) until the person
/// pauses, then go to the bot as one message.
struct HeldBurst {
    var id: UUID = UUID()
    var rows: [ChatMessage]
    var deadline: Date
    var timer: Task<Void, Never>?
    var isComposingFollowUp: Bool = false
}

/// How a flushed burst went; the status line under it and the acknowledgement follow from it.
enum BurstOutcome: String { case started, steered, queued, folded, refused }

/// What became of the acknowledgement around a flush, as the log names it.
enum AckNote: String { case forwarded, late, none, skipped, failed }

extension ChatMessage {
    /// A line of a burst that has not been sent yet.
    var isHeldForBurst: Bool { role == .user && metadata[QuickAckKey.held] != nil }
}

extension AppStore {
    /// Only plain composer sends to a Herdr bot's direct chat are held. Goal steps, approvals, bot relays and the
    /// sample or mock bots go out as they always did.
    func burstEligible(_ bot: Bot, replyToID: UUID?) -> Bool {
        guard burstQuiet > .zero, bot.backend == .herdr, bot.sampleProfile == nil, bots.contains(where: { $0 === bot }),
              !bot.isReadOnlyArchive, storeRestoreOffer == nil else { return false }
        if let goal = bot.goal, goal.serverGoal == nil, goal.state.active { return false }
        return true
    }

    /// Puts a line into the chat as held and (re)starts the wait. A line that would push the merged message past what
    /// the server takes, or that quotes another message, sends the burst so far first and starts a new one.
    func holdForBurst(text: String, attachments: [ChatAttachment], bot: Bot, replyToID: UUID?) -> Bool {
        guard storeRestoreOffer == nil, !bot.isReadOnlyArchive,
              !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !attachments.isEmpty else { return false }
        if let burst = turns.bursts[bot.id] {
            // What would be sent: the merged lines with the first row's quote, as `modelText` builds it.
            let merged = ChatMessage(role: .user, content: (burst.rows.map(\.content) + [text]).filter { !$0.isEmpty }.joined(separator: "\n"),
                                     metadata: burst.rows[0].metadata, replyToID: burst.rows[0].replyToID)
            if merged.metadata[ChoiceReply.quoteKey] == nil, let id = merged.replyToID, let source = bot.messages.first(where: { $0.id == id }) {
                merged.metadata[ChoiceReply.quoteKey] = String(SwarmhubBlock.visibleText(source.content).suffix(1200))
            }
            let files = burst.rows.flatMap(\.attachments) + attachments
            if burst.rows[0].replyToID != replyToID || (try? checkHerdrDraft(merged.modelText, attachments: files, bot: bot)) == nil {
                flushBurst(for: bot, settle: true)
            }
        }
        var burst = turns.bursts[bot.id] ?? HeldBurst(rows: [], deadline: .now, timer: nil)
        let row = ChatMessage(role: .user, content: text, createdAt: now(), metadata: [QuickAckKey.held: burst.id.uuidString], replyToID: replyToID, attachments: attachments)
        // Pin durable workspace-queue destination on the burst's first row so a cold-start flush
        // before `botQueueCores` refreshes still routes through `canSubmitToWorkspace` / `uploadSubmission`.
        if burst.rows.isEmpty, usesWorkspaceQueue(bot) {
            pinSubmission(row, bot: bot)
        }
        bot.messages.append(row)
        burst.rows.append(row)
        burst.isComposingFollowUp = false
        turns.bursts[bot.id] = burst
        objectWillChange.send(); save()
        restartBurstTimer(for: bot)
        return true
    }

    /// The person's composer changed while a burst is held: while they have text or attachments in progress the burst
    /// waits `max(burstTypingQuiet, burstQuiet)`; once cleared back to empty it returns to the normal `burstQuiet`.
    func noteComposerTyping(_ bot: Bot, hasDraft: Bool = true) {
        guard var burst = turns.bursts[bot.id] else { return }
        let changed = burst.isComposingFollowUp != hasDraft
        burst.isComposingFollowUp = hasDraft
        turns.bursts[bot.id] = burst
        if changed { objectWillChange.send() }
        restartBurstTimer(for: bot)
    }

    /// Cancels the currently held burst before it is sent to the bot, removing its held bubbles from the transcript
    /// and optionally restoring its text (and attachments) into the composer so the person can edit or discard it.
    @discardableResult
    func cancelHeldBurst(for bot: Bot, restoreDraft: Bool = true) -> String? {
        guard let burst = turns.bursts.removeValue(forKey: bot.id) else { return nil }
        burst.timer?.cancel()
        let heldIDs = Set(burst.rows.map(\.id))
        bot.messages.removeAll { heldIDs.contains($0.id) }
        let cancelledText = burst.rows.map(\.content).filter { !$0.isEmpty }.joined(separator: "\n")
        let attachments = burst.rows.flatMap(\.attachments)
        if restoreDraft {
            if !cancelledText.isEmpty {
                let existing = drafts.text(for: bot.id)
                let merged = existing.isEmpty ? cancelledText : cancelledText + "\n" + existing
                drafts.set(merged, for: bot.id)
                composerFocus = bot.id
            }
            if !attachments.isEmpty {
                attachmentIntake(for: bot.id).items.insert(contentsOf: attachments, at: 0)
            }
        } else if !attachments.isEmpty {
            discardAttachments(attachments)
        }
        objectWillChange.send(); save()
        return cancelledText
    }

    /// The bot whose active held burst ends with `message`, when inline Send now / Cancel controls should show on it.
    func heldBurstBot(forLastRow message: ChatMessage) -> Bot? {
        guard message.isHeldForBurst, let bot = recentBot(holding: message),
              turns.bursts[bot.id]?.rows.last === message else { return nil }
        return bot
    }

    private func restartBurstTimer(for bot: Bot) {
        guard var burst = turns.bursts[bot.id] else { return }
        burst.timer?.cancel()
        let quiet = burst.isComposingFollowUp ? max(burstTypingQuiet, burstQuiet) : burstQuiet
        burst.deadline = now().addingTimeInterval(Double(quiet.components.seconds) + Double(quiet.components.attoseconds) / 1e18)
        burst.timer = Task { [weak self, weak bot] in
            try? await Task.sleep(for: quiet)
            guard !Task.isCancelled, let self, let bot else { return }
            self.flushBurst(for: bot)
        }
        turns.bursts[bot.id] = burst
    }

    /// Sends the held lines now, as one message.
    /// With `settle`, a burst waiting for its sentence is sent without it: what follows must not overtake it.
    func flushBurst(for bot: Bot, settle: Bool = false) {
        defer { if settle { finishPendingFlush(for: bot) } }
        // An earlier burst still waiting for its sentence goes first.
        finishPendingFlush(for: bot)
        guard let burst = turns.bursts.removeValue(forKey: bot.id) else { return }
        burst.timer?.cancel()
        if let claim = foldableWaitingClaim(for: bot, joining: burst.rows) { fold(burst.rows, into: claim, bot: bot) } else { sendBurst(burst.rows, bot: bot) }
    }

    /// The bot's last waiting direct message, when it can still take more lines: it is a plain turn that nothing is
    /// sending, steering or checking, and the merged text and files stay within what the server takes. A burst that
    /// quotes another message never joins, and nothing joins a message that a server or bot already has.
    func foldableWaitingClaim(for bot: Bot, joining rows: [ChatMessage] = []) -> QueuedNextMessage? {
        guard !usesWorkspaceQueue(bot), storeRestoreOffer == nil, !turns.saveFailing, rows.allSatisfy({ $0.replyToID == nil }),
              let claim = turns.nextMessages.last(where: { $0.conversation === bot }),
              claim.kind == .turn, !claim.restored, claim.bubble.role == .user, claim.bubble.metadata[Submission.server] == nil,
              claim.bubble.metadata[TurnWaitCopy.key] == "waiting",
              claim.bubble.metadata[Self.herdrTaskIDKey] == nil,
              claim.bubble.metadata[OutgoingMessageReceipt.deliveredKey] != "1",
              claim.bubble.metadata[OutgoingMessageReceipt.readKey] != "1", tracksPredecessor(of: claim.bubble, in: bot),
              !claim.bubble.isDraftSend, claim.bubble.metadata[TurnWaitCopy.explicitQueue] != "1",
              !turns.inFlightSteers.contains(claim.bubble.id), !turns.checkingPromptQueues.contains(claim.id),
              bot.messages.contains(where: { $0 === claim.bubble }) else { return nil }
        let files = claim.bubble.attachments + rows.flatMap(\.attachments)
        let preview = ChatMessage(role: .user, content: mergedContent(claim.bubble, rows), metadata: claim.bubble.metadata, replyToID: claim.bubble.replyToID, attachments: files)
        guard (try? validateArtifactAccess(preview, botID: bot.id)) != nil,
              (try? checkHerdrDraft(preview.modelText, attachments: files, bot: bot)) != nil else { return nil }
        return claim
    }

    private func mergedContent(_ bubble: ChatMessage, _ rows: [ChatMessage]) -> String {
        ([bubble.content] + rows.map(\.content)).filter { !$0.isEmpty }.joined(separator: "\n")
    }

    /// The held lines join the waiting message instead of queueing one of their own.
    private func fold(_ rows: [ChatMessage], into claim: QueuedNextMessage, bot: Bot) {
        let held = Set(rows.map(\.id))
        let heldOrder = rows.map(\.id)
        let bubble = claim.bubble
        let before = (bubble.content, bubble.attachments)
        bubble.content = mergedContent(bubble, rows)
        bubble.attachments += rows.flatMap(\.attachments)
        guard recordNextMessage(claim, .waiting, foldedBaseText: before.0, foldedHeldIDs: heldOrder) else {
            // The ledger refused: the waiting message stays as it was and the lines go their own way.
            (bubble.content, bubble.attachments) = before
            sendHeldRows(rows, bot: bot); return
        }
        let addedAttachments = rows.flatMap(\.attachments)
        if !addedAttachments.isEmpty {
            let staged = ChatMessage(role: .user, content: "", attachments: addedAttachments)
            captureAttachments(staged, readers: [bot.id])
            bubble.attachments = before.1 + staged.attachments
        }
        bot.messages.removeAll { held.contains($0.id) }
        objectWillChange.send(); saveNow()
        if turns.saveFailing {
            (bubble.content, bubble.attachments) = before
            recordNextMessage(claim, .waiting)
            keepUnsent(rows, bot: bot)
            saveNow()
            return
        }
        // Clear recovery fold metadata once store.json durably holds the merged text.
        recordNextMessage(claim, .waiting)
        didFlushBurst(bubble, rows: rows.count, bot: bot, outcome: .folded)
        acknowledgeFold(rows, into: claim, bot: bot, contextAnchor: bubble)
    }

    /// Splits persisted held rows into their original burst batches in chronological order.
    static func heldBatches(in messages: [ChatMessage]) -> [[ChatMessage]] {
        var batches: [[ChatMessage]] = []
        var lastToken: String?
        var lastReplyTo: UUID?
        for row in messages where row.isHeldForBurst {
            let token = row.metadata[QuickAckKey.held] ?? "1"
            let legacySameToken = token == "1" && lastToken == "1" && lastReplyTo == row.replyToID
            let explicitSameToken = token != "1" && token == lastToken
            if !batches.isEmpty && (explicitSameToken || legacySameToken) {
                batches[batches.count - 1].append(row)
            } else {
                batches.append([row])
            }
            lastToken = token
            lastReplyTo = row.replyToID
        }
        return batches
    }

    /// Lines held when the app quit were never sent: each persisted burst goes out once, in order, when it starts again.
    func flushHeldRowsFromLastRun() {
        for bot in bots {
            let batches = Self.heldBatches(in: bot.messages)
            guard !batches.isEmpty else { continue }
            turns.bursts.removeValue(forKey: bot.id)?.timer?.cancel()
            for rows in batches {
                sendHeldRows(rows, bot: bot)
            }
        }
    }

    /// Held lines that are not to be sent: they become one ordinary message marked unsent, with the Retry warning.
    func keepUnsent(_ rows: [ChatMessage], bot: Bot) {
        let first = rows[0]
        let held = Set(rows.map(\.id))
        let index = bot.messages.firstIndex { $0 === first } ?? bot.messages.endIndex
        bot.messages.removeAll { held.contains($0.id) }
        first.content = rows.map(\.content).filter { !$0.isEmpty }.joined(separator: "\n")
        first.attachments = rows.flatMap(\.attachments)
        first.metadata[QuickAckKey.held] = nil
        clearUnattemptedSubmission(first)
        if rows.count > 1 { first.metadata[QuickAckKey.burstCount] = String(rows.count) }
        markSteerFailure(first, recipient: nil)
        bot.messages.insert(first, at: min(index, bot.messages.endIndex))
        addWarning(TurnWaitCopy.notSent, in: bot, after: first)
        objectWillChange.send(); save()
    }

    /// Held lines in a restored backup were not sent by this run: they come back as unsent messages, never re-sent.
    func keepHeldRowsUnsentAfterRestore() {
        var changed = false
        for bot in bots {
            for rows in Self.heldBatches(in: bot.messages) {
                convertHeldRowsToUnsent(rows, in: bot)
                changed = true
            }
        }
        if changed { objectWillChange.send(); save() }
    }

    /// Converts held burst rows inside `bots` to unsent messages in place (without saving), so restored snapshots
    /// can be sanitized before being published to disk.
    func convertHeldRowsToUnsent(in bots: [Bot]) {
        for bot in bots {
            for rows in Self.heldBatches(in: bot.messages) { convertHeldRowsToUnsent(rows, in: bot) }
        }
    }

    private func convertHeldRowsToUnsent(_ rows: [ChatMessage], in bot: Bot) {
        let first = rows[0]
        let held = Set(rows.map(\.id))
        let index = bot.messages.firstIndex { $0 === first } ?? bot.messages.endIndex
        bot.messages.removeAll { held.contains($0.id) }
        first.content = rows.map(\.content).filter { !$0.isEmpty }.joined(separator: "\n")
        first.attachments = rows.flatMap(\.attachments)
        first.metadata[QuickAckKey.held] = nil
        clearUnattemptedSubmission(first)
        if rows.count > 1 { first.metadata[QuickAckKey.burstCount] = String(rows.count) }
        first.metadata[SteerKey.steer] = "failed"
        bot.messages.insert(first, at: min(index, bot.messages.endIndex))
        addWarning(TurnWaitCopy.notSent, in: bot, after: first)
    }

    @discardableResult func sendHeldRows(_ rows: [ChatMessage], bot: Bot, sentence: String? = nil, ack: AckNote = .skipped, ackMs: Int = 0) -> ChatMessage {
        let first = rows[0]
        let held = Set(rows.map(\.id))
        let index = bot.messages.firstIndex { $0 === first } ?? bot.messages.endIndex
        bot.messages.removeAll { held.contains($0.id) }
        // Transition the held rows and their delivery owner together inside `dispatch` (which commits synchronously
        // before network I/O), never saving an intermediate ownerless user bubble on disk.
        first.content = rows.map(\.content).filter { !$0.isEmpty }.joined(separator: "\n")
        first.attachments = rows.flatMap(\.attachments)
        first.metadata[QuickAckKey.held] = nil
        if let sentence { first.metadata[QuickAckKey.sentence] = sentence; first.metadata[QuickAckKey.forwarded] = "1" }
        if rows.count > 1 { first.metadata[QuickAckKey.burstCount] = String(rows.count) }
        let accepted = dispatch(first, bot: bot, conversation: bot, waitWhenFull: true)
        let outcome: BurstOutcome
        if !accepted {
            clearUnattemptedSubmission(first)
            markSteerFailure(first, recipient: nil)
            if !bot.messages.contains(where: { $0 === first }) { bot.messages.insert(first, at: min(index, bot.messages.endIndex)) }
            addWarning(TurnWaitCopy.notSent, in: bot, after: first)
            outcome = .refused
            objectWillChange.send(); saveNow()
        } else {
            outcome = dispatchedOutcome(of: first)
            objectWillChange.send(); save()
        }
        didFlushBurst(first, rows: rows.count, bot: bot, outcome: outcome, ack: ack, ackMs: ackMs)
        return first
    }

    private func clearUnattemptedSubmission(_ row: ChatMessage) {
        guard row.metadata[Submission.attempted] == nil else { return }
        for key in [Submission.server, Submission.endpoint, Submission.model, Submission.template, Submission.replyCore, Submission.replyID] {
            row.metadata[key] = nil
        }
    }

    /// How a message that was just dispatched met its bot.
    func dispatchedOutcome(of row: ChatMessage) -> BurstOutcome {
        switch row.metadata[SteerKey.steer] {
        case "sent", "delivered": return .steered
        case "next", "queued": return .queued
        default: return row.metadata[TurnWaitCopy.key] == "waiting" ? .queued : .started
        }
    }

    private static let quickAckLog = Logger(subsystem: "SwarmHub", category: "quick-ack")

    /// Called after every flush: one log line (`scripts/quick-ack-savings.sh` reads it) and the in-memory tail.
    func didFlushBurst(_ row: ChatMessage, rows: Int, bot: Bot, outcome: BurstOutcome, ack: AckNote = .skipped, ackMs: Int = 0) {
        burstLog.append((rows: rows, outcome: outcome))
        if burstLog.count > 200 { burstLog.removeFirst(burstLog.count - 200) }
        Self.quickAckLog.notice("burst rows=\(rows, privacy: .public) outcome=\(outcome.rawValue, privacy: .public) ack=\(ack.rawValue, privacy: .public) ack_ms=\(ackMs, privacy: .public)")
    }
}

/// The line under a message that was just sent: what became of it and how long it has been. It follows the message
/// from the held burst to the first words of the reply and then goes, so a finished exchange looks as it always did.
extension AppStore {
    /// The direct Herdr bot whose last messages hold `message`: a row that has not settled is always near the end.
    func recentBot(holding message: ChatMessage) -> Bot? {
        var hasher = Hasher()
        for bot in bots { hasher.combine(ObjectIdentifier(bot)); hasher.combine(bot.historyRevision) }
        let key = hasher.finalize()
        if let kept = lookupCaches.recentRows, kept.key == key { return kept.bots[ObjectIdentifier(message)] }
        lookupCaches.recentRowBuilds += 1
        var holders: [ObjectIdentifier: Bot] = [:], rows: [ChatMessage] = []
        for bot in bots {
            for row in bot.messages.suffix(40) where holders[ObjectIdentifier(row)] == nil {
                holders[ObjectIdentifier(row)] = bot; rows.append(row)
            }
        }
        lookupCaches.recentRows = (key, holders, rows)
        return holders[ObjectIdentifier(message)]
    }

    func deliveryStatusLine(for message: ChatMessage, now: Date) -> String? {
        // Steers and corrections have their own receipt on the bubble.
        guard message.role == .user, !message.isSteer, !message.isCorrection else { return nil }
        if let busy = busyWaitLine(for: message, now: now) { return busy }
        let held = message.isHeldForBurst
        let waiting = message.isQueuedUserMessage
        // A plain row has a line only while a turn runs for it; check the cheap facts before any lookup.
        guard held || waiting || !runningTurns.isEmpty,
              !message.isDraftApproval, message.metadata[GoalKey.attempt] == nil, message.metadata[HerdrBotRelay.Key.kind] == nil,
              let bot = recentBot(holding: message), bot.backend == .herdr, bot.sampleProfile == nil else { return nil }
        let elapsed = " · " + ActivityCopy.duration(now.timeIntervalSince(message.createdAt))
        if held {
            let label = turns.bursts[bot.id]?.isComposingFollowUp == true ? "Waiting while you type…" : "Preparing to send"
            return label + elapsed
        }
        if waiting { return "Queued · starts after its current step" + elapsed }
        guard let reply = turn(in: bot)?.assistant, reply.metadata[TurnKey.forUser] == message.id.uuidString,
              reply.isStreaming, reply.content.isEmpty else { return nil }
        if reply.deliveryReceipt != nil { return "Accepted by workspace" + elapsed }
        if reply.metadata[TurnKey.reconnecting] == "1" { return TurnErrorCopy.reconnecting + elapsed }
        return "Sending" + elapsed
    }
}
