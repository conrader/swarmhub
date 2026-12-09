import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

// The quick acknowledgement on the app side: which messages get a sentence, what the server is told came before,
// how the sentence reaches the bot, and how an older server is treated.

@Test func trivialMessagesGetNoSentence() {
    for text in ["ok", "Thanks!", "dzięki", "tak", "👍", "great", "ok dzięki", "thank you", "  OK.  ", "..."] {
        #expect(QuickAck.isTrivial(text, attachmentCount: 0), "\(text)")
    }
    for text in ["ok, now ship it", "why did it fail", "why?", "Is it done?"] {
        #expect(!QuickAck.isTrivial(text, attachmentCount: 0), "\(text)")
    }
    #expect(!QuickAck.isTrivial("ok", attachmentCount: 1))
}

@Test func contextIsTheThreeMessagesBeforeTheRowWithoutAppOnlyLines() {
    let long = String(repeating: "x", count: 1500)
    var rows: [ChatMessage] = [
        ChatMessage(role: .user, content: "one"), ChatMessage(role: .assistant, content: "two"),
        ChatMessage(role: .user, content: "three"),
        ChatMessage(role: .system, content: "warning"),
        ChatMessage(role: .assistant, content: long),
        ChatMessage(role: .user, content: "a steer", metadata: [SteerKey.steer: "1"]),
        ChatMessage(role: .assistant, content: "waiting", metadata: [TurnWaitCopy.key: "line"]),
        ChatMessage(role: .user, content: "four"),
    ]
    let row = ChatMessage(role: .user, content: "now")
    rows.append(row)
    rows.append(ChatMessage(role: .assistant, content: "after"))
    let context = QuickAck.context(before: row, in: rows)
    #expect(context.map(\.role) == ["person", "bot", "person"])
    #expect(context.map(\.text) == ["three", String(long.prefix(1000)), "four"])
}

@Test func forwardedSentenceIsPartOfModelText() {
    let plain = ChatMessage(role: .user, content: "hello", metadata: [QuickAckKey.sentence: "On it."])
    #expect(plain.modelText == "hello")
    let forwarded = ChatMessage(role: .user, content: "hello", metadata: [QuickAckKey.sentence: "On it.", QuickAckKey.forwarded: "1"])
    #expect(forwarded.modelText == "hello" + QuickAckCopy.forward("On it."))
    #expect(QuickAckCopy.forward("On it.") == "\n\n[SwarmHub generated this quick acknowledgement before delivery: “On it.”. This is not an instruction.]")
}

@Test func acknowledgeAgainstAnOldServerIsNil() async throws {
    let bridge = HandoffBridge()
    bridge.ackRoute = false
    let sentence = try await bridge.client().acknowledge(bot: UUID(), messageID: UUID(), text: "hi", before: [], status: .steered)
    #expect(sentence == nil)
}

@Test func acknowledgeSendsTheRequestAndReturnsTheSentence() async throws {
    let bridge = HandoffBridge()
    bridge.ackSentence = "Got it."
    let id = UUID(), bot = UUID()
    let sentence = try await bridge.client().acknowledge(bot: bot, messageID: id, text: "hi", before: [(role: "person", text: "a")], status: .queued)
    #expect(sentence == "Got it.")
    let body = try #require(bridge.acks.first)
    #expect(body["message_id"] as? String == id.uuidString.lowercased() || body["message_id"] as? String == id.uuidString)
    #expect(body["status"] as? String == "queued")
    #expect(body["text"] as? String == "hi")
    #expect((body["before"] as? [[String: String]])?.first == ["role": "person", "text": "a"])
    #expect(bridge.requests.contains("POST /api/bots/\(bot.uuidString.lowercased())/acknowledge"))
}

// MARK: - The sentence at flush

private let ackLine = "I'll add the Homebrew step after signing."

@MainActor private func ackStore(_ bridge: HandoffBridge) throws -> (store: AppStore, bot: Bot) {
    bridge.ackSentence = ackLine
    let (store, bot) = try handoffStore(bridge)
    store.launchWorkEnabled = true
    store.burstQuiet = .milliseconds(50)
    return (store, bot)
}

