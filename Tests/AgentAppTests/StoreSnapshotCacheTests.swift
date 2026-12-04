import Foundation
import Testing
@testable import AgentApp

// Audit #1 follow-up: each message keeps its last value snapshot until one of its saved fields changes, so the
// main-thread copy before a background save only copies what changed. A field that changes without dropping the
// cached snapshot would be silently lost from store.json; these tests catch that.

private func json(_ value: some Encodable) throws -> Data {
    let encoder = JSONEncoder(); encoder.outputFormatting = .sortedKeys
    return try encoder.encode(value)
}

/// One mutation per saved field. A new saved field must be added here (the coverage test fails until it is).
@MainActor private let mutations: [String: (ChatMessage, inout SystemRandomNumberGenerator) -> Void] = [
    "content": { m, r in m.content += "x\(Int.random(in: 0...9, using: &r))" },
    "continuedAt": { m, r in m.continuedAt = Date(timeIntervalSince1970: .random(in: 0...1e9, using: &r)) },
    "presentation": { m, _ in m.presentation = m.presentation == .text ? .text : .text },
    "metadata": { m, r in m.metadata["k\(Int.random(in: 0...3, using: &r))"] = UUID().uuidString },
    "reactions": { m, _ in m.reactions.append("👍") },
    "replyToID": { m, _ in m.replyToID = UUID() },
    "attachments": { m, _ in m.attachments.append(ChatAttachment(id: UUID(), kind: .text, name: "a.txt", mimeType: "text/plain", byteCount: 1)) },
    "authorID": { m, _ in m.authorID = UUID() },
    "turnState": { m, _ in m.turnState = m.turnState == .finished ? .incomplete : .finished },
    "activity": { m, r in var a = m.activity ?? ToolActivity(); a.total += Int.random(in: 1...5, using: &r); m.activity = a },
    "runSummary": { m, r in m.runSummary = RunSummary(model: "m", seconds: 1, tools: Int.random(in: 0...99, using: &r)) },
    "publishedResults": { m, _ in m.publishedResults = HerdrReplyResults(serverID: UUID().uuidString, items: []) },
    "deliveryReceipt": { m, _ in m.deliveryReceipt = try? JSONDecoder().decode(HerdrDeliveryReceipt.self, from: Data(#"{"server":"s","core":"c","address":"a","createdMs":1,"after":\#(Int.random(in: 1...999)),"taskDigest":"AA=="}"#.utf8)) },
    "commandReview": { m, _ in m.commandReview = HerdrClient.Approval.Reviewer(model: "r\(Int.random(in: 0...9))", assessment: nil) },
]

@Test @MainActor func everySavedMessageFieldHasAMutationInTheseTests() {
    let fixed: Set<String> = ["id", "role", "createdAt"]   // `let`: never change after init
    let saved = Set(ChatMessage.CodingKeys.allCases.map(\.stringValue)).subtracting(fixed)
    #expect(saved == Set(mutations.keys))
}

@Test @MainActor func eachFieldChangeDropsTheCachedSnapshot() throws {
    var random = SystemRandomNumberGenerator()
    for (field, mutate) in mutations.sorted(by: { $0.key < $1.key }) {
        let message = ChatMessage(role: .assistant, content: "hi", metadata: ["k0": "v"])
        _ = message.saved                                 // cache it
        mutate(message, &random)
        #expect(try json(message.saved) == json(ChatMessage.Saved(message)), "\(field) changed without dropping the cache")
    }
}

@Test @MainActor func randomMutationsKeepTheCachedStoreEqualToAFreshOne() throws {
    let url = temporaryStore()
    try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bots = (0..<3).map { b in
        let bot = Bot(name: "B\(b)", backend: .herdr)
        bot.messages = (0..<20).map { ChatMessage(role: $0 % 2 == 0 ? .user : .assistant, content: "m\($0)") }
        return bot
    }
    let group = GroupChat(name: "G", memberIDs: bots.map(\.id), messages: (0..<10).map { ChatMessage(role: .user, content: "g\($0)") })
    store.bots = bots; store.groups = [group]
    var random = SystemRandomNumberGenerator()
    let actions = Array(mutations.values)
    for round in 0..<300 {
        let conversation: any Conversation = Bool.random(using: &random) ? bots.randomElement(using: &random)! : group
        switch Int.random(in: 0..<10, using: &random) {
        case 0: conversation.messages.append(ChatMessage(role: .assistant, content: "new \(round)"))     // insert
        case 1 where !conversation.messages.isEmpty: conversation.messages.remove(at: .random(in: 0..<conversation.messages.count, using: &random))   // delete
        case 2: conversation.messages.shuffle(using: &random)                                           // reorder
        default:
            guard let message = conversation.messages.randomElement(using: &random) else { continue }
            actions.randomElement(using: &random)!(message, &random)                                   // edit
        }
        if round % 7 == 0 { _ = store.storeSnapshot() }   // cache in between, as saves do
        let cached = try json(store.storeSnapshot())
        let fresh = try json(store.storeFile.freshSnapshot())
        #expect(cached == fresh, "round \(round)")
        if cached != fresh { break }
    }
}

@Test @MainActor func anUnchangedMessageReusesItsSnapshot() {
    let message = ChatMessage(role: .user, content: "same")
    #expect(message.saved === message.saved)
    message.content = "other"
    let next = message.saved
    #expect(next.content == "other" && next === message.saved)
}
