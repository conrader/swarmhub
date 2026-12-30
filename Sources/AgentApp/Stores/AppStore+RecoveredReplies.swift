import CryptoKit
import Foundation

/// Identifies the request as the workspace saved it, including any launch instructions,
/// without copying those instructions into the transcript again.
struct HerdrDeliveryReceipt: Codable, Equatable, Sendable {
    let server, core, address: String
    let createdMs: UInt64
    let after: Int
    let taskDigest: Data
    var botID: UUID? = nil
    var taskID: Int? = nil
    var personQueued: Bool? = nil
    var codexReference: String? = nil

    init(server: String, turn: HerdrClient.Turn, text: String) {
        self.server = server
        core = turn.core
        address = turn.address
        createdMs = turn.createdMs
        after = turn.after
        taskDigest = Self.digest(text)
        taskID = turn.taskID
        personQueued = turn.personQueued ? true : nil
        codexReference = turn.codexReference
    }

    private static func digest(_ text: String) -> Data { Data(SHA256.hash(data: Data(text.utf8))) }

    enum Outcome {
        case waiting, sent, unresolved
        case notSent(String?)
        case answered(HerdrClient.Item, [HerdrPublishedResult])
    }

    func resolve(_ items: [HerdrClient.Item]) -> Outcome {
        let rows = items.filter { $0.id > after }.sorted { $0.id < $1.id }
        if personQueued == true, let taskID {
            guard let task = rows.first(where: { $0.id == taskID && $0.kind == "task" }) else { return .waiting }
            switch task.state {
            case "pending": return .waiting
            case "not_sent": return .notSent(task.detail)
            case "sent", "start_not_observed", "unconfirmed":
                if let reply = rows.first(where: {
                    $0.id > taskID && $0.kind == "reply" && !$0.isMemoryProposal && !$0.isEmailDraft && !$0.text.isEmpty
                        && ($0.replyToId == taskID || $0.replyToIds?.contains(taskID) == true || $0.answerTo?.id == taskID)
                }) { return .answered(reply, []) }
                if task.state == "unconfirmed" { return .unresolved }
                return task.startNotObserved ? .waiting : .sent
            default: return .unresolved
            }
        }
        guard let task = rows.firstIndex(where: { $0.kind == "task" }) else { return .waiting }
        guard rows[task].reachedAgent, Self.digest(rows[task].text) == taskDigest else { return .unresolved }
        let following = rows.suffix(from: task + 1)
        // Two writers may have sent identical text after the same cursor.
        guard !following.contains(where: { $0.reachedAgent && Self.digest($0.text) == taskDigest }) else { return .unresolved }
        var results: [HerdrPublishedResult] = []
        let session = HerdrEmailDraft.Session(core: core, address: address, createdMs: createdMs)
        for item in following {
            if item.reachedAgent { return .unresolved }
            if item.kind == "reply", !item.isMemoryProposal, !item.isEmailDraft,
               item.replyTo == nil, item.answerTo.map({ $0.id == rows[task].id }) ?? true,
               !item.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return .answered(item, results)
            }
            if let result = HerdrPublishedResult.from(item, session: session) { results.append(result) }
        }
        return .waiting
    }

    func read(from client: HerdrClient, session: HerdrClient.QueueStatus? = nil) async throws -> Outcome {
        var items: [HerdrClient.Item] = []
        var before: Int?
        repeat {
            try Task.checkCancellation()
            let page = try await client.historyPage(core: session?.core ?? core, address: session?.address ?? address,
                                                    createdMs: session?.createdMs ?? createdMs, before: before)
            items.append(contentsOf: page.items)
            guard let next = page.before, next > after else { break }
            guard before.map({ next < $0 }) ?? true else { return .unresolved }
            before = next
        } while true
        return resolve(items)
    }
}

extension AppStore {
    /// A busy agent can take a message after the workspace gave up on confirming it, and the workspace then corrects
    /// the receipt (#todo-8305). For this long the app keeps reading; Send again is offered only after it.
    static let lateConfirmationWindow: TimeInterval = 10 * 60

    func recoverAcceptedReplies() {
        for bot in bots where bot.backend == .herdr && !bot.isReadOnlyArchive {
            for row in bot.messages where row.deliveryReceipt != nil {
                recoverAcceptedReply(in: bot, row: row)
            }
        }
        for group in groups {
            for row in group.messages where row.stopUnconfirmed && row.deliveryReceipt != nil {
                guard let author = bots.first(where: { $0.id == row.authorID }) else { continue }
                recoverAcceptedReply(in: author, row: row, group: group)
            }
        }
    }

