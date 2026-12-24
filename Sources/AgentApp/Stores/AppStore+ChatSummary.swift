import Foundation

enum ChatSummaryStatus: Equatable {
    case idle, preparing, ready, failed(String)
}

enum ChatSummaryError: LocalizedError, Equatable {
    case botAnswering
    case helperWorking(String?)
    case connectionLost
    case messagesKeptArriving
    case chatMoved
    case noCompletedExchanges
    case alreadyInProgress

    var errorDescription: String? {
        switch self {
        case .botAnswering:
            L10n.tr("The bot is answering now. Try again when it finishes.")
        case .helperWorking(let name):
            if let name, !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                L10n.tr("A helper (%@) is still working. Try again when it finishes.", name)
            } else {
                L10n.tr("A helper is still working. Try again when it finishes.")
            }
        case .connectionLost:
            L10n.tr("The connection to the server was lost. Try again once it reconnects.")
        case .messagesKeptArriving:
            L10n.tr("New messages kept arriving while preparing the summary. Try again when the chat is quiet.")
        case .chatMoved:
            L10n.tr("This chat is no longer on the same server.")
        case .noCompletedExchanges:
            L10n.tr("This chat has no completed exchanges to summarize.")
        case .alreadyInProgress:
            L10n.tr("A chat summary is already in progress.")
        }
    }
}

extension HerdrPollingState.BotBox {
    var chatSummarySessionBlock: String? {
        // Observe both flags even when recovery already blocks the button.
        let (recovering, restarting) = (recoveringVaultSession, restartingSession)
        if recovering { return "Wait for Vault session recovery to finish before summarizing this chat." }
        if restarting { return "Wait for the session restart to finish before summarizing this chat." }
        return nil
    }
}

extension AppStore {
    func chatSummaryURL(_ bot: UUID) -> URL {
        grokHistory.directory.appending(path: "\(bot.uuidString.lowercased()).chat-summary.json")
    }

    /// Reserve the chat in the button action, before the first task hop. A second
    /// click from another surface must leave the original operation in charge.
    @discardableResult
    func startChatSummary(_ bot: Bot) -> Task<Void, Error>? {
        let box = herdrPolling.botBox(for: bot.id)
        guard box.chatSummarySessionBlock == nil, box.chatSummary != .preparing else { return nil }
        box.chatSummary = .preparing
        return Task {
            do {
                try Task.checkCancellation()
                try await prepareChatSummary(bot)
                box.chatSummary = .ready
                if let current = bots.first(where: { $0.id == bot.id }) {
                    await refreshHerdrAgentReading(for: current, requireFresh: true)
                }
            } catch {
                if Task.isCancelled || error is CancellationError {
                    box.chatSummary = .idle
                    throw CancellationError()
                }
                let reason = error is HerdrClient.SummaryTimeout
                    ? L10n.tr("The summary timed out. Try again.") : error.localizedDescription
                box.chatSummary = .failed(reason)
                throw error
            }
        }
    }

    func summarizeAndStartFresh(_ bot: Bot) async throws {
        guard let task = startChatSummary(bot) else {
            let reason = herdrPolling.botBox(for: bot.id).chatSummarySessionBlock
            throw reason.map(BackendError.unavailable) ?? ChatSummaryError.alreadyInProgress
        }
        try await withTaskCancellationHandler {
            try await task.value
        } onCancel: {
            task.cancel()
        }
    }

    private struct CarryMessageFingerprint: Equatable {
        let id: String
        let role: String
        let text: String
    }

    private static func carryFingerprints(_ lines: [ArchivedMessage]) -> [CarryMessageFingerprint] {
        lines.map { CarryMessageFingerprint(id: $0.id, role: $0.role, text: $0.text) }
    }

    private static func isConnectionError(_ error: Error) -> Bool {
        if HerdrClient.canResumeRead(after: error) { return true }
        if error is URLError { return true }
        if case HerdrClient.Failure.http(let code, _) = error, (502...504).contains(code) { return true }
        let ns = error as NSError
        return ns.domain == NSURLErrorDomain || ns.domain == NSPOSIXErrorDomain
    }

    private static func isDefinitelyBusyAgent(_ agent: HerdrClient.Agent) -> Bool {
        if agent.firstMessage?.sent == false || agent.activeHumanTask != nil { return true }
        return ["working", "running", "blocked"].contains(agent.status?.state ?? "")
    }

