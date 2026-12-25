import Foundation
import Testing
@testable import AgentApp

private final class ManagedAtomicCounter: @unchecked Sendable {
    private var count = 0
    func increment() -> Int {
        count += 1
        return count
    }
}

@Test @MainActor func explicitChatSummaryIsSavedBeforeEndingAndDeliveredOnlyToTheNewSession() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.answers = { task in task.contains("preparing a handover") ? "Release on Friday." : "ok" }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    bot.messages = [ChatMessage(role: .user, content: "Use the Friday release slot."),
                    ChatMessage(role: .assistant, content: "Recorded the date.")]
    let ids = bot.messages.map(\.id)
    try await store.summarizeAndStartFresh(bot)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(bot.messages.map(\.id) == ids && !bridge.liveNames.contains(name))
    let cache = try #require(GrokHandoffCache.load(store.chatSummaryURL(bot.id)))
    #expect(cache.summary == "Release on Friday." && cache.messages == 2)
    #expect(bridge.sent.first?.files.values.first?.contains("Recorded the date.") == true)
    #expect(store.send(text: "What day?"))
    try await waitUntil { store.runningTurns.isEmpty && store.herdrCarryOver(for: bot) == nil }
    let fresh = try #require(bridge.sent.last(where: { $0.agent == name && $0.route == "launch-with-files" }))
    #expect(fresh.text.contains(cache.summary) && fresh.text.hasSuffix("What day?"))
    #expect(fresh.files["conversation-full.md"]?.contains("Use the Friday release slot.") == true)
    #expect(fresh.files["conversation-so-far.md"]?.contains("Use the Friday release slot.") == false)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .idle)
    #expect(!FileManager.default.fileExists(atPath: store.chatSummaryURL(bot.id).path))
}

@Test @MainActor func cancellingChatSummaryCallerKeepsOriginalSession() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .assistant, content: "Friday is confirmed.")]
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    pending.cancel()
    bridge.release("Release on Friday.")
    await #expect(throws: CancellationError.self) { try await pending.value }
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .idle)
    #expect(bridge.liveNames == [name])
    #expect(!bridge.sent.contains { $0.agent == name && $0.route == "end" })
    #expect(store.herdrCarryOver(for: bot) == nil)
    #expect(!FileManager.default.fileExists(atPath: store.chatSummaryURL(bot.id).path))
}

@Test @MainActor func newMessageWhileSummarizingRetriesOnceAndIncludesIt() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let lock = NSLock()
    let compactorCalls = ManagedAtomicCounter()
    bridge.holds = { task in
        guard task.contains("preparing a handover") else { return false }
        return lock.withLock { compactorCalls.increment() == 1 }
    }
    bridge.answers = { task in
        if task.contains("preparing a handover") { return "Updated summary with new question." }
        return "ok"
    }
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .user, content: "Status?"), ChatMessage(role: .assistant, content: "Working.")]
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .preparing)
    #expect(store.send(text: "A new question"))
    try await waitUntil { store.runningTurns.isEmpty && bot.messages.contains { $0.content == "ok" } }
    bridge.release("Summary of the previous exchange.")
    try await pending.value
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    let handoffs = bridge.sent.filter { $0.agent.hasPrefix("handoff-") && $0.route == "launch-with-files" }
    #expect(handoffs.count == 2)
    #expect(handoffs.last?.files.values.joined().contains("A new question") == true)
    let cache = try #require(GrokHandoffCache.load(store.chatSummaryURL(bot.id)))
    #expect(cache.summary == "Updated summary with new question.")
    #expect(!bridge.liveNames.contains(name))
}

@Test @MainActor func remoteTurnDuringSummaryRetriesOnceAndSecondTurnKeepsOriginalSession() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .assistant, content: "The first build passed.")]
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.filter { $0.agent.hasPrefix("handoff-") && $0.route == "launch-with-files" }.count == 1 }
    _ = try await bridge.client().deliver("Work from another client", name: name, template: nil, model: nil)
    bridge.release("First build passed.")
    // Second summary pass starts automatically and includes the remote turn.
    try await waitUntil { bridge.sent.filter { $0.agent.hasPrefix("handoff-") && $0.route == "launch-with-files" }.count == 2 }
    let secondFiles = bridge.sent.filter { $0.agent.hasPrefix("handoff-") && $0.route == "launch-with-files" }.last?.files.values.joined() ?? ""
    #expect(secondFiles.contains("Work from another client"))
    // A second remote turn arrives during the retry: never retry a third time, keep original session.
    _ = try await bridge.client().deliver("Another remote message", name: name, template: nil, model: nil)
    bridge.release("Second summary.")
    await #expect(throws: ChatSummaryError.messagesKeptArriving) { try await pending.value }
    #expect(bridge.liveNames.contains(name) && !bridge.sent.contains { $0.agent == name && $0.route == "end" })
    #expect(store.herdrCarryOver(for: bot) == nil)
}