    func canRecoverSavedReply(_ row: ChatMessage, in bot: Bot) -> Bool {
        guard let receipt = row.deliveryReceipt, bot.backend == .herdr, !bot.isReadOnlyArchive,
              receipt.server == herdrServer(for: bot).id, !row.isStreaming else { return false }
        if receipt.botID != nil, let user = trigger(of: row, in: bot), user.metadata[Submission.server] != nil,
           !matchesSubmission(user, server: herdrServer(for: bot)) { return false }
        return row.stopUnconfirmed || (row.turnState == .incomplete && row.metadata[TurnKey.why] != "error")
    }

    func recoverAcceptedReply(in bot: Bot, row: ChatMessage, group: GroupChat? = nil) {
        guard let receipt = row.deliveryReceipt, !row.checkingSavedReply, canRecoverSavedReply(row, in: bot) else { return }
        row.checkingSavedReply = true
        if row.hidesQueuedReplyPlaceholder { bot.objectWillChange.send() }
        Task { [weak self, weak bot, weak row] in
            defer {
                row?.checkingSavedReply = false
                bot?.objectWillChange.send()
            }
            var delay = 2
            while let self, let bot, let row, !Task.isCancelled {
                guard await self.checkRecoveredReply(receipt, bot: bot, row: row, group: group) else { return }
                do { try await Task.sleep(for: .seconds(delay)) } catch { return }
                delay = min(delay * 2, 30)
            }
        }
    }

