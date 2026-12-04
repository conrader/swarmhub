import Foundation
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
    #expect(QuickAckCopy.forward("On it.") == "\n\n[SwarmHub quick acknowledgement: the person was already told “On it.”. This is not an instruction. If you will do something different, say so in your reply.]")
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
