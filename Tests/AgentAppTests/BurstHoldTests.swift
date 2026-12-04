import AppKit
import Foundation
import Testing
@testable import AgentApp

// Lines sent to a bot in a quick burst are held briefly and go to the bot as one message.

@MainActor private func burstImage(_ store: AppStore) throws -> ChatAttachment {
    let image = NSImage(size: CGSize(width: 40, height: 30), flipped: false) { rect in NSColor.orange.setFill(); rect.fill(); return true }
    let tiff = try #require(image.tiffRepresentation)
    let png = try #require(NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]))
    return try #require(store.prepareAttachment(imageData: png, name: "Pasted image.png"))
}

@MainActor private func burstStore(_ bridge: HandoffBridge, quiet: Duration = .milliseconds(50)) throws -> (store: AppStore, bot: Bot) {
    let (store, bot) = try handoffStore(bridge)
    store.launchWorkEnabled = true
    store.burstQuiet = quiet
    return (store, bot)
}

private func turnPosts(_ bridge: HandoffBridge) -> [HandoffBridge.Sent] {
    bridge.sent.filter { $0.route.hasPrefix("launch") || $0.route.hasPrefix("message") }
}

@Test @MainActor func threeLinesInABurstStartOneTurn() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge)
    let image = try burstImage(store)

    #expect(store.send(text: "add homebrew"))
    #expect(store.send(text: "and the tap"))
    #expect(store.send(text: "", attachments: [image]))
    #expect(bot.messages.filter { $0.role == .user && $0.metadata[QuickAckKey.held] != nil }.count == 3)
    #expect(bridge.sent.isEmpty)

    try await waitUntil { !turnPosts(bridge).isEmpty }
    let users = bot.messages.filter { $0.role == .user }
    #expect(users.count == 1)
    let row = try #require(users.first)
    #expect(row.content == "add homebrew\nand the tap")
    #expect(row.attachments.map(\.id) == [image.id])
    #expect(row.metadata[QuickAckKey.burstCount] == "3" && row.metadata[QuickAckKey.held] == nil)
    let posts = turnPosts(bridge)
    #expect(posts.count == 1)
    #expect(posts[0].text.contains("add homebrew\nand the tap"))
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func typingKeepsTheBurstOpen() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge)
    #expect(store.send(text: "first line"))
    for _ in 0..<7 {
        try await Task.sleep(for: .milliseconds(30))
        store.noteComposerTyping(bot)
        #expect(bridge.sent.isEmpty, "still typing")
    }
    try await waitUntil { !turnPosts(bridge).isEmpty }
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func enterOnAnEmptyComposerSendsAtOnce() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    #expect(store.send(text: "add homebrew"))
    #expect(bridge.sent.isEmpty)
    store.flushBurst(for: bot)
    try await waitUntil { !turnPosts(bridge).isEmpty }
    #expect(bot.messages.filter { $0.role == .user }.map(\.content) == ["add homebrew"])
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aBurstIntoARunningAnswerIsOneSteer() async throws {
    let bridge = HandoffBridge()
    bridge.codexSteer = true
    bridge.agentState = "working"
    bridge.holds = { $0.hasSuffix("First question") }
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    store.burstQuiet = .zero
    #expect(store.send(text: "First question"))
    try await waitUntil { store.turn(in: bot) != nil }
    try await waitUntil { turnPosts(bridge).count == 1 }
    store.burstQuiet = .milliseconds(50)
    #expect(store.send(text: "One more detail"))
    #expect(store.send(text: "Use the revised date"))
    try await waitUntil { bridge.sent.contains { $0.route == "steer" } }
    try await Task.sleep(for: .milliseconds(150))
    #expect(turnPosts(bridge).count == 1)
    let steers = bridge.sent.filter { $0.route == "steer" }
    #expect(steers.count == 1)
    #expect(steers[0].text.contains("One more detail\nUse the revised date"))
    bridge.release("Done.")
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func anOverflowingLineStartsANewBurst() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    let big = String(repeating: "a", count: 5_000)
    #expect(store.send(text: big))
    #expect(store.send(text: big))
    #expect(bot.messages.filter { $0.metadata[QuickAckKey.held] != nil }.count == 1, "the second line is held alone")
    try await waitUntil { !turnPosts(bridge).isEmpty }
    #expect(bot.messages.first { $0.role == .user }?.content == big)
    #expect(turnPosts(bridge).count == 1)

    // A line that quotes another message starts a burst of its own as well.
    let (store2, bot2) = try burstStore(HandoffBridge(), quiet: .seconds(60))
    let earlier = ChatMessage(role: .assistant, content: "Earlier answer")
    bot2.messages = [earlier]
    store2.replyTo = nil
    #expect(store2.send(text: "plain line"))
    store2.openConversation.map { store2.draftReplyIDs[$0.id] = earlier.id }
    #expect(store2.send(text: "quoting line"))
    #expect(store2.turns.bursts[bot2.id]?.rows.map(\.content) == ["quoting line"])
    #expect(!bot2.messages.contains { $0.content == "plain line" && $0.metadata[QuickAckKey.held] != nil })
    store2.turns.bursts[bot2.id]?.timer?.cancel()
    try await waitUntil { store.runningTurns.isEmpty && store2.runningTurns.isEmpty }
}

