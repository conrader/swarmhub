import Foundation

/// A flushed burst that waits briefly for its acknowledgement sentence before it is sent. It ends once: when the
/// sentence arrives, when the wait runs out, or when something else is sent to the chat (which must not overtake it).
@MainActor final class PendingFlush {
    private var finish: ((String?) -> Void)?
    private let timer: Task<Void, Never>
    /// The request behind the wait; it ends with it when the bot goes away.
    var request: Task<String?, Never>?
    /// The held lines the wait is for.
    var rows: [ChatMessage] = []
    init(wait: Duration, finish: @escaping (String?) -> Void) {
        self.finish = finish
        var expire: (() -> Void)?
        timer = Task { try? await Task.sleep(for: wait); if !Task.isCancelled { expire?() } }
        expire = { [weak self] in self?.complete(nil) }
    }
    /// Drops the wait without sending anything.
    func cancel() { finish = nil; timer.cancel(); request?.cancel() }
    func complete(_ sentence: String?) {
        guard let finish else { return }
        self.finish = nil
        timer.cancel()
        finish(sentence)
    }
}

/// Set once by the request task before it ends the wait, read by the wait's completion (both on the main actor).
@MainActor private final class FlagBox { var value = false }

extension AppStore {
    /// Asks the workspace server for one sentence about `row` (nil: this message gets none). The answer is nil too
    /// when the server has no such route or fails: an acknowledgement is never worth an alert.
    func requestAcknowledgement(for row: ChatMessage, bot: Bot, status: QuickAck.Status, replacing: Bool = false, contextAnchor: ChatMessage? = nil) -> Task<String?, Never>? {
        let text = row.content
        guard !usesWorkspaceQueue(bot), row.metadata[Submission.server] == nil, bot.backend == .herdr, bot.sampleProfile == nil, replacing || row.metadata[QuickAckKey.sentence] == nil,
              !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, text.count <= QuickAck.textLimit,
              !QuickAck.isTrivial(text, attachmentCount: row.attachments.count),
              let client = try? herdrClient(for: herdrServer(for: bot)) else { return nil }
        let before = QuickAck.context(before: contextAnchor ?? row, in: bot.messages), id = row.id, botID = bot.id
        return Task {
            guard let answer = try? await client.acknowledge(bot: botID, messageID: id, text: text, before: before, status: status) else { return nil }
            let sentence = answer.trimmingCharacters(in: .whitespacesAndNewlines)
            return sentence.isEmpty || sentence.count > QuickAck.sentenceLimit || sentence.contains(where: \.isNewline) ? nil : sentence
        }
    }

    /// How the merged message will meet the bot: into its running turn, behind its work, or as a new turn.
    func quickAckStatus(for bot: Bot) -> QuickAck.Status {
        if turn(in: bot)?.steerAvailable == true { return .steered }
        return turn(in: bot) != nil || hasWaitingTurn(in: bot) ? .queued : .starting
    }

    /// The merged text of held rows, as one row would carry it (the first row's id, for the server's cache).
    func mergedPreview(of rows: [ChatMessage]) -> ChatMessage {
        ChatMessage(id: rows[0].id, role: .user, content: rows.map(\.content).filter { !$0.isEmpty }.joined(separator: "\n"),
                    metadata: rows[0].metadata, replyToID: rows[0].replyToID, attachments: rows.flatMap(\.attachments))
    }

    /// Whether the merged lines still pass the size checks with `sentence` added to what is sent.
    func sentenceFits(_ sentence: String, rows: [ChatMessage], bot: Bot) -> Bool {
        let preview = mergedPreview(of: rows)
        preview.metadata[QuickAckKey.sentence] = sentence; preview.metadata[QuickAckKey.forwarded] = "1"
        return (try? checkHerdrDraft(preview.modelText, attachments: preview.attachments, bot: bot)) != nil
    }

    /// Stop: a burst held or waiting for its sentence is not sent. Its lines stay in the chat as one unsent message
    /// each burst, with Retry.
    func cancelHeldLines(for bot: Bot) {
        var groups: [[ChatMessage]] = []
        if let pending = turns.pendingFlushes.removeValue(forKey: bot.id) { groups.append(pending.rows); pending.cancel() }
        if let burst = turns.bursts.removeValue(forKey: bot.id) { burst.timer?.cancel(); groups.append(burst.rows) }
        for rows in groups where !rows.isEmpty { keepUnsent(rows, bot: bot) }
    }

    /// Ends a pending wait now, so a later send goes out after the burst it follows.
    func finishPendingFlush(for bot: Bot) { turns.pendingFlushes[bot.id]?.complete(nil) }