    /// Recheck ownership after network I/O. A chat can be removed, moved or stopped while offline.
    func checkRecoveredReply(_ receipt: HerdrDeliveryReceipt, bot: Bot, row: ChatMessage, group: GroupChat? = nil) async -> Bool {
        let server = herdrServer(for: bot)
        let conversation: any Conversation = group as (any Conversation)? ?? bot
        func current() -> Bool {
            if let group, !(groups.contains { $0 === group } && group.memberIDs.contains(bot.id) && row.authorID == bot.id && row.stopUnconfirmed) { return false }
            return storeRestoreOffer == nil && bots.contains { $0 === bot } && canRecoverSavedReply(row, in: bot)
                && herdrServer(for: bot) == server && conversation.messages.contains { $0 === row }
                && row.deliveryReceipt == receipt
        }
        // A reply can also lose its recovery path while the history read is in flight.
        defer {
            if !current(), group == nil, !turns.saveFailing,
               turns.nextMessages.contains(where: { $0.conversation === bot && $0.predecessor != .conversation }) {
                sendQueuedNextMessage()
            }
        }
        guard let client = try? herdrClient(for: server) else {
            return !Task.isCancelled && current()
        }
        var outcome: HerdrDeliveryReceipt.Outcome
        var journalCore = receipt.core
        var unconfirmed = false
        guard current() else { return false }
        do {
            if let id = receipt.botID, let task = receipt.taskID {
                let started = ContinuousClock.now
                let status: HerdrClient.QueueStatus = try await HerdrClient.withDeliveryTransport {
                    try await client.get("/api/bots/\(id.uuidString.lowercased())/messages/\(task)")
                }
                guard current() else { return false }
                if let user = trigger(of: row, in: conversation) {
                    row.workspaceQuestion = user
                    if status.state == "not_sent" || !row.content.isEmpty {
                        user.retireWorkspaceStatus()
                    } else {
                        user.projectWorkspaceStatus(status.taskStatus, task: task, bot: id, server: server.id, started: started)
                    }
                    if user.metadata[Submission.reason] != status.detail {
                        user.metadata[Submission.reason] = status.detail
                        bot.objectWillChange.send()
                    }
                }
                if status.state == "pending" { return true }
                if status.state == "sent" && status.detail == "quota_choice" {
                    updateHerdrDelivery(.sent, for: row, in: conversation)
                    trigger(of: row, in: conversation)?.retireWorkspaceStatus()
                    row.deliveryReceipt = nil
                    if row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                       let rowIndex = conversation.messages.firstIndex(where: { $0 === row }) {
                        conversation.messages.remove(at: rowIndex)
                    }
                    bot.objectWillChange.send()
                    objectWillChange.send()
                    save()
                    return false
                }
                unconfirmed = status.state == "unconfirmed"
                if status.state == "not_sent" { outcome = .notSent(status.detail) }
                else if status.state == "sent" || status.state == "start_not_observed" || (unconfirmed && !status.address.isEmpty) {
                    journalCore = status.core
                    outcome = try await HerdrClient.withDeliveryTransport {
                        try await receipt.read(from: client, session: status)
                    }
                } else { outcome = .unresolved }
            } else {
                outcome = try await receipt.read(from: client)
            }
        } catch HerdrClient.Failure.http(let code, _) where code == 404 || code == 410 {
            outcome = .unresolved
        } catch {
            return !Task.isCancelled && current()
        }
        guard current() else { return false }
        if unconfirmed, let user = trigger(of: row, in: conversation) {
            switch outcome {
            case .answered, .notSent, .sent: break
            case .waiting, .unresolved:
                let since = user.workspaceUnconfirmedSince ?? now()
                user.workspaceUnconfirmedSince = since
                if now().timeIntervalSince(since) < Self.lateConfirmationWindow {
                    if herdrDelivery(for: row, in: conversation) != .unconfirmed {
                        updateHerdrDelivery(.unconfirmed, for: row, in: conversation)
                        bot.objectWillChange.send()
                        save()
                    }
                    return true
                }
                outcome = .unresolved
            }
        }
        switch outcome {
        case .waiting, .sent:
            if case .sent = outcome {
                if let user = trigger(of: row, in: conversation) {
                    markTurnTriggerDelivered(for: row, in: conversation)
                    _ = user
                }
                if herdrDelivery(for: row, in: conversation) != .sent {
                    updateHerdrDelivery(.sent, for: row, in: conversation)
                    bot.objectWillChange.send()
                    save()
                }
            }
            if receipt.botID != nil { return true }
            let workspace: HerdrClient.Workspace
            do {
                workspace = try await client.workspace()
            } catch {
                return !Task.isCancelled && current()
            }
            guard current() else { return false }
            let agent = workspace.agents.first { $0.address == receipt.address && $0.createdMs == receipt.createdMs && $0.isLive }
            if workspace.core == receipt.core, let agent {
                let status = if let reference = receipt.codexReference {
                    agent.codexStatus(for: reference)
                } else if receipt.personQueued == true {
                    HerdrTurnStatus.of(agentState: agent.status?.state ?? "", program: workspace.program(of: agent),
                                       detail: agent.status?.msg, began: false, starting: false)
                } else {
                    nil as HerdrTurnStatus?
                }
                if let status {
                    let changed = updateHerdrRuntimeWarning(status, for: row)
                    let failed = status.providerFailure != nil
                    if failed {
                        row.turnState = .incomplete
                        row.metadata[TurnKey.why] = "error"
                        row.deliveryReceipt = nil
                    }
                    if changed || failed { bot.objectWillChange.send(); save() }
                    if failed { return false }
                }
            }
            let sessionDead = workspace.core.map { $0 != receipt.core || agent == nil } ?? false
            if sessionDead {
                // Re-read history once to avoid a race where the reply landed right as the session exited.
                do {
                    outcome = try await receipt.read(from: client)
                } catch HerdrClient.Failure.http(let code, _) where code == 404 || code == 410 {
                    outcome = .unresolved
                } catch {
                    return !Task.isCancelled && current()
                }
                guard current() else { return false }
                switch outcome {
                case .waiting, .sent: outcome = .unresolved
                default: break
                }
            }
        default: break
        }
        switch outcome {
        case .waiting, .sent: return true
        case .unresolved:
            if receipt.personQueued == true, herdrDelivery(for: row, in: conversation) != .sent {
                updateHerdrDelivery(.unconfirmed, for: row, in: conversation)
            }
        case .notSent(let reason):
            updateHerdrDelivery(.failed, for: row, in: conversation)
            row.turnState = .notSent
            row.metadata[TurnKey.why] = "error"
            if let reason { addWarning(reason, in: conversation, after: row) }
        case .answered(let reply, let results):
            if receipt.personQueued == true { updateHerdrDelivery(.sent, for: row, in: conversation) }
            markTurnTriggerRead(for: row, in: conversation)
            restoreSavedAnswer(reply, results: results, for: row, in: bot, group: group, serverID: server.id, journalCore: journalCore)
        }
        trigger(of: row, in: conversation)?.retireWorkspaceStatus()
        row.deliveryReceipt = nil
        bot.objectWillChange.send()
        objectWillChange.send()
        save()
        return false
    }

