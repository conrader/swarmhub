import Foundation

extension AppStore {
    private static let journalReconcileThrottleSeconds: TimeInterval = 10
    private static let journalReconcileLimit = 60

    /// Schedules a non-blocking authoritative journal reconciliation for `bot`.
    /// Synchronous cost on the MainActor is O(1) and returns immediately when launch work / persistence
    /// are disabled (such as `BotSwitchBenchmarkTests`), ensuring zero warm-switch latency impact.
    /// Returns `true` only when a reconciliation task is actually scheduled.
    @discardableResult
    func scheduleJournalReconcile(for bot: Bot, force: Bool = false) -> Bool {
        guard launchWorkEnabled, persistenceEnabled,
              bot.backend == .herdr, !bot.isDemo, !bot.isReadOnlyArchive, bot.sampleProfile == nil else {
            return false
        }
        guard isIdle(bot) else { return false }
        if !force, let last = journalReconciledAt[bot.id],
           now().timeIntervalSince(last) < Self.journalReconcileThrottleSeconds {
            return false
        }
        guard journalReconcileTasks[bot.id] == nil else { return false }
        let botID = bot.id
        journalReconcileTasks[botID] = Task { [weak self, weak bot] in
            defer { self?.journalReconcileTasks.removeValue(forKey: botID) }
            guard let self, let bot else { return }
            await self.reconcileBotJournal(for: bot, force: force)
        }
        return true
    }

    /// Fetches the bot's recent authoritative `journal` tail from its Herdr server and idempotently
    /// backfills any missing user prompts, bot replies, and saved artifacts without creating duplicates.
    @discardableResult
    func reconcileBotJournal(for bot: Bot, force: Bool = false) async -> Bool {
        guard bot.backend == .herdr, !bot.isDemo, !bot.isReadOnlyArchive, bot.sampleProfile == nil else {
            return false
        }
        guard isIdle(bot) else { return false }
        if !force, let last = journalReconciledAt[bot.id],
           now().timeIntervalSince(last) < Self.journalReconcileThrottleSeconds {
            return false
        }
        let server = herdrServer(for: bot)
        guard let client = try? herdrClient(for: server) else { return false }
        guard let fetched = await fetchAuthoritativeBotJournal(for: bot, client: client, server: server) else {
            return false
        }
        guard !Task.isCancelled,
              storeRestoreOffer == nil,
              bots.contains(where: { $0 === bot }),
              herdrServer(for: bot) == server,
              isIdle(bot) else {
            return false
        }
        journalReconciledAt[bot.id] = now()
        guard let session = fetched.session, !fetched.items.isEmpty else { return false }
        let reachesStart = fetched.before == nil && fetched.more != true
        let changed = mergeJournalTail(fetched.items, session: session, reachesStart: reachesStart, into: bot, server: server)
        if changed {
            bot.objectWillChange.send()
            objectWillChange.send()
            await saveNowAsync()
        }
        return changed
    }

    /// Fetches `GET /api/bots/{id}/journal` on servers that support it, or falls back cleanly on 404
    /// to the bot's authoritative `latest_session` from `GET /api/bots` + `GET /api/history/{core}/{address}/{created_ms}`.
    private func fetchAuthoritativeBotJournal(
        for bot: Bot,
        client: HerdrClient,
        server: HerdrServer
    ) async -> HerdrClient.BotJournalPage? {
        if !botJournalEndpointUnsupported.contains(server.id) {
            do {
                let page = try await client.botJournal(botID: bot.id, limit: Self.journalReconcileLimit)
                if let session = page.session {
                    botLatestSessions[bot.id] = session
                }
                return page
            } catch HerdrClient.Failure.http(404, let reason) where reason == "The Herdr workspace answered HTTP 404." {
                // Unrouted 404 (empty/non-JSON body from an older workspace without `/api/bots/{id}/journal`).
                botJournalEndpointUnsupported.insert(server.id)
            } catch HerdrClient.Failure.http(404, _) {
                // Known-route 404 (e.g. server `unknown()` JSON error for this specific bot):
                // never disable `/api/bots/{id}/journal` for other bots on the same server.
                return nil
            } catch {
                return nil
            }
        }
        var session = botLatestSessions[bot.id]
        if session == nil, let directory: HerdrClient.TeamDirectoryRead = try? await client.get("/api/bots") {
            cacheLatestSessions(directory.latestSessions)
            session = botLatestSessions[bot.id]
        }
        guard let session else { return nil }
        guard let page = try? await client.historyPage(
            core: session.core,
            address: session.address,
            createdMs: session.createdMs,
            limit: Self.journalReconcileLimit,
            markup: false
        ) else {
            return nil
        }
        return HerdrClient.BotJournalPage(session: session, items: page.items, before: page.before, more: page.more)
    }