@Test @MainActor func aRefusedBurstStaysVisibleAsFailed() async throws {
    let bridge = HandoffBridge()
    bridge.codexSteer = true
    bridge.agentState = "working"
    bridge.holds = { $0.hasSuffix("First question") }
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    store.burstQuiet = .zero
    #expect(store.send(text: "First question"))
    try await waitUntil { store.turn(in: bot) != nil }
    try await waitUntil { turnPosts(bridge).count == 1 }
    store.burstQuiet = .seconds(60)
    #expect(store.send(text: "one"))
    #expect(store.send(text: "two"))
    // A steer into the running turn is refused while the bot's work moves between servers.
    store.herdrMovingWork.insert(bot.id)
    store.flushBurst(for: bot)
    // The send waits for its acknowledgement sentence (a moment) before it goes.
    try await waitUntil { bot.messages.contains { $0.role == .user && $0.content == "one\ntwo" } }
    let row = try #require(bot.messages.first { $0.role == .user && $0.content == "one\ntwo" })
    #expect(row.metadata[SteerKey.steer] == "failed" && row.metadata[QuickAckKey.held] == nil)
    #expect(store.canSendAsNextMessage(row))
    #expect(bot.messages.contains { $0.role == .system && $0.content == TurnWaitCopy.notSent })
    store.herdrMovingWork.remove(bot.id)
    bridge.release("Done.")
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func heldRowsFromAQuitAreSentOnceOnLaunch() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let url = temporaryStore()
    let botID = UUID()
    let (first, bot) = try handoffStore(bridge, botID: botID, storeURL: url)
    first.burstQuiet = .seconds(60)
    #expect(first.send(text: "one") && first.send(text: "two"))
    first.save()
    first.turns.bursts[bot.id]?.timer?.cancel()

    func launch() throws -> AppStore {
        let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let client = bridge.client()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Test", kind: .address, address: client.baseURL.absoluteString), token: "t")
        store.herdrClientSetup = { made in
            made.session = client.session; made.following = .polling; made.pollInterval = client.pollInterval; made.agentCheckInterval = client.agentCheckInterval
        }
        store.launchWorkEnabled = true
        return store
    }
    let second = try launch()
    #expect(second.bots.first?.messages.filter { $0.metadata[QuickAckKey.held] != nil }.count == 2)
    second.startLaunchWork(makeConnectivity: { nil })
    try await waitUntil { !turnPosts(bridge).isEmpty }
    try await waitUntil { second.runningTurns.isEmpty }
    #expect(turnPosts(bridge).count == 1 && turnPosts(bridge)[0].text.contains("one\ntwo"))
    second.save()

    let third = try launch()
    third.startLaunchWork(makeConnectivity: { nil })
    try await Task.sleep(for: .milliseconds(150))
    #expect(turnPosts(bridge).count == 1)
}

@Test @MainActor func ineligibleSendsAreNotHeld() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    func nothingHeld() -> Bool { store.turns.bursts.isEmpty && store.bots.allSatisfy { $0.messages.allSatisfy { $0.metadata[QuickAckKey.held] == nil } } }

    // A mock-backend bot: the message is in the chat, sent, not held.
    let mock = Bot(name: "Mock", backend: .mock)
    store.bots.append(mock); store.selectedBot = mock
    #expect(store.send(text: "hello mock"))
    #expect(nothingHeld() && mock.messages.contains { $0.role == .user && $0.content == "hello mock" })

    // A sample bot.
    let sample = Bot(name: "Sample", backend: .mock); sample.isDemo = true
    sample.sampleRole = .patch
    store.bots.append(sample); store.selectedBot = sample
    #expect(sample.sampleProfile != nil && !store.burstEligible(sample, replyToID: nil))
    _ = store.send(text: "hello sample")
    #expect(nothingHeld())

    // A selected group chat: the composer's direct send does not apply, and nothing is held.
    let group = GroupChat(name: "Group", memberIDs: [bot.id])
    store.selectedBot = nil; store.selectedGroup = group
    #expect(!store.send(text: "hello group"))
    #expect(nothingHeld())
    store.selectedGroup = nil

    // A bot with an active local goal goes out at once.
    store.selectedBot = bot
    bot.goal = ChatGoal(objective: "Ship it", destination: store.goalDestination(for: bot))
    #expect(bot.goal?.state.active == true && !store.burstEligible(bot, replyToID: nil))
    #expect(store.send(text: "a step note"))
    #expect(nothingHeld())
    try await waitUntil { !turnPosts(bridge).isEmpty }
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aDraftApprovalIsNotHeldAndDoesNotOvertakeAHeldLine() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    #expect(store.send(text: "first held line"))
    #expect(store.send(text: "go", bot: bot, conversation: bot, replyToID: nil, waitWhenFull: true,
                       metadata: [ChoiceReply.cardKey: "draftSent.1"]))
    #expect(store.turns.bursts.isEmpty && bot.messages.allSatisfy { $0.metadata[QuickAckKey.held] == nil })
    try await waitUntil { turnPosts(bridge).count >= 1 }
    #expect(turnPosts(bridge)[0].text.contains("first held line"), "the held line went first")
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aGoalCommandSendsAHeldBurstFirst() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    #expect(store.send(text: "held before the goal"))
    _ = store.handleGoalCommand(.start("Ship it"), in: bot)
    #expect(store.turns.bursts.isEmpty)
    try await waitUntil { !turnPosts(bridge).isEmpty }
    #expect(turnPosts(bridge)[0].text.contains("held before the goal"))
    #expect(bot.messages.first { $0.role == .user }?.content == "held before the goal")
    store.stop()
}