    func restoreSavedAnswer(_ reply: HerdrClient.Item, results: [HerdrPublishedResult], for row: ChatMessage,
                                    in bot: Bot, group: GroupChat?, serverID: String, journalCore: String? = nil) {
        let conversation: any Conversation = group as (any Conversation)? ?? bot
        guard let index = conversation.messages.firstIndex(where: { $0 === row }) else { return }
        let journalID = "\(serverID):\(reply.id)"
        let sharedTasks = row.deliveryReceipt?.personQueued == true ? (reply.replyToIds ?? []) : []
        // The team feed may already have imported this answer while the client
        // was offline. Preserve its identity and link the existing row.
        if sharedTasks.count > 1 || row.deliveryReceipt?.botID == bot.id, row.attachments.isEmpty,
           row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
           let saved = conversation.messages.first(where: {
               $0 !== row && $0.role == .assistant && $0.metadata["herdrJournal"] == journalID
           }) {
            if let journalCore { saved.metadata[Submission.journalCore] = journalCore }
            if reply.isClaudeError { saved.markClaudeError() }
            if sharedTasks.count > 1 {
                saved.linkSharedWorkspaceReply(to: sharedTasks, serverID: serverID, in: conversation.messages)
            } else {
                Self.applyHerdrReplyCorrelation(to: saved, replyToId: reply.replyToId ?? row.deliveryReceipt?.taskID,
                                               replyToExcerpt: reply.replyToExcerpt, serverID: serverID, in: conversation.messages)
            }
            conversation.messages.remove(at: index)
            let dedupReplyToIDs = sharedTasks.count > 1
                ? sharedTasks
                : (reply.replyToId ?? row.deliveryReceipt?.taskID).map { [$0] } ?? []
            let dedupEnded = reply.atMs.map { Date(timeIntervalSince1970: Double($0) / 1000) }
            Self.repositionReplyAfterCoveredSteers(
                saved,
                replyID: reply.id,
                serverID: serverID,
                replyToTaskIDs: dedupReplyToIDs,
                replyDate: dedupEnded,
                replyAtMs: reply.atMs,
                in: &conversation.messages
            )
            return
        }
        row.metadata[HerdrMessageDelivery.runtimeWarningKey] = nil
        let origin = row.metadata[TurnReplyText.origin] ?? row.id.uuidString
        let replyToTaskIDs = sharedTasks.count > 1
            ? sharedTasks
            : (reply.replyToId ?? reply.answerTo?.id ?? reply.replyTo?.id ?? row.deliveryReceipt?.taskID).map { [$0] } ?? []
        let allowUnnumberedDelivered = row.deliveryReceipt?.personQueued != true
        let existingTrimmed = row.content.trimmingCharacters(in: .whitespacesAndNewlines)
        let replyTrimmed = reply.text.trimmingCharacters(in: .whitespacesAndNewlines)
        let alreadyHasCompleteReply = !existingTrimmed.isEmpty && existingTrimmed == replyTrimmed && results.isEmpty
        // Cross adjacent system rows, steers owned by this turn, and (for journal-ordered
        // workspace turns) any confirmed earlier user tasks preceding `reply.id` in the journal.
        var following: [ChatMessage] = []
        if !alreadyHasCompleteReply {
            for candidate in conversation.messages.suffix(from: index + 1) {
                if candidate.role == .system {
                    following.append(candidate)
                    continue
                }
                guard candidate.role == .user else { break }
                if candidate.metadata[SteerKey.steer] != nil {
                    guard (candidate.metadata[TurnReplyText.origin] ?? origin) == origin else { break }
                    following.append(candidate)
                } else if row.deliveryReceipt?.personQueued == true,
                          let taskID = Self.confirmedUserTaskID(candidate, serverID: serverID),
                          taskID < reply.id {
                    following.append(candidate)
                } else {
                    break
                }
            }
        }
        func coversSteer(_ candidate: ChatMessage) -> Bool {
            Self.steerCoveredByReply(
                candidate,
                replyID: reply.id,
                serverID: serverID,
                reply: row,
                replyToTaskIDs: replyToTaskIDs,
                replyAtMs: reply.atMs,
                allowUnnumberedDelivered: allowUnnumberedDelivered
            )
        }
        func precedesReplyInJournal(_ candidate: ChatMessage) -> Bool {
            if coversSteer(candidate) { return true }
            return row.deliveryReceipt?.personQueued == true
                && candidate.role == .user
                && candidate.metadata[SteerKey.steer] == nil
                && (Self.confirmedUserTaskID(candidate, serverID: serverID).map { $0 < reply.id } ?? false)
        }
        let ended = reply.atMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } ?? now()
        let answer: ChatMessage
        if let anchor = following.last(where: precedesReplyInJournal),
           let anchorIndex = conversation.messages.firstIndex(where: { $0 === anchor }) {
            for steered in following {
                if coversSteer(steered) {
                    steered.retireWorkspaceStatus()
                    steered.markReceiptRead()
                }
                if steered === anchor { break }
            }
            answer = replyPartAfterGuidance(row, origin: origin, at: max(ended, anchor.createdAt))
            if answer === row { conversation.messages.remove(at: index) }
            conversation.messages.insert(answer, at: anchorIndex + (answer === row ? 0 : 1))
        } else { answer = row }