    /// Idempotently merges an authoritative chronological slice of `journal` items into `bot.messages`.
    @discardableResult
    func mergeJournalTail(
        _ items: [HerdrClient.Item],
        session: HerdrClient.BotJournalSession,
        reachesStart: Bool,
        into bot: Bot,
        server: HerdrServer
    ) -> Bool {
        let ordered = items.sorted { $0.id < $1.id }
        let emailSession = HerdrEmailDraft.Session(core: session.core, address: session.address, createdMs: session.createdMs)
        var rowIndex = TeamHistoryRows()
        var pendingResults: [HerdrPublishedResult] = []
        var taskAtMs: [Int: Int64] = [:]
        var sawBoundary = reachesStart
        var changed = false

        for item in ordered {
            if let published = HerdrPublishedResult.from(item, session: emailSession) {
                if sawBoundary {
                    pendingResults.append(published)
                }
                continue
            }

            if item.kind == "task" {
                pendingResults = []
                sawBoundary = true
                if let atMs = item.atMs {
                    taskAtMs[item.id] = atMs
                }
                guard !item.wasNotSent,
                      item.replyTo == nil,
                      item.detail != "fast_desk_direct",
                      item.detail != "fast_desk_action",
                      item.isUserMessage != false else {
                    continue
                }
                let taskKey = Self.herdrTaskIDValue(serverID: server.id, taskID: item.id)
                let cleaned = Self.cleanJournalTaskText(item.text, isUserMessage: item.isUserMessage)
                let fileNames = (item.files ?? []).map(\.name).filter { !$0.isEmpty }
                if let existing = rowIndex.existingPerson(in: bot, entry: nil, journal: taskKey, clientMessageId: item.clientMessageId)
                    ?? matchingUnstampedJournalUser(for: item, cleanedText: cleaned, fileNames: fileNames, in: bot) {
                    if existing.role == .user, existing.metadata[Self.herdrTaskIDKey] == nil {
                        existing.metadata[Self.herdrTaskIDKey] = taskKey
                        rowIndex.updated(existing, in: bot)
                        changed = true
                    }
                    continue
                }
                let content: String
                if let cleaned, !cleaned.isEmpty {
                    content = cleaned
                } else if !fileNames.isEmpty {
                    content = fileNames.count == 1 ? "Attached file: \(fileNames[0])" : "Attached files: \(fileNames.joined(separator: ", "))"
                } else {
                    continue
                }
                var metadata: [String: String] = [Self.herdrTaskIDKey: taskKey]
                if !fileNames.isEmpty {
                    metadata["herdrFiles"] = fileNames.joined(separator: "\n")
                }
                let createdAt = item.atMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } ?? now()
                let row = ChatMessage(role: .user, content: content, createdAt: createdAt, metadata: metadata)
                let revisionBefore = bot.historyRevision
                TranscriptHistory.insert(
                    row,
                    into: &bot.messages,
                    server: server.id,
                    entry: 0,
                    followup: true,
                    journal: item.id,
                    receivedAt: now()
                )
                rowIndex.inserted(row, in: bot, revisionBefore: revisionBefore)
                changed = true
                continue
            }

            if item.kind == "reply" {
                let artifacts = sawBoundary ? pendingResults : []
                pendingResults = []
                sawBoundary = true
                guard item.answerTo == nil,
                      item.detail != "fast_desk",
                      item.detail != "quota_choice",
                      item.detail != "whatsapp_draft",
                      item.detail != "telegram_draft",
                      item.detail != "line_draft",
                      item.detail != "wechat_draft",
                      item.detail != "messenger_draft",
                      item.detail != "github_draft" else {
                    continue
                }
                let trimmed = item.text.trimmingCharacters(in: .whitespacesAndNewlines)
                let isSilent = trimmed == "[SILENT]"
                if (trimmed.isEmpty || isSilent) && artifacts.isEmpty {
                    continue
                }
                let visibleContent = isSilent ? "" : item.text
                let visibleTrimmed = isSilent ? "" : trimmed
                let journalKey = "\(server.id):\(item.id)"
                let replyDate = item.atMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } ?? now()
                let replyToId = item.replyToId ?? item.replyToIds?.first
                let replyToTaskIDs = item.replyToIds ?? (replyToId.map { [$0] } ?? [])

                if let existing = rowIndex.existing(in: bot, entry: nil, journal: journalKey) {
                    // The bots' feed and a live turn can bring the row before its kind is known.
                    if item.isClaudeError, existing.markClaudeError() { changed = true }
                    if !artifacts.isEmpty, Self.mergePublishedResults(artifacts, serverID: server.id, onto: existing) {
                        changed = true
                    }
                    if existing.metadata[Submission.journalCore] == nil, !session.core.isEmpty {
                        existing.metadata[Submission.journalCore] = session.core
                        changed = true
                    }
                    if Self.applyHerdrReplyCorrelation(
                        to: existing,
                        replyToId: replyToId,
                        replyToExcerpt: item.replyToExcerpt,
                        serverID: server.id,
                        in: bot.messages
                    ) {
                        changed = true
                    }
                    if item.atMs != nil {
                        Self.recordHerdrReplyTimestamp(replyDate, on: existing, replyToId: replyToId, serverID: server.id, in: bot.messages)
                    }
                    if Self.repositionReplyAfterCoveredSteers(
                        existing,
                        replyID: item.id,
                        serverID: server.id,
                        replyToTaskIDs: replyToTaskIDs,
                        replyDate: replyDate,
                        replyAtMs: item.atMs,
                        taskAtMs: taskAtMs,
                        in: &bot.messages
                    ) {
                        rowIndex.updated(existing, in: bot)
                        changed = true
                    }
                    continue
                }

                if let placeholder = Self.matchingEmptyReceiptPlaceholder(
                    forTaskIDs: item.replyToIds ?? (replyToId.map { [$0] } ?? []),
                    serverID: server.id,
                    in: bot.messages
                ) {
                    restoreSavedAnswer(
                        item,
                        results: artifacts,
                        for: placeholder,
                        in: bot,
                        group: nil,
                        serverID: server.id,
                        journalCore: session.core
                    )
                    if isSilent,
                       let restored = bot.messages.first(where: { $0.metadata["herdrJournal"] == journalKey }),
                       restored.content.trimmingCharacters(in: .whitespacesAndNewlines) == "[SILENT]" {
                        restored.content = ""
                    }
                    rowIndex.updated(placeholder, in: bot)
                    changed = true
                    continue
                }

                if let unstamped = matchingUnstampedLocalReply(
                    trimmedText: visibleTrimmed,
                    at: replyDate,
                    replyToId: replyToId,
                    serverID: server.id,
                    in: bot.messages
                ) {
                    unstamped.metadata["herdrJournal"] = journalKey
                    if item.isClaudeError { unstamped.markClaudeError() }
                    if !session.core.isEmpty { unstamped.metadata[Submission.journalCore] = session.core }
                    if !artifacts.isEmpty {
                        _ = Self.mergePublishedResults(artifacts, serverID: server.id, onto: unstamped)
                    }
                    _ = Self.applyHerdrReplyCorrelation(
                        to: unstamped,
                        replyToId: replyToId,
                        replyToExcerpt: item.replyToExcerpt,
                        serverID: server.id,
                        in: bot.messages
                    )
                    _ = Self.repositionReplyAfterCoveredSteers(
                        unstamped,
                        replyID: item.id,
                        serverID: server.id,
                        replyToTaskIDs: replyToTaskIDs,
                        replyDate: replyDate,
                        replyAtMs: item.atMs,
                        taskAtMs: taskAtMs,
                        in: &bot.messages
                    )
                    rowIndex.updated(unstamped, in: bot)
                    changed = true
                    continue
                }

                var metadata = ["herdrJournal": journalKey]
                if item.isClaudeError { metadata[TurnKey.claudeError] = "1" }
                if !session.core.isEmpty { metadata[Submission.journalCore] = session.core }
                let row = ChatMessage(
                    role: .assistant,
                    content: visibleContent,
                    createdAt: replyDate,
                    metadata: metadata,
                    turnState: .finished
                )
                if let model = item.codexModel {
                    row.runSummary = RunSummary(
                        model: model,
                        modelSource: item.codexRerouted == true ? .rerouted : .configured,
                        seconds: nil,
                        tools: 0
                    )
                }
                if !artifacts.isEmpty {
                    _ = Self.mergePublishedResults(artifacts, serverID: server.id, onto: row)
                }
                _ = Self.applyHerdrReplyCorrelation(
                    to: row,
                    replyToId: replyToId,
                    replyToExcerpt: item.replyToExcerpt,
                    serverID: server.id,
                    in: bot.messages
                )
                if item.atMs != nil {
                    Self.recordHerdrReplyTimestamp(replyDate, on: row, replyToId: replyToId, serverID: server.id, in: bot.messages)
                }
                let revisionBefore = bot.historyRevision
                TranscriptHistory.insert(
                    row,
                    into: &bot.messages,
                    server: server.id,
                    entry: 0,
                    followup: true,
                    journal: item.id,
                    receivedAt: now()
                )
                Self.retireCoveredSteersPreceding(
                    row,
                    replyID: item.id,
                    serverID: server.id,
                    replyToTaskIDs: replyToTaskIDs,
                    replyAtMs: item.atMs,
                    taskAtMs: taskAtMs,
                    in: bot.messages
                )
                rowIndex.inserted(row, in: bot, revisionBefore: revisionBefore)
                bot.recoverGoalResult(in: row)
                _ = reconcileUncertainSteers(in: bot)
                changed = true
            }
        }
        if Self.keepPlans(from: ordered, in: bot.messages, serverID: server.id) { changed = true }
        return changed
    }

    /// Merges `incoming` published results into `row.publishedResults` without duplicating existing entries.
    @discardableResult
    static func mergePublishedResults(
        _ incoming: [HerdrPublishedResult],
        serverID: String,
        onto row: ChatMessage
    ) -> Bool {
        guard !incoming.isEmpty else { return false }
        guard row.publishedResults == nil || row.publishedResults?.serverID == serverID else { return false }
        var results = row.publishedResults ?? HerdrReplyResults(serverID: serverID, items: [])
        var added = false
        for item in incoming {
            if item.kind == .page, let pageID = item.pageID {
                if results.items.contains(where: { $0.kind == .page && $0.pageID == pageID && $0.revision == item.revision && ($0.excerpt != nil || item.excerpt == nil) }) {
                    continue
                }
                results.items.removeAll { $0.kind == .page && $0.pageID == pageID && $0.revision == item.revision }
                results.items.append(item)
                added = true
            } else if !results.items.contains(where: { $0.id == item.id && $0.kind == item.kind }) {
                results.items.append(item)
                added = true
            }
        }
        if added {
            row.publishedResults = results
        }
        return added
    }

    static func matchingEmptyReceiptPlaceholder(
        forTaskID taskID: Int,
        serverID: String,
        in messages: [ChatMessage]
    ) -> ChatMessage? {
        matchingEmptyReceiptPlaceholder(forTaskIDs: [taskID], serverID: serverID, in: messages)
    }

    static func matchingEmptyReceiptPlaceholder(
        forTaskIDs taskIDs: [Int],
        serverID: String,
        in messages: [ChatMessage]
    ) -> ChatMessage? {
        guard !taskIDs.isEmpty else { return nil }
        let wanted = Set(taskIDs)
        return messages.last { row in
            row.role == .assistant
                && !row.isStreaming
                && row.attachments.isEmpty
                && row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                && row.deliveryReceipt?.server == serverID
                && row.deliveryReceipt?.taskID.map(wanted.contains) == true
        }
    }

    private func matchingUnstampedJournalUser(
        for item: HerdrClient.Item,
        cleanedText: String?,
        fileNames: [String],
        in bot: Bot
    ) -> ChatMessage? {
        guard item.clientMessageId?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true else {
            return nil
        }
        let itemDate = item.atMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } ?? now()
        let trimmed = cleanedText?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let candidates = bot.messages.filter { row in
            guard row.role == .user,
                  row.metadata[Self.herdrTaskIDKey] == nil,
                  row.metadata["herdrJournal"] == nil,
                  abs(itemDate.timeIntervalSince(row.createdAt)) < 300 else {
                return false
            }
            if !trimmed.isEmpty {
                return row.content.trimmingCharacters(in: .whitespacesAndNewlines) == trimmed
                    || row.modelText.trimmingCharacters(in: .whitespacesAndNewlines) == trimmed
            }
            return !row.attachments.isEmpty && !fileNames.isEmpty
        }
        return candidates.min { abs(itemDate.timeIntervalSince($0.createdAt)) < abs(itemDate.timeIntervalSince($1.createdAt)) }
    }

    private func matchingUnstampedLocalReply(
        trimmedText: String,
        at replyDate: Date,
        replyToId: Int?,
        serverID: String,
        in messages: [ChatMessage]
    ) -> ChatMessage? {
        guard !trimmedText.isEmpty, let replyToId else { return nil }
        let taskKey = Self.herdrTaskIDValue(serverID: serverID, taskID: replyToId)
        guard let triggerUser = messages.first(where: { $0.role == .user && $0.metadata[Self.herdrTaskIDKey] == taskKey }) else {
            return nil
        }
        let triggerID = triggerUser.id.uuidString
        return messages.first { row in
            row.role == .assistant
                && row.metadata["herdrJournal"] == nil
                && row.metadata["herdrTeamEntry"] == nil
                && row.metadata[TurnKey.forUser] == triggerID
                && abs(replyDate.timeIntervalSince(row.createdAt)) < 120
                && row.content.trimmingCharacters(in: .whitespacesAndNewlines) == trimmedText
        }
    }

    /// Strips launch/workspace envelopes from a raw journal `task` text so user prompts backfilled from
    /// `journal` match clean user text, and returns `nil` for internal/background workspace tasks.
    /// When `isUserMessage == true`, bracketed user-authored prefixes (e.g. `[Goal ...]`, `[Mission ...]`,
    /// `[Check-in ...]`) are preserved rather than heuristically dropped as internal prompts.
    static func cleanJournalTaskText(_ raw: String, isUserMessage: Bool? = nil) -> String? {
        var text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if text.isEmpty { return nil }
        if text.hasPrefix("[SwarmHub message #"), let range = text.range(of: "]\n") {
            text = String(text[range.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        }
        for separator in ["\n\nCurrent user message:\n", "\n\nMy first message:\n"] {
            if let range = text.range(of: separator) {
                text = String(text[range.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
        let noteLead = "SwarmHub notes for this bot"
        if text.hasPrefix(noteLead) {
            let parts = text.components(separatedBy: "\n\n")
            if let idx = parts.dropFirst().firstIndex(where: { !$0.hasPrefix("-") && !$0.hasPrefix(" ") }) {
                text = parts[idx...].joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
            } else {
                return nil
            }
        }
        if let range = text.range(of: "\n\n" + noteLead) {
            text = String(text[..<range.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let attachHeader = "Attached files (name and terminal path):\n"
        if text.hasPrefix(attachHeader) {
            text = ""
        } else if let range = text.range(of: "\n\n" + attachHeader, options: .backwards) {
            text = String(text[..<range.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
        } else if let range = text.range(of: "\n" + attachHeader, options: .backwards) {
            text = String(text[..<range.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if text.isEmpty { return nil }
        guard isUserMessage != true else { return text }
        let internalPrefixes = [
            "[SwarmHub] ",
            "[SwarmHub:",
            "[From SwarmHub]",
            "[Message from the bot",
            "[Answer from the bot",
            "[Report from the bot",
            "[Check-in",
            "[Planned check-in",
            "[Goal ",
            "[Mission ",
            "Standing instructions for this whole conversation:"
        ]
        if internalPrefixes.contains(where: { text.hasPrefix($0) }) || TodoNudgePrompt.isAutomated(text) {
            return nil
        }
        if let firstLine = text.split(separator: "\n", maxSplits: 1).first,
           firstLine.hasPrefix("["),
           let close = firstLine.firstIndex(of: "]") {
            let header = firstLine[firstLine.index(after: firstLine.startIndex)..<close]
            if header.hasSuffix(", from SwarmHub") || header.hasSuffix("passed on by SwarmHub") {
                return nil
            }
        }
        return text
    }
}