    private static func isUnusedWarmAgent(_ agent: HerdrClient.Agent) -> Bool {
        agent.warm == true && agent.firstMessage == nil && !isDefinitelyBusyAgent(agent)
    }

    private static func hasPendingOrUnansweredTask(in items: [HerdrClient.Item]) -> Bool {
        let ordered = items.sorted { $0.id < $1.id }
        var lastOpenTaskID: Int?
        for item in ordered {
            if item.kind == "task" {
                if item.state == "pending" { return true }
                if item.state != "not_sent" { lastOpenTaskID = item.id }
            } else if item.kind == "reply", !item.isMemoryProposal, !item.isEmailDraft,
                      !item.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                if let open = lastOpenTaskID, item.id > open { lastOpenTaskID = nil }
            }
        }
        return lastOpenTaskID != nil
    }

    private static func completedRemoteMessages(from items: [HerdrClient.Item], after previousEvent: Int?,
                                                existingFingerprints: [CarryMessageFingerprint],
                                                startingSeq: Int64) -> [ArchivedMessage] {
        let cutoff = previousEvent ?? 0
        let recentTexts = Set(existingFingerprints.suffix(6).map { "\($0.role)|\($0.text)" })
        var extra: [ArchivedMessage] = []
        var nextSeq = startingSeq
        for item in items.sorted(by: { $0.id < $1.id }) where item.id > cutoff {
            guard item.kind == "task" || item.kind == "reply",
                  !item.isMemoryProposal, !item.isEmailDraft else { continue }
            if item.kind == "task", item.state == "not_sent" || item.state == "pending" { continue }
            let text = item.text.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { continue }
            let role = item.kind == "task" ? "user" : "assistant"
            if recentTexts.contains("\(role)|\(text)") { continue }
            nextSeq += 1
            extra.append(ArchivedMessage(id: "remote-\(item.id)", seq: nextSeq, role: role, author: nil,
                                         text: text, timestamp: .now, hidden: false, channel: "chat", to: nil))
        }
        while extra.last?.role == "user" { extra.removeLast() }
        return extra
    }

    private func workingHelperName(for botID: UUID, agent: HerdrClient.Agent, in workspace: HerdrClient.Workspace) -> String? {
        let cachedHelpers = herdrHelpers.first { key, list in
            key.botID == botID && key.groupRuntime == nil && key.archive == nil
                && list.parent == agent.ref && (workspace.core == nil || list.core == workspace.core)
        }?.value
        for child in workspace.agents where child.isLive && child.parent == agent.ref {
            if Self.isDefinitelyBusyAgent(child) || child.isStarting { return child.name }
            if ["idle", "done", "error"].contains(child.status?.state ?? "") { continue }
            if Self.isUnusedWarmAgent(child) { continue }
            if let info = cachedHelpers?.helpers.first(where: { $0.ref == child.ref }) {
                if info.answered == true || info.openTask == false { continue }
                if info.isWorking || info.openTask == true { return info.name }
            }
        }
        if let thread = cachedHelpers?.nativeThreads.first(where: \.isWorking) {
            return thread.taskName ?? thread.name
        }
        return nil
    }

    private func prepareChatSummary(_ initialBot: Bot) async throws {
        let botID = initialBot.id
        let box = herdrPolling.botBox(for: botID)
        func checkSession() throws {
            if let reason = box.chatSummarySessionBlock { throw BackendError.unavailable(reason) }
        }
        func resolveBot() throws -> Bot {
            guard let bot = bots.first(where: { $0.id == botID }),
                  bot.backend == .herdr, !bot.isDemo, !bot.isReadOnlyArchive else {
                throw ChatSummaryError.chatMoved
            }
            return bot
        }
        try checkSession()
        _ = try resolveBot()
        if herdrStreaming.contains(botID) || runningTurns.values.contains(where: { $0.botID == botID }) {
            throw ChatSummaryError.botAnswering
        }

        await herdrWarming[botID]?.value
        try checkSession()
        let resolvedAfterWarm = try resolveBot()
        let initialServer = herdrServer(for: resolvedAfterWarm)
        let backend = try herdrBackend(for: resolvedAfterWarm)
        let retryDelay = min(.milliseconds(400), max(.milliseconds(10), backend.client.pollInterval * 5))

        func requireSameServer() throws -> Bot {
            try checkSession()
            let current = try resolveBot()
            guard herdrServer(for: current).matchesServerIdentity(initialServer) else {
                throw ChatSummaryError.chatMoved
            }
            return current
        }

        func readWorkspaceWithReconnect(attempts: Int = 6) async throws -> (workspace: HerdrClient.Workspace, core: String) {
            var lastError: Error?
            for index in 0..<attempts {
                try Task.checkCancellation()
                do {
                    let workspace = try await backend.client.workspace(useCache: false)
                    if let core = workspace.core, !core.isEmpty { return (workspace, core) }
                    lastError = HerdrClient.Failure.noTemplate
                } catch {
                    if Task.isCancelled || error is CancellationError { throw CancellationError() }
                    guard Self.isConnectionError(error) else { throw error }
                    lastError = error
                }
                if index + 1 < attempts { try await Task.sleep(for: retryDelay) }
            }
            if let lastError, Self.isConnectionError(lastError) { throw ChatSummaryError.connectionLost }
            throw lastError ?? HerdrClient.Failure.noTemplate
        }

        func readHistory(core: String, agent: HerdrClient.Agent) async throws -> [HerdrClient.Item]? {
            var lastError: Error?
            for index in 0..<4 {
                try Task.checkCancellation()
                do {
                    return try await backend.client.history(core: core, address: agent.address, createdMs: agent.createdMs)
                } catch HerdrClient.Failure.http(404, _) {
                    return nil
                } catch {
                    if Task.isCancelled || error is CancellationError { throw CancellationError() }
                    guard Self.isConnectionError(error) else { throw error }
                    lastError = error
                }
                if index + 1 < 4 { try await Task.sleep(for: retryDelay) }
            }
            if let lastError, Self.isConnectionError(lastError) { throw ChatSummaryError.connectionLost }
            throw lastError ?? ChatSummaryError.connectionLost
        }

        func hasPendingApproval(for agentName: String) async throws -> Bool {
            do {
                return try await backend.client.pendingApprovals().contains { $0.agent == agentName }
            } catch HerdrClient.Failure.http(404, _) {
                return false
            } catch {
                if Task.isCancelled || error is CancellationError { throw CancellationError() }
                if Self.isConnectionError(error) { throw ChatSummaryError.connectionLost }
                // Unknown is not "none": never end a session which may be waiting for an approval.
                throw error
            }
        }

        struct SettledState {
            let bot: Bot
            let workspace: HerdrClient.Workspace
            let core: String
            let agent: HerdrClient.Agent?
            let history: [HerdrClient.Item]?
        }

        /// Reads live workspace state and waits briefly after a restart/reconnect for an agent with
        /// missing or unknown state to settle. Never treats an active/working agent or helper as idle.
        func readSettledIdleState() async throws -> SettledState {
            for attempt in 0..<4 {
                let bot = try requireSameServer()
                let (workspace, core) = try await readWorkspaceWithReconnect()
                let botAfterRead = try requireSameServer()
                if herdrStreaming.contains(botID) || runningTurns.values.contains(where: { $0.botID == botID })
                    || hasActiveQueuedReceipt(in: botAfterRead, workspace: workspace) {
                    throw ChatSummaryError.botAnswering
                }
                guard let agent = backend.client.liveAgent(named: backend.agentName, in: workspace) else {
                    return SettledState(bot: botAfterRead, workspace: workspace, core: core, agent: nil, history: nil)
                }
                if let helperName = workingHelperName(for: botID, agent: agent, in: workspace) {
                    throw ChatSummaryError.helperWorking(helperName)
                }
                if Self.isDefinitelyBusyAgent(agent) {
                    throw ChatSummaryError.botAnswering
                }
                if agent.isIdleForRollover {
                    let items = try await readHistory(core: core, agent: agent)
                    if let items, Self.hasPendingOrUnansweredTask(in: items) {
                        throw ChatSummaryError.botAnswering
                    }
                    return SettledState(bot: botAfterRead, workspace: workspace, core: core, agent: items == nil ? nil : agent, history: items)
                }
                // Starting or post-restart no/unknown status: wait briefly to see if state settles.
                if attempt < 3 {
                    try await Task.sleep(for: retryDelay)
                    continue
                }
                if agent.isStarting {
                    throw ChatSummaryError.botAnswering
                }
                // Still no/unknown status after settling: confirm via history + approvals that it is quiet.
                let items = try await readHistory(core: core, agent: agent)
                guard let items else {
                    return SettledState(bot: botAfterRead, workspace: workspace, core: core, agent: nil, history: nil)
                }
                if Self.hasPendingOrUnansweredTask(in: items) {
                    throw ChatSummaryError.botAnswering
                }
                if try await hasPendingApproval(for: agent.name) {
                    throw ChatSummaryError.botAnswering
                }
                return SettledState(bot: botAfterRead, workspace: workspace, core: core, agent: agent, history: items)
            }
            throw ChatSummaryError.botAnswering
        }

        var extraRemoteLines: [ArchivedMessage] = []
        // Newest event the first summary covered, when a rebuild must add what came after it.
        var rebuildAfterEvent: Int?

        for attempt in 0...1 {
            let before = try await readSettledIdleState()
            let previousEvent = before.history?.map(\.id).max()
            let lines = herdrCarryLines(of: before.bot)
            guard let last = lines.last else { throw ChatSummaryError.noCompletedExchanges }
            let fingerprints = Self.carryFingerprints(lines)
            if attempt > 0, let items = before.history {
                // Read again: this covers everything up to `previousEvent` of this pass, so a message
                // which arrived just before the first pass ended is not lost from the summary.
                extraRemoteLines = Self.completedRemoteMessages(
                    from: items, after: rebuildAfterEvent, existingFingerprints: fingerprints, startingSeq: last.seq
                )
            }
            let transcriptLines = lines + extraRemoteLines
            let botName = before.bot.name
            let parts = await Task.detached(priority: .userInitiated) {
                GrokHandoff.parts(of: GrokHandoff.Transcript(transcriptLines).spoken, botName: botName)
            }.value
            try Task.checkCancellation()
            _ = try requireSameServer()
            guard let parts else { throw HerdrClient.Failure.silent }

            // The summary agent has its own identity and can run alongside the person's chat.
            let written: String
            do {
                written = try await backend.client.summarise(
                    parts.files,
                    name: HerdrClient.compactorName(for: UUID()),
                    template: backend.template,
                    model: backend.model,
                    limit: grokHandoffs.askedLimit
                )
            } catch {
                if Task.isCancelled || error is CancellationError { throw CancellationError() }
                if error is HerdrClient.SummaryTimeout { throw error }
                if Self.isConnectionError(error) { throw ChatSummaryError.connectionLost }
                throw error
            }
            let cache = GrokHandoffCache(
                summary: written,
                from: parts.from,
                through: last.seq,
                messages: parts.messages,
                template: backend.template ?? "",
                model: backend.model ?? "",
                madeAt: now()
            )
            guard !cache.summary.isEmpty else { throw HerdrClient.Failure.silent }

            let after = try await readSettledIdleState()
            let currentLines = herdrCarryLines(of: after.bot)
            let localMessagesChanged = Self.carryFingerprints(currentLines) != fingerprints

            var serverMessagesChanged = false
            var newRemoteLines: [ArchivedMessage] = []
            var targetToEnd: HerdrClient.Agent? = nil

            if let current = after.agent {
                let sameSession = (before.agent != nil && after.core == before.core && current.ref == before.agent?.ref)
                if sameSession {
                    targetToEnd = current
                    let afterEvent = after.history?.map(\.id).max()
                    if afterEvent != previousEvent {
                        serverMessagesChanged = true
                        if let items = after.history {
                            newRemoteLines = Self.completedRemoteMessages(
                                from: items,
                                after: previousEvent,
                                existingFingerprints: Self.carryFingerprints(currentLines),
                                startingSeq: currentLines.last?.seq ?? 0
                            )
                        }
                    }
                } else if Self.isUnusedWarmAgent(current) {
                    // Server restarted or background warm-start created a fresh unused warm agent:
                    // no conversation happened in it, and keeping `old = nil` delivers the summary to it.
                    targetToEnd = nil
                } else {
                    // A different non-warm session is now live (new activity on a restarted/relaunched session).
                    serverMessagesChanged = true
                    if let items = after.history {
                        newRemoteLines = Self.completedRemoteMessages(
                            from: items,
                            after: nil,
                            existingFingerprints: Self.carryFingerprints(currentLines),
                            startingSeq: currentLines.last?.seq ?? 0
                        )
                    }
                }
            } else {
                // No live agent now (either there was none before, or a server restart already ended it).
                targetToEnd = nil
            }

            if localMessagesChanged || serverMessagesChanged {
                if attempt == 0 {
                    extraRemoteLines = newRemoteLines
                    rebuildAfterEvent = targetToEnd == nil ? nil : previousEvent
                    continue
                }
                throw ChatSummaryError.messagesKeptArriving
            }

            try Task.checkCancellation()
            // Save before ending the exact launch. A lost end receipt cannot lose the handoff,
            // and a session which is still alive skips its own summary.
            try cache.save(to: chatSummaryURL(botID), directory: grokHistory.directory)
            let old = targetToEnd.map { HerdrAgentLaunch(server: initialServer.id, core: after.core, address: $0.address, createdMs: $0.createdMs) }
            setHerdrCarryOver(HerdrCarryOver(old: old, at: now(), summaryEndsAt: last.id), for: after.bot)

            if let target = targetToEnd {
                let ended = try await endSessionAfterSaving(
                    target,
                    core: after.core,
                    workspace: after.workspace,
                    previousEvent: previousEvent,
                    client: backend.client,
                    canRetryOnNewMessages: attempt == 0,
                    readSettled: {
                        let s = try await readSettledIdleState()
                        return (s.bot, s.workspace, s.core, s.agent, s.history)
                    },
                    hasPendingApproval: hasPendingApproval
                )
                if !ended {
                    // A message arrived right before ending; the summary will be rebuilt once.
                    rebuildAfterEvent = previousEvent
                    continue
                }
            }
            herdrReadiness[botID] = nil
            if launchWorkEnabled { _ = warmHerdrAgent(for: after.bot) }
            return
        }
        throw ChatSummaryError.messagesKeptArriving
    }

    /// Ends `target` after the summary is already saved. Returns `true` if ended (or already gone),
    /// `false` if new messages arrived and the caller may rebuild once, or throws a plain-word error.
    private func endSessionAfterSaving(
        _ target: HerdrClient.Agent,
        core: String,
        workspace: HerdrClient.Workspace,
        previousEvent: Int?,
        client: HerdrClient,
        canRetryOnNewMessages: Bool,
        readSettled: () async throws -> (bot: Bot, workspace: HerdrClient.Workspace, core: String, agent: HerdrClient.Agent?, history: [HerdrClient.Item]?),
        hasPendingApproval: (String) async throws -> Bool
    ) async throws -> Bool {
        // Helpers have already been checked for active work; allow ending past idle/done/error helpers.
        let knownIdle = target.isIdleForRollover
        do {
            if knownIdle || workspace.endIfIdle == true {
                try await client.endIfIdle(target, core: core, workspace: workspace, allowBusyHelpers: true)
                return true
            }
        } catch HerdrClient.Failure.http(404, _) {
            return true
        } catch {
            if Task.isCancelled || error is CancellationError { throw CancellationError() }
            if Self.isConnectionError(error) { throw ChatSummaryError.connectionLost }
            // Re-read live state to classify why the server refused, and only fall back to exact-ref
            // end when the agent is in the post-restart no/unknown-state quiet case.
            let recheck = try await readSettled()
            guard let live = recheck.agent, recheck.core == core, live.ref == target.ref else {
                return true // Session already ended or server restarted with no active replacement.
            }
            if recheck.history?.map(\.id).max() != previousEvent {
                if canRetryOnNewMessages { return false }
                throw ChatSummaryError.messagesKeptArriving
            }
            if live.isIdleForRollover {
                // Server refused an explicitly idle session (e.g. concurrent approval or active structured turn).
                throw ChatSummaryError.botAnswering
            }
            if try await hasPendingApproval(live.name) {
                throw ChatSummaryError.botAnswering
            }
            do {
                try await client.end(live)
                return true
            } catch HerdrClient.Failure.http(404, _) {
                return true
            } catch {
                if Task.isCancelled || error is CancellationError { throw CancellationError() }
                if Self.isConnectionError(error) { throw ChatSummaryError.connectionLost }
                throw error
            }
        }
        // Legacy bridge (`endIfIdle != true`) with confirmed-quiet no/unknown status after restart.
        if try await hasPendingApproval(target.name) {
            throw ChatSummaryError.botAnswering
        }
        do {
            try await client.end(target)
            return true
        } catch HerdrClient.Failure.http(404, _) {
            return true
        } catch {
            if Task.isCancelled || error is CancellationError { throw CancellationError() }
            if Self.isConnectionError(error) { throw ChatSummaryError.connectionLost }
            throw error
        }
    }
}