@Test @MainActor func chatSummaryFeedbackIsImmediateAndSharedOnlyWithinOneBot() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.answers = { _ in "Release on Friday." }
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .assistant, content: "Friday is confirmed.")]
    let other = store.herdrPolling.botBox(for: UUID())
    let box = store.herdrPolling.botBox(for: bot.id)
    let task = try #require(store.startChatSummary(bot))
    // No yield between the click and these checks, even with two surfaces open.
    #expect(box.chatSummary == .preparing)
    #expect(store.startChatSummary(bot) == nil)
    #expect(box.chatSummary == .preparing)
    #expect(other.chatSummary == .idle)
    try await task.value
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(other.chatSummary == .idle)
}

@Test @MainActor func chatSummaryFeedbackReportsEarlyFailureAndClearsItOnRetry() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.answers = { _ in "Friday confirmed." }
    let (store, bot) = try handoffStore(bridge)
    let box = store.herdrPolling.botBox(for: bot.id)
    await #expect(throws: (any Error).self) { try await store.summarizeAndStartFresh(bot) }
    #expect(box.chatSummary == .failed("This chat has no completed exchanges to summarize."))
    bot.messages = [ChatMessage(role: .assistant, content: "Confirmed Friday.")]
    let retry = try #require(store.startChatSummary(bot))
    #expect(box.chatSummary == .preparing)
    try await retry.value
    #expect(box.chatSummary == .ready)
}

@Test @MainActor func chatSummaryWaitsForVaultRecoveryAndSessionRestart() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .assistant, content: "Friday is confirmed.")]
    let box = store.herdrPolling.botBox(for: bot.id)
    for recovering in [true, false] {
        let reason = recovering
            ? "Wait for Vault session recovery to finish before summarizing this chat."
            : "Wait for the session restart to finish before summarizing this chat."
        box.recoveringVaultSession = recovering
        box.restartingSession = !recovering
        #expect(ChatSummaryActionState(available: true, busy: false, box: box) == .busy)
        #expect(store.startChatSummary(bot) == nil)
        do {
            try await store.summarizeAndStartFresh(bot)
            Issue.record("Summary started during a session change")
        } catch {
            #expect(error.localizedDescription == reason)
        }
        #expect(box.chatSummary == .idle)
        box.recoveringVaultSession = false
        box.restartingSession = false
        #expect(ChatSummaryActionState(available: true, busy: false, box: box) == .ready)

        // Recheck after the task hop, even if the click reserved the chat first.
        let task = try #require(store.startChatSummary(bot))
        box.recoveringVaultSession = recovering
        box.restartingSession = !recovering
        await #expect(throws: BackendError.self) { try await task.value }
        #expect(box.chatSummary == .failed(reason))
        box.chatSummary = .idle
    }
    #expect(bridge.sent.isEmpty)
}

// MARK: - Quiet-chat false failures (reproducers)

@Test @MainActor func chatSummarySurvivesHarmlessBotRenameAndEmptyRowSync() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let passedOn = ChatMessage(role: .user, content: "Check the release checklist.",
                               metadata: [PromotedHelper.rowKey: "1"])
    bot.messages = [passedOn, ChatMessage(role: .assistant, content: "All checks passed.")]
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    // Harmless mutations during summary: read marks, rename, empty placeholder sync.
    bot.unreadCount = 3
    bot.manualUnread = true
    bot.name = "Ada Renamed"
    bot.messages.insert(ChatMessage(role: .assistant, content: ""), at: 0)
    bridge.release("Release checklist passed.")
    try await pending.value
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(!bridge.liveNames.contains(name))
}

@Test @MainActor func chatSummarySurvivesHarmlessServerMetadataChange() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    bot.messages = [ChatMessage(role: .assistant, content: "Friday is confirmed.")]
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    // Harmless server metadata change (e.g. rename or directAddress auto-populate after reconnect).
    var server = store.herdrServer(for: bot)
    server.name = "Renamed Server"
    store.saveHerdrServer(server, token: "t")
    bridge.release("Friday confirmed.")
    try await pending.value
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(!bridge.liveNames.contains(name))
}

