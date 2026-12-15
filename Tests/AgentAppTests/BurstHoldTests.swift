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

// Deliveries per burst, with the hold off (today's behaviour) and on.

@MainActor private func deliveries(quiet: Duration) async throws -> (deliveries: Int, store: AppStore) {
    let bridge = HandoffBridge()
    bridge.codexSteer = true
    bridge.agentState = "working"
    bridge.holds = { $0.contains("First a") }
    let (store, bot) = try burstStore(bridge, quiet: quiet)
    func count() -> Int { bridge.sent.filter { $0.route.hasPrefix("launch") || $0.route.hasPrefix("message") || $0.route == "steer" }.count }
    for line in ["First a", "First b", "First c"] { #expect(store.send(text: line)) }
    try await waitUntil { store.turn(in: bot) != nil && !turnPosts(bridge).isEmpty }
    for line in ["Then a", "Then b", "Then c"] { #expect(store.send(text: line)) }
    // A held turn can still be launching under parallel test load. Release it
    // after the follow-up flush, then let queued messages see an idle agent.
    try await waitUntil { store.turns.bursts[bot.id] == nil && store.turns.inFlightSteers.isEmpty }
    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    // Lines that waited behind the first turn start (and count) once it ends.
    try await waitUntil { store.runningTurns.isEmpty && store.turns.nextMessages.isEmpty }
    return (count(), store)
}

@Test @MainActor func deliveriesPerBurstBeforeAndAfter() async throws {
    let before = try await deliveries(quiet: .zero)
    let after = try await deliveries(quiet: .milliseconds(50))
    print("burst savings: before=\(before.deliveries) after=\(after.deliveries)")
    #expect(before.deliveries == 6)
    #expect(after.deliveries == 2)
    // With no hold each line is logged as its own delivery; with it, a burst is one line of three rows.
    #expect(before.store.burstLog.count == 6 && before.store.burstLog.allSatisfy { $0.rows == 1 })
    #expect(after.store.burstLog.map(\.rows) == [3, 3])
    #expect(after.store.burstLog.map(\.outcome) == [.started, .steered])
}

@Test func savingsScriptSummarisesALogSample() throws {
    let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    let sample = FileManager.default.temporaryDirectory.appendingPathComponent("quick-ack-\(UUID().uuidString).txt")
    defer { try? FileManager.default.removeItem(at: sample) }
    let lines = ["rows=3 outcome=started ack=forwarded ack_ms=900", "rows=2 outcome=steered ack=forwarded ack_ms=1500",
                 "rows=1 outcome=queued ack=late ack_ms=0", "rows=2 outcome=folded ack=skipped ack_ms=0", "rows=1 outcome=refused ack=failed ack_ms=40"]
    try (lines.map { "2026-12-04 10:00:00.1 I SwarmHub[1:2] [SwarmHub:quick-ack] burst " + $0 }.joined(separator: "\n") + "\nnoise\n").write(to: sample, atomically: true, encoding: .utf8)
    let process = Process(), pipe = Pipe()
    process.executableURL = URL(fileURLWithPath: "/bin/bash")
    process.arguments = [root.appendingPathComponent("scripts/quick-ack-savings.sh").path, "--from-file", sample.path]
    process.standardOutput = pipe
    try process.run()
    let out = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
    process.waitUntilExit()
    #expect(process.terminationStatus == 0)
    #expect(out.contains("bursts: 5") && out.contains("deliveries: 3") && out.contains("rows per delivery: 3.00"))
    #expect(out.contains("ack: forwarded=2 late=1 failed=1 none=0 skipped=1") && out.contains("median ack_ms (forwarded): 1200.0"))
}

@Test @MainActor func failedSaveOnBurstDispatchDoesNotSendToBackendOrLeaveOwnerlessRow() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    #expect(store.send(text: "must not reach server on save failure"))
    #expect(bot.messages.contains { $0.isHeldForBurst })
    store.saveNow()
    // Force synchronous store writes to fail (foreign write conflict) before flushing the held burst.
    try Data("{\"version\":2,\"bots\":[],\"groups\":[]}".utf8).write(to: store.fileURL, options: .atomic)
    store.flushBurst(for: bot, settle: true)
    try await Task.sleep(for: .milliseconds(100))
    #expect(turnPosts(bridge).isEmpty, "network delivery must not start when commit fails")
    let failed = try #require(bot.messages.first { $0.role == .user && $0.content == "must not reach server on save failure" })
    #expect(failed.metadata[SteerKey.steer] == "failed" || bot.messages.contains { $0.role == .assistant && $0.turnState == .notSent })
}

@Test @MainActor func separatePersistedBurstsRecoverInOrderPreservingReplyContext() throws {
    let bridge = HandoffBridge()
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    let targetA = ChatMessage(role: .assistant, content: "Question A")
    let targetB = ChatMessage(role: .assistant, content: "Question B")
    let burstA = UUID().uuidString, burstB = UUID().uuidString
    let rowA1 = ChatMessage(role: .user, content: "A1", metadata: [QuickAckKey.held: burstA], replyToID: targetA.id)
    let rowA2 = ChatMessage(role: .user, content: "A2", metadata: [QuickAckKey.held: burstA], replyToID: targetA.id)
    let rowB1 = ChatMessage(role: .user, content: "B1", metadata: [QuickAckKey.held: burstB], replyToID: targetB.id)
    bot.messages = [targetA, targetB, rowA1, rowA2, rowB1]
    let batches = AppStore.heldBatches(in: bot.messages)
    #expect(batches.count == 2)
    #expect(batches[0].map(\.content) == ["A1", "A2"] && batches[0][0].replyToID == targetA.id)
    #expect(batches[1].map(\.content) == ["B1"] && batches[1][0].replyToID == targetB.id)
}

@Test @MainActor func failedBotDeleteRollBackPreservesHeldBurstAndTimer() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    #expect(store.send(text: "keep me alive"))
    #expect(store.turns.bursts[bot.id] != nil)
    store.saveNow()
    try Data("{\"version\":2,\"bots\":[],\"groups\":[]}".utf8).write(to: store.fileURL, options: .atomic)
    store.delete(bot)
    #expect(store.bots.contains { $0 === bot })
    #expect(store.turns.bursts[bot.id] != nil, "rolled-back delete must keep the held burst and its timer")
    store.turns.bursts[bot.id]?.timer?.cancel()
}