        let earlier = conversation.messages.prefix { $0 !== answer }.filter {
            $0.role == .assistant && $0.metadata[TurnReplyText.origin] == origin
        }
        let prefix = TurnReplyText.joined(earlier)
        // Codex can save just its final answer, omitting earlier tool commentary. Other
        // providers can save a cumulative snapshot. Keep each earlier part exactly once.
        if !prefix.isEmpty, reply.text.hasPrefix(prefix + "\n\n"), reply.text.count > prefix.count + 2 {
            answer.content = String(reply.text.dropFirst(prefix.count + 2))
            answer.metadata[TurnReplyText.separator] = "\n\n"
        } else if !prefix.isEmpty, !answer.content.isEmpty,
                  reply.text.hasPrefix(prefix + (answer.metadata[TurnReplyText.separator] ?? "") + answer.content) {
            answer.content = String(reply.text.dropFirst(prefix.count + (answer.metadata[TurnReplyText.separator]?.count ?? 0)))
        } else {
            answer.content = reply.text
            if !prefix.isEmpty { answer.metadata[TurnReplyText.separator] = "\n\n" }
        }
        let receiptTaskID = row.deliveryReceipt?.taskID
        answer.isStreaming = false
        answer.turnState = .finished
        answer.deliveryReceipt = nil
        if reply.isClaudeError { answer.markClaudeError() }
        if let model = reply.codexModel {
            answer.runSummary = RunSummary(model: model, modelSource: reply.codexRerouted == true ? .rerouted : .configured,
                                           seconds: answer.runSummary?.seconds, tools: answer.runSummary?.tools ?? answer.activity?.total ?? 0)
        }
        let targetRow = earlier.first ?? answer
        targetRow.metadata["herdrJournal"] = journalID
        if let journalCore { targetRow.metadata[Submission.journalCore] = journalCore }
        if sharedTasks.count > 1 {
            targetRow.linkSharedWorkspaceReply(to: sharedTasks, serverID: serverID, in: conversation.messages)
        }
        lookupCaches.invalidateServerCards()
        let replyToId = reply.replyToId ?? reply.answerTo?.id ?? reply.replyTo?.id ?? receiptTaskID
        Self.applyHerdrReplyCorrelation(
            to: targetRow,
            replyToId: replyToId,
            replyToExcerpt: reply.replyToExcerpt,
            serverID: serverID,
            in: conversation.messages
        )
        if reply.atMs != nil {
            Self.recordHerdrReplyTimestamp(ended, on: targetRow, replyToId: replyToId, serverID: serverID, in: conversation.messages)
        }
        for part in earlier + [answer] {
            for key in [TurnKey.why, TurnKey.agent, TurnKey.ambiguous, TurnKey.reconnecting, "status"] { part.metadata[key] = nil }
            if var activity = part.activity, activity.endedAt == nil {
                activity.finish(at: max(activity.steps.last?.startedAt ?? part.createdAt, ended))
                part.activity = activity
            }
        }
        let shown = Set(earlier.flatMap { $0.publishedResults?.items.map(\.id) ?? [] })
        let remaining = results.filter { !shown.contains($0.id) }
        if !remaining.isEmpty { answer.publishedResults = HerdrReplyResults(serverID: serverID, items: remaining) }
        reconcileUncertainSteers(in: conversation)
        if let group { groupReplyArrived(answer, state: .finished, from: bot, in: group) }
        else {
            bot.recoverGoalResult(in: answer)
            directReplyArrived(answer, from: bot)
            continueRecoveredGoal(in: bot)
        }
    }

}


extension ChatMessage {
    var sharedWorkspaceQuestionIDs: [UUID] {
        metadata["sharedWorkspaceQuestionIDs"]?.split(separator: ",").compactMap {
            UUID(uuidString: String($0))
        } ?? []
    }

    @MainActor fileprivate func linkSharedWorkspaceReply(to tasks: [Int], serverID: String, in messages: [ChatMessage]) {
        let taskKeys = Set(tasks.map { AppStore.herdrTaskIDValue(serverID: serverID, taskID: $0) })
        let questions = messages.filter {
            $0.role == .user && $0.metadata[AppStore.herdrTaskIDKey].map(taskKeys.contains) == true
        }
        for question in questions {
            question.retireWorkspaceStatus()
            question.markReceiptRead()
        }
        metadata["sharedWorkspaceQuestionIDs"] = questions.map { $0.id.uuidString }.joined(separator: ",")
    }
}