@Test @MainActor func aTurnStartedDuringAHoldDoesNotCarryHeldLines() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    #expect(store.send(text: "held line"))
    let reply = ChatMessage(role: .assistant, content: "")
    let history = store.chatHistory(bot, excluding: reply)
    #expect(!history.contains { $0.content.contains("held line") })
    store.turns.bursts[bot.id]?.timer?.cancel()
}

// A burst for a busy bot joins the message that already waits for it.

/// A running answer (held by the server, no steering) and one message waiting behind it.
@MainActor private func busyWithAWaitingMessage(_ bridge: HandoffBridge) async throws -> (store: AppStore, bot: Bot, waiting: ChatMessage) {
    bridge.agentState = "working"
    bridge.holds = { $0.hasSuffix("First question") }
    let (store, bot) = try burstStore(bridge)
    store.burstQuiet = .zero
    #expect(store.send(text: "First question"))
    try await waitUntil(timeout: .seconds(5)) { store.turn(in: bot) != nil && turnPosts(bridge).count == 1 }
    #expect(store.send(text: "Second thing"))
    let waiting = try #require(bot.messages.first { $0.content == "Second thing" })
    try await waitUntil(timeout: .seconds(5)) { waiting.metadata[TurnWaitCopy.key] == "waiting" && !store.turns.nextMessages.isEmpty }
    store.burstQuiet = .milliseconds(50)
    return (store, bot, waiting)
}

@Test @MainActor func aBurstWhileTheBotIsBusyJoinsItsWaitingMessage() async throws {
    let bridge = HandoffBridge()
    let (store, bot, waiting) = try await busyWithAWaitingMessage(bridge)
    #expect(store.send(text: "plus this"))
    #expect(store.send(text: "and that"))
    try await waitUntil(timeout: .seconds(10)) { waiting.content == "Second thing\nplus this\nand that" }
    #expect(bot.messages.filter { $0.role == .user }.count == 2, "still one waiting row")
    #expect(!bot.messages.contains { $0.metadata[QuickAckKey.held] != nil } && store.turns.bursts[bot.id] == nil)
    #expect(store.turns.nextMessages.count == 1)
    let record = try #require(try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind).first { $0.anchorID == waiting.id })
    #expect(record.text == waiting.content && record.state == .waiting)
    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    try await waitUntil(timeout: .seconds(10)) { store.runningTurns.isEmpty && turnPosts(bridge).count == 2 }
    #expect(bridge.sent.filter { $0.route.hasPrefix("message") }.count == 1)
    #expect(bridge.sent.last?.text.contains("Second thing\nplus this\nand that") == true)
}

@Test @MainActor func aClaimBeingSteeredIsNotChanged() async throws {
    let bridge = HandoffBridge()
    let (store, bot, waiting) = try await busyWithAWaitingMessage(bridge)
    store.turns.inFlightSteers.insert(waiting.id)
    #expect(store.send(text: "plus this"))
    store.flushBurst(for: bot)
    #expect(waiting.content == "Second thing")
    let own = try #require(bot.messages.first { $0.content == "plus this" })
    #expect(own.metadata[TurnWaitCopy.key] == "waiting" && store.turns.nextMessages.count == 2)
    store.turns.inFlightSteers.remove(waiting.id)
    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    try await waitUntil(timeout: .seconds(10)) { store.runningTurns.isEmpty && store.turns.nextMessages.isEmpty }
}

@Test @MainActor func aClaimBeingCheckedIsNotChanged() async throws {
    let bridge = HandoffBridge()
    let (store, bot, waiting) = try await busyWithAWaitingMessage(bridge)
    let claim = try #require(store.turns.nextMessages.first { $0.bubble === waiting })
    store.turns.checkingPromptQueues.insert(claim.id)
    #expect(store.send(text: "plus this"))
    store.flushBurst(for: bot)
    #expect(waiting.content == "Second thing")
    let own = try #require(bot.messages.first { $0.content == "plus this" })
    #expect(own.metadata[TurnWaitCopy.key] == "waiting" && store.turns.nextMessages.count == 2)
    store.turns.checkingPromptQueues.remove(claim.id)
    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    try await waitUntil(timeout: .seconds(10)) { store.runningTurns.isEmpty && store.turns.nextMessages.isEmpty }
}