@Test @MainActor func interruptedFoldRecoversAtomicallyFromLedgerMetadataOnReopen() throws {
    let url = temporaryStore(), defaults = isolatedDefaults()
    let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let bot = Bot(name: "FoldBot", backend: .herdr)
    let waiting = ChatMessage(role: .user, content: "First part", metadata: [TurnWaitCopy.key: "waiting"])
    let held = ChatMessage(role: .user, content: "Second part", metadata: [QuickAckKey.held: UUID().uuidString])
    bot.messages = [waiting, held]
    store.bots = [bot]
    store.saveNow()

    // Simulate a crash after updating the ledger with folded text, before store.json removed the held row.
    let claimID = UUID()
    try store.journal().put(
        NextMessageRecord(id: claimID, anchorID: waiting.id, kind: .turn, text: "First part\nSecond part",
                          state: .waiting, predecessor: .conversation,
                          foldedBaseText: "First part", foldedHeldIDs: [held.id]),
        kind: AppStore.nextMessageKind, id: claimID.uuidString
    )

    let reopened = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    reopened.restoreNextMessages()
    let restoredBot = try #require(reopened.bots.first { $0.id == bot.id })
    #expect(!restoredBot.messages.contains { $0.isHeldForBurst }, "held row must be folded into its predecessor, not left behind")
    let restoredWaiting = try #require(restoredBot.messages.first { $0.id == waiting.id })
    #expect(restoredWaiting.content == "First part\nSecond part")
    #expect(reopened.turns.nextMessages.contains { $0.id == claimID && $0.bubble.id == waiting.id })
}

@Test @MainActor func replacementQuickAckClearsForwardedFlagWhenSentenceNoLongerFits() throws {
    let bridge = HandoffBridge()
    let (store, bot) = try burstStore(bridge, quiet: .seconds(60))
    // Create a waiting message near HerdrClient.messageBytes so a short ack fits and a longer ack does not.
    let bigBody = String(repeating: "a", count: HerdrClient.messageBytes - 80)
    let row = ChatMessage(role: .user, content: bigBody, metadata: [TurnWaitCopy.key: "waiting", QuickAckKey.forwarded: "1", QuickAckKey.sentence: "Ok."])
    bot.messages = [row]
    let longSentence = String(repeating: "x", count: 160)
    store.storeAcknowledgement(longSentence, on: row, bot: bot)
    #expect(row.metadata[QuickAckKey.sentence] == longSentence)
    #expect(row.metadata[QuickAckKey.forwarded] == nil, "stale forwarded=1 must be cleared when replacement sentence does not fit")
}