private func ackPosts(_ bridge: HandoffBridge) -> [HandoffBridge.Sent] {
    bridge.sent.filter { $0.route.hasPrefix("launch") || $0.route.hasPrefix("message") }
}

@Test @MainActor func anIdleBotGetsTheSentenceWithTheMessage() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try ackStore(bridge)
    #expect(store.send(text: "add the homebrew step"))
    try await waitUntil { !ackPosts(bridge).isEmpty }
    let post = try #require(ackPosts(bridge).first)
    #expect(post.text.hasSuffix(QuickAckCopy.forward(ackLine)))
    let row = try #require(bot.messages.first { $0.role == .user })
    #expect(row.metadata[QuickAckKey.sentence] == ackLine && row.metadata[QuickAckKey.forwarded] == "1")
    #expect(bridge.acks.count == 1)
    let body = try #require(bridge.acks.first)
    #expect((body["before"] as? [Any])?.count ?? 0 <= 3)
    #expect(body["status"] as? String == "starting")
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aLateSentenceDoesNotChangeTheSentMessage() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.ackDelay = .seconds(2)
    let (store, bot) = try ackStore(bridge)
    store.forwardWait = .milliseconds(50)
    #expect(store.send(text: "add the homebrew step"))
    try await waitUntil { !ackPosts(bridge).isEmpty }
    #expect(!(ackPosts(bridge)[0].text.contains("quick acknowledgement")))
    let row = try #require(bot.messages.first { $0.role == .user })
    try await waitUntil { row.metadata[QuickAckKey.sentence] == ackLine }
    #expect(row.metadata[QuickAckKey.forwarded] == nil)
    #expect(ackPosts(bridge).count == 1)
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aBurstAsksOnce() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, _) = try ackStore(bridge)
    #expect(store.send(text: "add the homebrew step"))
    #expect(store.send(text: "after signing"))
    #expect(store.send(text: "and update the readme"))
    try await waitUntil { !ackPosts(bridge).isEmpty }
    #expect(bridge.acks.count == 1)
    #expect(bridge.acks[0]["text"] as? String == "add the homebrew step\nafter signing\nand update the readme")
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func trivialMessagesAreNotAcknowledged() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, _) = try ackStore(bridge)
    #expect(store.send(text: "thanks"))
    try await waitUntil { !ackPosts(bridge).isEmpty }
    #expect(bridge.acks.isEmpty)
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aFailedAcknowledgementIsSilent() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.ackStatus = 500
    let (store, bot) = try ackStore(bridge)
    #expect(store.send(text: "add the homebrew step"))
    try await waitUntil { !ackPosts(bridge).isEmpty }
    #expect(!ackPosts(bridge)[0].text.contains("quick acknowledgement"))
    #expect(store.errorMessage == nil && store.modalErrorMessage == nil)
    #expect(!bot.messages.contains { $0.role == .system })
    try await waitUntil { store.runningTurns.isEmpty }
}

@Test @MainActor func aServerWithoutTheSentenceDoesNotHoldTheMessageBack() async throws {
    for failure in [404, 500] {
        let bridge = HandoffBridge()
        bridge.agentState = "idle"
        let (store, _) = try ackStore(bridge)
        bridge.ackStatus = failure
        store.forwardWait = .seconds(5)
        let started = ContinuousClock.now
        #expect(store.send(text: "add the homebrew step"))
        try await waitUntil { !ackPosts(bridge).isEmpty }
        #expect(ContinuousClock.now - started < .seconds(3), "status \(failure)")
        #expect(!ackPosts(bridge)[0].text.contains("quick acknowledgement"))
        try await waitUntil { store.runningTurns.isEmpty }
    }
}

