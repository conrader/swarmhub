import Combine
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
private final class TokenStreamScroller: ChatScrolling {
    var scrollToBottomCount = 0
    var scrolledIDs: [String] = []

    func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) {
        let label = String(describing: id)
        scrolledIDs.append(label)
        if let stringID = id as? String, stringID == ChatScrollAnchor.bottom {
            scrollToBottomCount += 1
        }
    }
}

@Suite("True Token Streaming")
@MainActor
struct TokenStreamingTests {
    @Test func firstTokenImmediatelyReplacesQuickAckPlaceholderWithoutWaitingForCompletion() async throws {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let bot = Bot(name: "Nova", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot

        let user = ChatMessage(
            role: .user,
            content: "Summarize the deployment status",
            metadata: [QuickAckKey.sentence: "Checking the deployment status now."]
        )
        let assistant = ChatMessage(
            role: .assistant,
            content: "",
            isStreaming: true,
            metadata: [TurnKey.forUser: user.id.uuidString, "status": "Thinking"],
            turnState: .incomplete
        )
        assistant.streamingPlaceholder = user.metadata[QuickAckKey.sentence]
        bot.messages = [user, assistant]

        #expect(assistant.liveQuickAckPlaceholder == "Checking the deployment status now.")
        #expect(assistant.content.isEmpty)

        let (stream, continuation) = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        let consumeTask = Task {
            try await store.consumeTurn(stream, assistant: assistant, bot: bot, cumulativeReplacements: true)
        }

        // First real token must flush immediately (0ms coalesce wait) and atomically replace the quick-ack placeholder.
        let started = ContinuousClock.now
        continuation.yield(.replace("Deployment "))
        try await waitUntil(timeout: .milliseconds(500)) { assistant.content == "Deployment " }
        let ttft = ContinuousClock.now - started

        #expect(ttft < .milliseconds(50), "First token should bypass the 60ms coalesce timer (got \(ttft))")
        #expect(assistant.liveQuickAckPlaceholder == nil)
        #expect(assistant.streamingPlaceholder == nil)
        #expect(assistant.metadata["status"] == nil)
        #expect(assistant.isStreaming, "Turn is still in flight while first token renders")
        #expect(bot.messages.filter { $0.role == .assistant }.count == 1, "Zero duplicate assistant bubbles")

        // Subsequent tokens keep extending the same bubble until completion.
        continuation.yield(.replace("Deployment is green on all nodes."))
        continuation.yield(.completed)
        continuation.finish()

        let end = try await consumeTask.value
        if case .completed = end {
            // expected
        } else {
            Issue.record("Expected .completed turn end, got \(end)")
        }
        #expect(assistant.content == "Deployment is green on all nodes.")
        #expect(bot.messages.filter { $0.role == .assistant }.count == 1)
    }

    @Test func rapidBurstOfDeltasCoalescesAt60msCadenceAndFlushesExactFinalText() async throws {
        let row = ChatMessage(role: .assistant, content: "", isStreaming: true)
        var messageChanges = 0
        let cancellable = row.objectWillChange.sink { messageChanges += 1 }
        defer { cancellable.cancel() }

        var flushes: [TurnTextBuffer.FlushInfo] = []
        let buffer = TurnTextBuffer(interval: .milliseconds(60), flushFirstImmediately: true) { info in
            flushes.append(info)
        }

        let start = Date()
        let tokens = (0..<120).map { "tok\($0) " }
        let expected = tokens.joined()

        // Token 0 flushes synchronously on arrival.
        buffer.receive(tokens[0], replacing: false, row: row, at: start)
        #expect(row.content == "tok0 ")
        #expect(buffer.flushCount == 1)
        #expect(messageChanges == 1, "Single batched objectWillChange per flush (no double-publish on lastTextAt)")
        #expect(flushes == [.init(sidebarOrderMayChange: true, becameNonEmpty: true)])

        // Feed remaining 119 tokens at ~2ms intervals (~240ms total -> ~4 coalesced ticks instead of 119).
        for i in 1..<tokens.count {
            buffer.receive(tokens[i], replacing: false, row: row, at: start.addingTimeInterval(Double(i) * 0.002))
            if i % 10 == 0 {
                try await Task.sleep(for: .milliseconds(20))
            }
        }

        // Turn finish drains any pending tail synchronously with zero dropped or duplicated tokens.
        buffer.flush()
        #expect(row.content == expected)
        #expect(buffer.flushCount < 20, "120 rapid tokens must coalesce on ~60ms cadence (flushed \(buffer.flushCount) times)")
        #expect(messageChanges == buffer.flushCount, "Each coalesced flush emits strictly 1 ChatMessage.objectWillChange")
        #expect(flushes.dropFirst().allSatisfy { !$0.becameNonEmpty && !$0.sidebarOrderMayChange })
    }

    @Test func scopedStreamingUpdatesDoNotBroadcastAppStoreOrUnrelatedBots() async throws {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let activeBot = Bot(name: "Active", backend: .herdr)
        let unrelatedBot = Bot(name: "Unrelated", backend: .herdr)
        let assistant = ChatMessage(role: .assistant, content: "", isStreaming: true)
        activeBot.messages = [ChatMessage(role: .user, content: "Hello"), assistant]
        unrelatedBot.messages = [ChatMessage(role: .user, content: "Idle")]
        store.bots = [activeBot, unrelatedBot]
        store.selectedBot = activeBot

        var storeBroadcasts = 0
        var activeBotBroadcasts = 0
        var unrelatedBotBroadcasts = 0
        var messageBroadcasts = 0

        let c1 = store.objectWillChange.sink { storeBroadcasts += 1 }
        let c2 = activeBot.objectWillChange.sink { activeBotBroadcasts += 1 }
        let c3 = unrelatedBot.objectWillChange.sink { unrelatedBotBroadcasts += 1 }
        let c4 = assistant.objectWillChange.sink { messageBroadcasts += 1 }
        defer { c1.cancel(); c2.cancel(); c3.cancel(); c4.cancel() }

        let (stream, continuation) = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        let consumeTask = Task {
            try await store.consumeTurn(stream, assistant: assistant, bot: activeBot)
        }

        // First token transitions empty -> non-empty (at most 1 store & 1 activeBot broadcast).
        continuation.yield(.token("First "))
        try await waitUntil { assistant.content == "First " }
        let storeAfterFirst = storeBroadcasts
        let activeBotAfterFirst = activeBotBroadcasts
        #expect(storeAfterFirst <= 1)
        #expect(activeBotAfterFirst == 1)
        #expect(unrelatedBotBroadcasts == 0)

        // Stream 60 more tokens across multiple 60ms coalesce ticks:
        // ONLY the active ChatMessage should broadcast; zero AppStore, zero activeBot, zero unrelatedBot fan-out.
        for i in 1...60 {
            continuation.yield(.token("w\(i) "))
            if i % 15 == 0 {
                try await Task.sleep(for: .milliseconds(75))
            }
        }
        continuation.yield(.completed)
        continuation.finish()

        _ = try await consumeTask.value
        #expect(assistant.content.hasPrefix("First w1 "))
        #expect(assistant.content.hasSuffix("w60 "))
        #expect(storeBroadcasts == storeAfterFirst, "Streaming tokens after first visible token must NEVER broadcast AppStore.objectWillChange")
        #expect(activeBotBroadcasts == activeBotAfterFirst, "Streaming tokens after first visible token must NEVER broadcast Bot.objectWillChange")
        #expect(unrelatedBotBroadcasts == 0, "Unrelated bots must receive zero invalidations during streaming")
        #expect(messageBroadcasts >= 2 && messageBroadcasts < 20, "Active message receives coalesced scoped updates")
    }

    @Test func autoScrollFollowsStreamingAtBottomAndRespectsChatPinWhenScrolledUp() async {
        let model = ChatScrollModel()
        let viewport = ChatViewport()
        let scroller = TokenStreamScroller()
        let chatID = UUID()
        let ids = (0..<25).map { _ in UUID() }

        viewport.show(chatID, order: ids, model: model)
        viewport.attach(scroller)
        await viewport.position(proxy: scroller)
        viewport.measured(
            ChatVisibleRows(
                rows: [ids[20]: CGRect(x: 0, y: 120, width: 420, height: 80)],
                start: -1200,
                bottom: 600,
                height: 600
            )
        )

        // Pinned at bottom: streaming growth auto-follows the bottom.
        let baselineScrolls = scroller.scrollToBottomCount
        #expect(model.follows(chatID))
        viewport.grew(proxy: scroller)
        #expect(scroller.scrollToBottomCount == baselineScrolls + 1)
        viewport.grew(proxy: scroller)
        #expect(scroller.scrollToBottomCount == baselineScrolls + 2)

        // User scrolls up: ChatPin engages and streaming growth MUST NOT yank the viewport back down.
        let beforeScrollUp = scroller.scrollToBottomCount
        viewport.personScrolled(delta: 12)
        viewport.measured(
            ChatVisibleRows(
                rows: [ids[15]: CGRect(x: 0, y: 100, width: 420, height: 80)],
                start: -800,
                bottom: 920,
                height: 600
            )
        )
        #expect(!model.follows(chatID))
        #expect(model.jumpLabel(chatID) == "Jump to latest")
        for _ in 0..<5 {
            viewport.grew(proxy: scroller)
        }
        #expect(scroller.scrollToBottomCount == beforeScrollUp, "ChatPin must block auto-follow while scrolled up")

        // User scrolls back to the bottom: ChatPin releases and streaming resumes auto-following.
        viewport.measured(
            ChatVisibleRows(
                rows: [ids[20]: CGRect(x: 0, y: 120, width: 420, height: 80)],
                start: -1200,
                bottom: 600,
                height: 600
            )
        )
        #expect(model.follows(chatID))
        #expect(model.jumpLabel(chatID) == nil)
        viewport.grew(proxy: scroller)
        #expect(scroller.scrollToBottomCount == beforeScrollUp + 1)
    }

    @Test func sseDraftAppendFromZeroAndFastFrontDeskDeltasStreamWithoutObscuringToolSteps() async throws {
        // 1. Offset-0 draft_append (no prior draft event) and Fast Front Desk delta/token events decode & accumulate cleanly.
        #expect(HerdrEvent.decode(name: "delta", data: #"{"delta":"Fast "}"#) == .draftDelta(id: nil, text: "Fast "))
        #expect(HerdrEvent.decode(name: "token", data: #"{"id":"d1","text":"front desk"}"#) == .draftDelta(id: "d1", text: "front desk"))
        #expect(HerdrEvent.decode(name: "draft_delta", data: #"{"id":"d1","text":"!"}"#) == .draftDelta(id: "d1", text: "!"))

        var follower = HerdrTurnFollower(after: 0)
        let now = ContinuousClock.now
        let appended = follower.append(draft: "d1", offset: 0, text: "Hello")
        #expect(appended)
        #expect(follower.judgeSaved(now: now) == .waiting)
        #expect(follower.drain() == [.partial("Hello")])

        follower.appendDelta(id: "d1", text: " world")
        #expect(follower.judgeSaved(now: now) == .waiting)
        #expect(follower.drain() == [.partial("Hello world")])

        // 2. Compact tool-step pills coexist chronologically with already-streamed text without obscuring it.
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let bot = Bot(name: "Builder", backend: .herdr)
        let assistant = ChatMessage(role: .assistant, content: "", isStreaming: true)
        assistant.streamingPlaceholder = "On it."
        bot.messages = [assistant]
        store.bots = [bot]

        let (stream, continuation) = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        let task = Task {
            try await store.consumeTurn(stream, assistant: assistant, bot: bot)
        }

        continuation.yield(.token("Checking tests now.\n\n"))
        try await waitUntil { assistant.content == "Checking tests now.\n\n" }
        #expect(assistant.liveQuickAckPlaceholder == nil)

        continuation.yield(.tool(ToolEvent(phase: .started, name: "Bash", preview: "swift test", callID: "call-1")))
        try await waitUntil { assistant.activity?.current?.callID == "call-1" }

        // While the tool runs, already-streamed text remains visible ahead of the live tool step pill.
        let midSegments = ReplyLayout.segments(content: assistant.content, activity: assistant.activity)
        #expect(midSegments == [.text("Checking tests now.\n\n"), .steps(0..<1)])
        #expect(assistant.activity?.current?.isRunning == true)

        continuation.yield(.tool(ToolEvent(phase: .completed, name: "Bash", callID: "call-1")))
        continuation.yield(.token("All tests passed."))
        continuation.yield(.completed)
        continuation.finish()

        _ = try await task.value
        let finalSegments = ReplyLayout.segments(content: assistant.content, activity: assistant.activity)
        #expect(finalSegments == [.text("Checking tests now.\n\n"), .steps(0..<1), .text("All tests passed.")])
        #expect(assistant.activity?.current == nil)
    }
}