@Test @MainActor func typingWithinBurstQuietExtendsHoldUsingBurstTypingQuiet() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .milliseconds(60))
    store.burstTypingQuiet = .milliseconds(250)

    #expect(store.send(text: "first line"))
    let heldRow = try #require(bot.messages.last { $0.isHeldForBurst })
    #expect(store.turns.bursts[bot.id]?.isComposingFollowUp == false)
    #expect(store.deliveryStatusLine(for: heldRow, now: heldRow.createdAt)?.hasPrefix("Preparing to send") == true)

    // Start typing within burstQuiet: hold switches to burstTypingQuiet and stays open past burstQuiet.
    try await Task.sleep(for: .milliseconds(25))
    store.noteComposerTyping(bot, hasDraft: true)
    #expect(store.turns.bursts[bot.id]?.isComposingFollowUp == true)
    #expect(store.deliveryStatusLine(for: heldRow, now: heldRow.createdAt)?.hasPrefix("Waiting while you type…") == true)

    for _ in 0..<3 {
        try await Task.sleep(for: .milliseconds(100))
        #expect(turnPosts(bridge).isEmpty, "must not flush while typing continues within burstTypingQuiet")
        store.noteComposerTyping(bot, hasDraft: true)
    }

    // Once typing stops, the burst flushes after burstTypingQuiet.
    try await waitUntil(timeout: .seconds(5)) { !turnPosts(bridge).isEmpty }
    #expect(turnPosts(bridge).count == 1)
    #expect(turnPosts(bridge)[0].text.contains("first line"))
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func clearingComposerReturnsHoldToBurstQuietAndFlushes() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .milliseconds(60))
    store.burstTypingQuiet = .seconds(30)

    #expect(store.send(text: "only line"))
    let heldRow = try #require(bot.messages.last { $0.isHeldForBurst })
    store.noteComposerTyping(bot, hasDraft: true)
    #expect(store.turns.bursts[bot.id]?.isComposingFollowUp == true)

    try await Task.sleep(for: .milliseconds(100))
    #expect(turnPosts(bridge).isEmpty, "held by long burstTypingQuiet while draft is non-empty")

    // Clearing the composer switches back to burstQuiet (60ms) and flushes promptly.
    store.noteComposerTyping(bot, hasDraft: false)
    let cleared = try #require(store.turns.bursts[bot.id])
    #expect(!cleared.isComposingFollowUp)
    #expect(cleared.deadline.timeIntervalSince(store.now()) < 0.1)
    #expect(store.deliveryStatusLine(for: heldRow, now: heldRow.createdAt)?.hasPrefix("Preparing to send") == true)

    try await waitUntil { !turnPosts(bridge).isEmpty }
    #expect(turnPosts(bridge).count == 1)
    #expect(turnPosts(bridge)[0].text.contains("only line"))
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func followUpSentWhileTypingHeldMergesIntoOneDispatch() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .milliseconds(60))
    store.burstTypingQuiet = .seconds(30)

    #expect(store.send(text: "first thought"))
    store.noteComposerTyping(bot, hasDraft: true)
    try await Task.sleep(for: .milliseconds(100))
    #expect(turnPosts(bridge).isEmpty)

    // Submitting the follow-up resets composing state and merges both lines into one dispatch after burstQuiet.
    #expect(store.send(text: "second thought"))
    #expect(store.turns.bursts[bot.id]?.isComposingFollowUp == false)
    #expect(store.turns.bursts[bot.id]?.rows.count == 2)

    try await waitUntil(timeout: .seconds(2)) { !turnPosts(bridge).isEmpty }
    #expect(turnPosts(bridge).count == 1)
    #expect(turnPosts(bridge)[0].text.contains("first thought\nsecond thought"))
    let users = bot.messages.filter { $0.role == .user }
    #expect(users.count == 1)
    #expect(users[0].content == "first thought\nsecond thought")
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func cancelHeldBurstStopsTimerRemovesBubblesAndRestoresDraft() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try burstStore(bridge, quiet: .milliseconds(80))

    #expect(store.send(text: "draft one"))
    #expect(store.send(text: "draft two"))
    #expect(bot.messages.filter(\.isHeldForBurst).count == 2)
    let lastHeld = try #require(bot.messages.last { $0.isHeldForBurst })
    let firstHeld = try #require(bot.messages.first { $0.isHeldForBurst })
    #expect(store.heldBurstBot(forLastRow: lastHeld) === bot)
    #expect(store.heldBurstBot(forLastRow: firstHeld) == nil)

    // Preserves any text already in the composer when restoring.
    store.drafts.set("still typing", for: bot.id)
    let cancelled = store.cancelHeldBurst(for: bot, restoreDraft: true)
    #expect(cancelled == "draft one\ndraft two")
    #expect(store.turns.bursts[bot.id] == nil)
    #expect(bot.messages.isEmpty)
    #expect(store.drafts.text(for: bot.id) == "draft one\ndraft two\nstill typing")

    // Nothing reaches the backend even after the original quiet window passes.
    try await Task.sleep(for: .milliseconds(160))
    #expect(turnPosts(bridge).isEmpty)

    // Cancelling with restoreDraft: false discards without touching the composer draft.
    store.drafts.set("keep existing", for: bot.id)
    #expect(store.send(text: "discard me"))
    let discarded = store.cancelHeldBurst(for: bot, restoreDraft: false)
    #expect(discarded == "discard me")
    #expect(bot.messages.isEmpty)
    #expect(store.drafts.text(for: bot.id) == "keep existing")
    try await Task.sleep(for: .milliseconds(160))
    #expect(turnPosts(bridge).isEmpty)

    // Cancelling when no burst is held returns nil.
    #expect(store.cancelHeldBurst(for: bot) == nil)
}