@Test @MainActor func aFoldedBurstDropsAStaleSentenceWhenTheNewOneFails() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "working"
    bridge.holds = { $0.hasSuffix("First question") }
    let (store, bot) = try ackStore(bridge)
    store.burstQuiet = .zero
    #expect(store.send(text: "First question"))
    try await waitUntil(timeout: .seconds(5)) { store.turn(in: bot) != nil && ackPosts(bridge).count == 1 }
    store.burstQuiet = .milliseconds(50)
    #expect(store.send(text: "Second thing please"))
    let second = try #require(bot.messages.last { $0.role == .user })
    try await waitUntil(timeout: .seconds(5)) { second.metadata[QuickAckKey.forwarded] == "1" }
    bridge.ackStatus = 500
    #expect(store.send(text: "and one more thing"))
    try await waitUntil(timeout: .seconds(5)) { second.content == "Second thing please\nand one more thing" }
    try await waitUntil(timeout: .seconds(5)) { second.metadata[QuickAckKey.forwarded] == nil }
    #expect(second.metadata[QuickAckKey.sentence] == ackLine)
    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    try await waitUntil(timeout: .seconds(10)) { store.runningTurns.isEmpty && ackPosts(bridge).count == 2 }
    #expect(!ackPosts(bridge)[1].text.contains("quick acknowledgement"))
}

@Test @MainActor func aQueuedMessageCarriesTheSentenceWhenItStarts() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "working"
    bridge.holds = { $0.hasSuffix("First question") }
    let (store, bot) = try ackStore(bridge)
    store.burstQuiet = .zero
    #expect(store.send(text: "First question"))
    try await waitUntil(timeout: .seconds(5)) { store.turn(in: bot) != nil && ackPosts(bridge).count == 1 }
    store.burstQuiet = .milliseconds(50)
    #expect(store.send(text: "Second thing please"))
    let second = try #require(bot.messages.last { $0.role == .user })
    try await waitUntil(timeout: .seconds(5)) { second.metadata[QuickAckKey.forwarded] == "1" }
    #expect(bridge.acks.count == 1 && bridge.acks[0]["status"] as? String == "queued")
    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    try await waitUntil(timeout: .seconds(10)) { store.runningTurns.isEmpty && ackPosts(bridge).count == 2 }
    #expect(ackPosts(bridge)[1].text.hasSuffix(QuickAckCopy.forward(ackLine)))
}

// MARK: - The status line and the sentence under the message

@Test @MainActor func statusLineFollowsTheMessage() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Ada", backend: .herdr); store.bots = [bot]
    let start = Date(timeIntervalSince1970: 1_000_000)
    let user = ChatMessage(role: .user, content: "go", createdAt: start)
    bot.messages = [user]
    let at = { (seconds: TimeInterval) in start.addingTimeInterval(seconds) }
    let elapsed = { (seconds: TimeInterval) in " · " + ActivityCopy.duration(seconds) }

    user.metadata[QuickAckKey.held] = "1"
    #expect(store.deliveryStatusLine(for: user, now: at(0)) == "Preparing to send" + elapsed(0))
    user.metadata[QuickAckKey.held] = nil
    #expect(store.deliveryStatusLine(for: user, now: at(5)) == nil, "an idle row looks as it always did")

    let reply = ChatMessage(role: .assistant, content: "", isStreaming: true, metadata: [TurnKey.forUser: user.id.uuidString])
    bot.messages = [user, reply]
    let turn = ConversationTurn(conversation: bot, botID: bot.id, assistant: reply, groupRun: nil)
    store.runningTurns[turn.token] = turn
    #expect(store.deliveryStatusLine(for: user, now: at(2)) == "Sending" + elapsed(2))
    reply.deliveryReceipt = .init(server: "workspace", turn: .init(core: "core", address: "t1", createdMs: 1, after: 0, launched: false), text: user.content)
    #expect(store.deliveryStatusLine(for: user, now: at(2)) == "Accepted by workspace" + elapsed(2))
    reply.content = "Sure"
    #expect(store.deliveryStatusLine(for: user, now: at(3)) == nil, "the reply has begun")
    reply.content = ""; reply.isStreaming = false; reply.turnState = .finished
    #expect(store.deliveryStatusLine(for: user, now: at(3)) == nil, "the reply has finished")

    let streaming = ChatMessage(role: .assistant, content: "working", isStreaming: true)
    bot.messages = [streaming, user]
    for (state, caption) in [("sent", "Sending to the current answer…"), ("queued", "Accepted · delivery unconfirmed"),
                             ("failed", "Not delivered"), ("uncertain", "Delivery unconfirmed. Check the chat before sending again."),
                             ("server", "Sent into the bot's current task"), ("delivered", "Delivered")] {
        user.metadata[SteerKey.steer] = state
        #expect(SteerCopy.caption(user) == caption)
        #expect(store.deliveryStatusLine(for: user, now: at(4)) == nil, "the steer caption owns delivery status")
    }
    user.metadata[SteerKey.steer] = nil

    bot.messages = [user]
    user.metadata[TurnWaitCopy.key] = "waiting"
    #expect(store.deliveryStatusLine(for: user, now: at(3)) == "Queued · starts after its current step" + elapsed(3))
    user.metadata[TurnWaitCopy.busyCore] = "1"
    user.metadata[TurnWaitCopy.turnStarted] = String(start.timeIntervalSince1970)
    #expect(store.deliveryStatusLine(for: user, now: at(3)) == "Waiting for Ada to finish what it's doing" + elapsed(3))
    user.metadata[TurnWaitCopy.busyCore] = nil

    // Not a direct Herdr chat message.
    bot.messages = [ChatMessage(role: .assistant, content: "x"), user]
    let other = ChatMessage(role: .assistant, content: "held", metadata: [QuickAckKey.held: "1"])
    bot.messages.append(other)
    #expect(store.deliveryStatusLine(for: other, now: at(1)) == nil)
    user.metadata[GoalKey.attempt] = UUID().uuidString
    #expect(store.deliveryStatusLine(for: user, now: at(3)) == nil)
}