    /// Sends a flushed burst, with the acknowledgement asked for around it. A message that starts a new turn waits up to
    /// `forwardWait` for its sentence so the bot hears it too; a steered or queued one goes at once and picks the
    /// sentence up asynchronously if it arrives before the turn settles.
    func sendBurst(_ rows: [ChatMessage], bot: Bot) {
        let status = quickAckStatus(for: bot)
        guard let ask = requestAcknowledgement(for: mergedPreview(of: rows), bot: bot, status: status) else {
            sendHeldRows(rows, bot: bot); return
        }
        guard status == .starting else {
            let first = sendHeldRows(rows, bot: bot, ack: .late)
            let revision = (turns.quickAckRevisions[first.id] ?? 0) + 1
            turns.quickAckRevisions[first.id] = revision
            let expectedContent = first.content
            Task { [weak self] in
                guard let sentence = await ask.value, let self,
                      self.turns.quickAckRevisions[first.id] == revision,
                      first.content == expectedContent else { return }
                self.storeAcknowledgement(sentence, on: first, bot: bot)
            }
            return
        }
        let id = bot.id
        let asked = ContinuousClock.now
        let failedEarly = FlagBox()
        let pending = PendingFlush(wait: forwardWait) { [weak self, weak bot] sentence in
            guard let self, let bot else { return }
            self.turns.pendingFlushes[id] = nil
            guard self.bots.contains(where: { $0 === bot }), rows.allSatisfy({ row in bot.messages.contains { $0 === row } }) else { return }
            let elapsed = ContinuousClock.now - asked
            let ms = Int(elapsed.components.seconds * 1000 + elapsed.components.attoseconds / 1_000_000_000_000_000)
            // The sentence adds to what is sent: when the message no longer fits with it, it goes without.
            let fitting = sentence.flatMap { self.sentenceFits($0, rows: rows, bot: bot) ? $0 : nil }
            let ack: AckNote = fitting != nil ? .forwarded : failedEarly.value ? .failed : .none
            let first = self.sendHeldRows(rows, bot: bot, sentence: fitting, ack: ack, ackMs: ms)
            if fitting == nil {
                let known = sentence
                Task { [weak self] in
                    let late: String?
                    if let known { late = known } else { late = await ask.value }
                    if let late { self?.storeAcknowledgement(late, on: first, bot: bot) }
                }
            }
        }
        turns.pendingFlushes[id] = pending
        pending.request = ask; pending.rows = rows
        // A failed or empty answer ends the wait too: the message goes at once, without a sentence.
        Task { let answer = await ask.value; failedEarly.value = answer == nil; pending.complete(answer) }
    }

    /// A late sentence only goes to the bot if the original turn is still waiting.
    /// For a live steer that dispatched immediately, attach the sentence while the steer is still active in the running turn.
    func storeAcknowledgement(_ sentence: String, on row: ChatMessage, bot: Bot) {
        guard row.metadata[Submission.server] == nil, row.workspaceStatus == nil else { return }
        if let steer = row.metadata[SteerKey.steer] {
            guard (steer == "sent" || steer == "delivered"), turn(in: bot) != nil else { return }
        }
        guard row.metadata[SteerKey.explicitNext] == nil,
              bot.messages.contains(where: { $0 === row }) else { return }
        let waiting = row.metadata[TurnWaitCopy.key] == "waiting" && !turns.inFlightSteers.contains(row.id)
        // What the bot was already sent stays as it was told.
        guard waiting || row.metadata[QuickAckKey.forwarded] != "1" else { return }
        row.metadata[QuickAckKey.sentence] = sentence
        if waiting {
            row.metadata[QuickAckKey.forwarded] = sentenceFits(sentence, rows: [row], bot: bot) ? "1" : nil
        } else if let assistant = turn(in: bot)?.assistant,
                  assistant.metadata[TurnKey.forUser] == row.id.uuidString,
                  assistant.isStreaming, assistant.content.isEmpty {
            assistant.streamingPlaceholder = sentence
        }
        objectWillChange.send(); save()
    }

    /// Lines joined to a waiting message: the sentence is asked for the whole merged message and replaces the old one.
    /// Without a new sentence the old one (about the first part only) is no longer forwarded.
    func acknowledgeFold(_ rows: [ChatMessage], into claim: QueuedNextMessage, bot: Bot, contextAnchor: ChatMessage) {
        let bubble = claim.bubble
        let revision = (turns.quickAckRevisions[bubble.id] ?? 0) + 1
        turns.quickAckRevisions[bubble.id] = revision
        let expectedContent = bubble.content
        let preview = ChatMessage(id: rows[0].id, role: .user, content: bubble.content, metadata: bubble.metadata,
                                  replyToID: bubble.replyToID, attachments: bubble.attachments)
        let ask = requestAcknowledgement(for: preview, bot: bot, status: .queued, replacing: true, contextAnchor: contextAnchor)
        if ask == nil { dropStaleForward(on: bubble) }
        guard let ask else { return }
        Task { [weak self] in
            let sentence = await ask.value
            guard let self, self.turns.quickAckRevisions[bubble.id] == revision, bubble.content == expectedContent else { return }
            if let sentence { self.storeAcknowledgement(sentence, on: bubble, bot: bot) } else { self.dropStaleForward(on: bubble) }
        }
    }

    private func dropStaleForward(on bubble: ChatMessage) {
        guard bubble.metadata[TurnWaitCopy.key] == "waiting", !turns.inFlightSteers.contains(bubble.id),
              bubble.metadata[QuickAckKey.forwarded] != nil else { return }
        bubble.metadata[QuickAckKey.forwarded] = nil
        objectWillChange.send(); save()
    }
}