@Test @MainActor func chatSummarySurvivesServerRestartJustBeforeSummaryWithStalePresence() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.answers = { task in task.contains("preparing a handover") ? "Summary after restart." : "ok" }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    bot.messages = [ChatMessage(role: .assistant, content: "Quiet for an hour.")]
    // Stale presence left over from before the server restarted: cached isActive == true, while live server is idle.
    let staleWorking = HerdrClient.Agent(address: "old", name: name, state: "live", createdMs: 1,
                                         template: "tpl-one", status: .init(state: "working"))
    store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: store.herdrServer(for: bot), agent: staleWorking)
    try await store.summarizeAndStartFresh(bot)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(!bridge.liveNames.contains(name))
}


@Test @MainActor func chatSummarySurvivesServerRestartAndReconnectDuringSummary() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    bot.messages = [ChatMessage(role: .assistant, content: "Quiet for an hour.")]
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    // Server restarts while summary is running: one transient 503, then a new core with the old agent gone.
    bridge.restartCore(newCore: "c-restarted", keepAgents: false)
    bridge.setWorkspaceFailures(1, status: 503)
    bridge.release("Quiet for an hour summary.")
    try await pending.value
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    let cache = try #require(GrokHandoffCache.load(store.chatSummaryURL(bot.id)))
    #expect(cache.summary == "Quiet for an hour summary.")
}

@Test @MainActor func chatSummarySucceedsForQuietAgentWithNoOrUnknownStateAfterRestart() async throws {
    for state in [nil as String?, "unknown"] {
        let bridge = HandoffBridge()
        bridge.agentState = state
        bridge.answers = { task in task.contains("preparing a handover") ? "Quiet summary." : "ok" }
        let (store, bot) = try handoffStore(bridge)
        let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
        bridge.seed(agent: name, warm: false, rows: [
            (kind: "task", text: "Earlier question"),
            (kind: "reply", text: "Earlier answer"),
        ])
        bot.messages = [ChatMessage(role: .user, content: "Earlier question"),
                        ChatMessage(role: .assistant, content: "Earlier answer")]
        try await store.summarizeAndStartFresh(bot)
        #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
        #expect(!bridge.liveNames.contains(name))
    }
}

@Test @MainActor func chatSummarySucceedsWithNoAgentWhenWarmAgentStartsDuringSummary() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bot.messages = [ChatMessage(role: .assistant, content: "Quiet chat with no live agent.")]
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    // A background warm start spins up an unused warm agent while the summary is running.
    bridge.seed(agent: name, warm: true)
    bridge.release("No-agent summary.")
    try await pending.value
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    let cache = try #require(GrokHandoffCache.load(store.chatSummaryURL(bot.id)))
    #expect(cache.summary == "No-agent summary.")
}

@Test @MainActor func chatSummaryIgnoresOldUnansweredIdleOrStaleHelpers() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.answers = { task in task.contains("preparing a handover") ? "Summary past old helper." : "ok" }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let parentRef = try #require(bridge.agentRef(named: name))
    // An old helper terminal that is still live on the server, never answered, and is now idle/done.
    bridge.seedHelper(name: "old-helper", parent: parentRef, statusState: "done")
    // And a stale cached unanswered helper entry in herdrHelpers (e.g. from an earlier/archived session).
    let staleParent = HerdrHelperParent(botID: bot.id)
    let oldHelper = HerdrClient.Helper(address: "old-h", createdMs: 99, name: "stale-helper",
                                       state: "live", status: .init(state: "done"), answered: false)
    store.herdrHelpers[staleParent] = HerdrClient.Helpers(core: "c", parent: parentRef, helpers: [oldHelper])
    bot.messages = [ChatMessage(role: .assistant, content: "Quiet chat after helper finished.")]
    try await store.summarizeAndStartFresh(bot)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(!bridge.liveNames.contains(name))
}


@Test @MainActor func chatSummaryIgnoresStaleQueuedReceipt() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.answers = { task in task.contains("preparing a handover") ? "Summary past stale queue." : "ok" }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    bridge.taskStatuses = []
    let user = ChatMessage(role: .user, content: "Old cancelled question",
                           metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue])
    user.retireWorkspaceStatus()
    let staleTurn = HerdrClient.Turn(core: "old-core", address: "t0", createdMs: 1, after: 0,
                                     launched: false, personQueued: true, taskID: 42)
    let staleReply = ChatMessage(role: .assistant, content: "",
                                 metadata: [TurnKey.forUser: user.id.uuidString], turnState: .stopped)
    staleReply.deliveryReceipt = HerdrDeliveryReceipt(server: store.herdrServer(for: bot).id, turn: staleTurn, text: user.content)
    bot.messages = [user, staleReply, ChatMessage(role: .assistant, content: "Later completed reply.")]
    try await store.summarizeAndStartFresh(bot)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(!bridge.liveNames.contains(name))
}