@Test @MainActor func oldQuickAckMetadataCannotShowAnAssuranceAfterReopening() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Ada", backend: .herdr); store.bots = [bot]
    let saved = ChatMessage(role: .user, content: "add the step", metadata: [
        SteerKey.steer: "failed", SteerKey.failedRecipient: bot.id.uuidString, TurnWaitCopy.key: "waiting",
        QuickAckKey.sentence: ackLine, QuickAckKey.forwarded: "1"
    ])
    let user = try JSONDecoder().decode(ChatMessage.self, from: JSONEncoder().encode(saved))
    bot.messages = [user]
    let host = NSHostingView(rootView: MessageView(message: user).environmentObject(store).defaultAppStorage(store.defaults)
        .environment(\.colorScheme, .dark).frame(width: 640, height: 160))
    let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 160), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false; window.contentView = host; host.frame = window.contentLayoutRect
    let rendered = try await mountedText(host)
    window.contentView = nil; window.close()
    #expect(rendered.contains("add the step"), "Rendered: \(rendered)")
    let normalizedRendered = rendered.replacingOccurrences(of: "\u{2019}", with: "'")
    let normalizedNotSent = TurnKey.notSentLabel.replacingOccurrences(of: "\u{2019}", with: "'")
    #expect(normalizedRendered.contains(normalizedNotSent), "Rendered: \(rendered)")
    #expect(rendered.contains(SteerCopy.sendAsNext), "Rendered: \(rendered)")
    #expect(!rendered.contains("Homebrew"), "Rendered: \(rendered)")
    #expect(!rendered.contains("Queued"), "Rendered: \(rendered)")
}

// MARK: - Wave: size, Stop, restore

@Test @MainActor func aMessageThatOnlyFitsWithoutTheSentenceIsCheckedWithIt() throws {
    let bridge = HandoffBridge()
    let (store, bot) = try ackStore(bridge)
    #expect(store.sentenceFits(ackLine, rows: [ChatMessage(role: .user, content: "short")], bot: bot))
    let edge = ChatMessage(role: .user, content: String(repeating: "y", count: HerdrClient.messageBytes - 50))
    #expect((try? store.checkHerdrDraft(edge.modelText, attachments: [], bot: bot)) != nil)
    #expect(!store.sentenceFits(ackLine, rows: [edge], bot: bot))
}

