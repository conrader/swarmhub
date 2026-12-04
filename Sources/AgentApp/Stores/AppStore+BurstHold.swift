import Foundation

/// Lines sent to a bot in a quick burst, not yet sent: they are in the chat (marked `burstHeld`) until the person
/// pauses, then go to the bot as one message.
struct HeldBurst {
    var rows: [ChatMessage]
    var deadline: Date
    var timer: Task<Void, Never>?
}

/// How a flushed burst went; the status line under it and the acknowledgement follow from it.
enum BurstOutcome { case started, steered, queued, folded, refused }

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
                flushBurst(for: bot)
            }
        }
        let row = ChatMessage(role: .user, content: text, createdAt: now(), metadata: [QuickAckKey.held: "1"], replyToID: replyToID, attachments: attachments)
        bot.messages.append(row)
        var burst = turns.bursts[bot.id] ?? HeldBurst(rows: [], deadline: .now, timer: nil)
        burst.rows.append(row)
        turns.bursts[bot.id] = burst
        objectWillChange.send(); save()
        restartBurstTimer(for: bot)
        return true
    }

    /// The person is still typing: the burst waits another `burstQuiet`.
    func noteComposerTyping(_ bot: Bot) {
        guard turns.bursts[bot.id] != nil else { return }
        restartBurstTimer(for: bot)
    }

    private func restartBurstTimer(for bot: Bot) {
        guard var burst = turns.bursts[bot.id] else { return }
        burst.timer?.cancel()
        let quiet = burstQuiet
        burst.deadline = now().addingTimeInterval(Double(quiet.components.seconds) + Double(quiet.components.attoseconds) / 1e18)
        burst.timer = Task { [weak self, weak bot] in
            try? await Task.sleep(for: quiet)
            guard !Task.isCancelled, let self, let bot else { return }
            self.flushBurst(for: bot)
        }
        turns.bursts[bot.id] = burst
    }

    /// Sends the held lines now, as one message.
    func flushBurst(for bot: Bot) {
        guard let burst = turns.bursts.removeValue(forKey: bot.id) else { return }
        burst.timer?.cancel()
        sendHeldRows(burst.rows, bot: bot)
    }

    /// Lines held when the app quit were never sent: they go out once, as one message, when it starts again.
    func flushHeldRowsFromLastRun() {
        for bot in bots {
            let rows = bot.messages.filter(\.isHeldForBurst)
            guard !rows.isEmpty else { continue }
            turns.bursts.removeValue(forKey: bot.id)?.timer?.cancel()
            sendHeldRows(rows, bot: bot)
        }
    }

    private func sendHeldRows(_ rows: [ChatMessage], bot: Bot) {
        guard let first = rows.first else { return }
        let held = Set(rows.map(\.id))
        let index = bot.messages.firstIndex { $0 === first } ?? bot.messages.endIndex
        bot.messages.removeAll { held.contains($0.id) }
        // The merged row replaces the held ones and is saved as an ordinary message before it is dispatched, so a
        // quit in between never sends the lines again.
        first.content = rows.map(\.content).filter { !$0.isEmpty }.joined(separator: "\n")
        first.attachments = rows.flatMap(\.attachments)
        first.metadata[QuickAckKey.held] = nil
        if rows.count > 1 { first.metadata[QuickAckKey.burstCount] = String(rows.count) }
        bot.messages.insert(first, at: min(index, bot.messages.endIndex))
        objectWillChange.send(); save()
        let accepted = dispatch(first, bot: bot, conversation: bot, waitWhenFull: true)
        let outcome: BurstOutcome
        if !accepted {
            first.metadata[SteerKey.steer] = "failed"
            if !bot.messages.contains(where: { $0 === first }) { bot.messages.insert(first, at: min(index, bot.messages.endIndex)) }
            addWarning(TurnWaitCopy.notSent, in: bot, after: first)
            outcome = .refused
        } else {
            switch first.metadata[SteerKey.steer] {
            case "sent", "delivered": outcome = .steered
            case "next", "queued": outcome = .queued
            default: outcome = first.metadata[TurnWaitCopy.key] == "waiting" ? .queued : .started
            }
        }
        objectWillChange.send(); save()
        didFlushBurst(first, rows: rows.count, bot: bot, outcome: outcome)
    }

    /// Called after every flush; the acknowledgement and the status line hang on it.
    func didFlushBurst(_ row: ChatMessage, rows: Int, bot: Bot, outcome: BurstOutcome) {}
}