@Test @MainActor func chatSummarySucceedsWhenModernEndIfIdleRejectsUnknownQuietState() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = nil
    bridge.advertiseEndIfIdle = true
    bridge.rejectEndIfIdleForUnknownState = true
    bridge.answers = { task in task.contains("preparing a handover") ? "Post-restart quiet summary." : "ok" }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name, warm: false, rows: [
        (kind: "task", text: "Earlier question"),
        (kind: "reply", text: "Earlier answer"),
    ])
    bot.messages = [ChatMessage(role: .user, content: "Earlier question"),
                    ChatMessage(role: .assistant, content: "Earlier answer")]
    try await store.summarizeAndStartFresh(bot)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    #expect(!bridge.liveNames.contains(name))
}

@Test @MainActor func chatSummaryKeepsAnExchangeThatArrivesJustBeforeTheSessionEnds() async throws {
    let bridge = HandoffBridge()
    bridge.advertiseEndIfIdle = true
    bridge.exchangeBeforeFirstEnd = (task: "Late question from the phone", reply: "Late answer to the phone")
    bridge.answers = { task in task.contains("preparing a handover") ? "Summary." : "ok" }
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name, warm: false, rows: [
        (kind: "task", text: "Earlier question"),
        (kind: "reply", text: "Earlier answer"),
    ])
    bot.messages = [ChatMessage(role: .user, content: "Earlier question"),
                    ChatMessage(role: .assistant, content: "Earlier answer")]
    try await store.summarizeAndStartFresh(bot)
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary == .ready)
    let summaries = bridge.sent.filter { $0.agent.hasPrefix("handoff-") && $0.route == "launch-with-files" }
    #expect(summaries.count == 2)
    let rebuilt = summaries.last?.files.values.joined() ?? ""
    #expect(rebuilt.contains("Late question from the phone"))
    #expect(rebuilt.contains("Late answer to the phone"))
}

// MARK: - Plain-word error reporting

@Test @MainActor func chatSummaryReportsPlainReasonWhenBotIsAnswering() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "working"
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    bot.messages = [ChatMessage(role: .assistant, content: "Earlier reply.")]
    await #expect(throws: ChatSummaryError.botAnswering) {
        try await store.summarizeAndStartFresh(bot)
    }
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary ==
        .failed("The bot is answering now. Try again when it finishes."))
    #expect(bridge.liveNames.contains(name))
    #expect(!bridge.sent.contains { $0.agent == name && $0.route == "end" })
}

@Test @MainActor func chatSummaryReportsPlainReasonNamingWorkingHelper() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try handoffStore(bridge)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let parentRef = try #require(bridge.agentRef(named: name))
    bridge.seedHelper(name: "db-migrator", parent: parentRef, statusState: "working")
    bot.messages = [ChatMessage(role: .assistant, content: "Started helper.")]
    await #expect(throws: ChatSummaryError.helperWorking("db-migrator")) {
        try await store.summarizeAndStartFresh(bot)
    }
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary ==
        .failed("A helper (db-migrator) is still working. Try again when it finishes."))
    #expect(bridge.liveNames.contains(name))
    #expect(!bridge.sent.contains { $0.agent == name && $0.route == "end" })
}

@Test @MainActor func chatSummaryReportsPlainReasonWhenConnectionIsLost() async throws {
    let bridge = HandoffBridge()
    bridge.setWorkspaceFailures(20, status: 503)
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .assistant, content: "Earlier reply.")]
    await #expect(throws: ChatSummaryError.connectionLost) {
        try await store.summarizeAndStartFresh(bot)
    }
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary ==
        .failed("The connection to the server was lost. Try again once it reconnects."))
}

@Test func chatSummaryErrorStringsExistInAllTwelveLocales() {
    for locale in L10n.supportedLocales {
        #expect(!L10n.tr("The bot is answering now. Try again when it finishes.", locale: locale).isEmpty)
        let helper = L10n.tr("A helper (%@) is still working. Try again when it finishes.", "researcher", locale: locale)
        #expect(helper.contains("researcher"))
        #expect(!L10n.tr("The connection to the server was lost. Try again once it reconnects.", locale: locale).isEmpty)
    }
}