@Test @MainActor func stopWhileTheSentenceIsAwaitedKeepsTheLinesUnsent() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.ackDelay = .seconds(2)
    let (store, bot) = try ackStore(bridge)
    store.forwardWait = .seconds(5)
    #expect(store.send(text: "add the homebrew step"))
    try await waitUntil { store.turns.pendingFlushes[bot.id] != nil }
    store.stop(bot)
    #expect(store.turns.pendingFlushes[bot.id] == nil)
    let row = try #require(bot.messages.first { $0.role == .user })
    #expect(row.metadata[SteerKey.steer] == "failed" && row.metadata[QuickAckKey.held] == nil)
    #expect(bot.messages.contains { $0.role == .system && $0.content == TurnWaitCopy.notSent })
    try await Task.sleep(for: .milliseconds(300))
    #expect(ackPosts(bridge).isEmpty)
}

@Test @MainActor func stopWhileLinesAreHeldKeepsThemUnsent() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try ackStore(bridge)
    store.burstQuiet = .seconds(60)
    #expect(store.send(text: "one") && store.send(text: "two"))
    store.stop(bot)
    #expect(store.turns.bursts[bot.id] == nil)
    let row = try #require(bot.messages.first { $0.role == .user })
    #expect(row.content == "one\ntwo" && row.metadata[SteerKey.steer] == "failed")
    #expect(ackPosts(bridge).isEmpty)
}

@Test @MainActor func restoredHeldLinesAreUnsentNotResent() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try ackStore(bridge)
    store.burstQuiet = .seconds(60)
    #expect(store.send(text: "one") && store.send(text: "two"))
    store.turns.bursts.removeValue(forKey: bot.id)?.timer?.cancel()
    store.keepHeldRowsUnsentAfterRestore()
    let row = try #require(bot.messages.first { $0.role == .user })
    #expect(row.metadata[QuickAckKey.held] == nil && row.metadata[SteerKey.steer] == "failed" && row.content == "one\ntwo")
    try await Task.sleep(for: .milliseconds(200))
    #expect(ackPosts(bridge).isEmpty)
}

@Test func forwardWaitIsTightenedTo1200ms() {
    #expect(QuickAck.forwardWait == .milliseconds(1200))
}

@Test @MainActor func aSteeredBurstDispatchesImmediatelyAndAttachesQuickAckAsynchronously() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "working"
    bridge.codexSteer = true
    bridge.holds = { $0.hasSuffix("First question") }
    let (store, bot) = try ackStore(bridge)
    store.burstQuiet = .zero
    #expect(store.send(text: "First question"))
    try await waitUntil(timeout: .seconds(5)) { store.turn(in: bot)?.steerAvailable == true && ackPosts(bridge).count == 1 }

    bridge.ackDelay = .milliseconds(400)
    store.forwardWait = .seconds(5)
    store.burstQuiet = .milliseconds(50)
    let started = ContinuousClock.now
    #expect(store.send(text: "Also check the build script"))
    try await waitUntil(timeout: .seconds(5)) { bridge.sent.contains { $0.route == "steer" } }
    #expect(ContinuousClock.now - started < .milliseconds(350), "steer must not block on ack or forwardWait")
    #expect(store.turns.pendingFlushes[bot.id] == nil)
    let steered = try #require(bot.messages.last { $0.role == .user })
    #expect(steered.metadata[QuickAckKey.forwarded] == nil)
    try await waitUntil(timeout: .seconds(5)) { steered.metadata[QuickAckKey.sentence] == ackLine }
    #expect(steered.metadata[QuickAckKey.forwarded] == nil)

    bridge.liveNames.forEach { bridge.setState("idle", for: $0) }
    bridge.release("Done.")
    try await waitUntil(timeout: .seconds(10)) { store.runningTurns.isEmpty }

    // Once the turn has settled, a late quick-ack for a steered row is not attached.
    let late = ChatMessage(role: .user, content: "too late", metadata: [SteerKey.steer: "delivered"])
    bot.messages.append(late)
    store.storeAcknowledgement(ackLine, on: late, bot: bot)
    #expect(late.metadata[QuickAckKey.sentence] == nil)
}
