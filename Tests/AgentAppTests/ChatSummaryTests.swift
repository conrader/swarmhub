import Foundation
import Testing
@testable import AgentApp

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

@Test @MainActor func newMessageWhileSummarizingKeepsOriginalSession() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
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
    await #expect(throws: (any Error).self) { try await pending.value }
    #expect(store.herdrPolling.botBox(for: bot.id).chatSummary ==
        .failed("The chat changed while preparing its summary. Try again when it is idle."))
    #expect(bridge.liveNames.contains(name) && store.herdrCarryOver(for: bot) == nil)
    #expect(!bridge.sent.contains { $0.agent == name && $0.route == "end" })
}

@Test @MainActor func remoteTurnDuringSummaryKeepsOriginalSession() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.holds = { $0.contains("preparing a handover") }
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .assistant, content: "The first build passed.")]
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let pending = Task { try await store.summarizeAndStartFresh(bot) }
    try await waitUntil { bridge.sent.contains { $0.agent.hasPrefix("handoff-") } }
    _ = try await bridge.client().deliver("Work from another client", name: name, template: nil, model: nil)
    bridge.release("First build passed.")
    await #expect(throws: (any Error).self) { try await pending.value }
    #expect(bridge.liveNames.contains(name) && !bridge.sent.contains { $0.agent == name && $0.route == "end" })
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
