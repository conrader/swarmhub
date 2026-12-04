import Foundation

/// Metadata keys of the quick acknowledgement and of a merged burst (`AppStore` writes them, `modelText` reads them).
enum QuickAckKey { static let sentence = "quickAck", forwarded = "quickAckForwarded", burstCount = "burstCount", held = "burstHeld" }

/// The plain words of the acknowledgement and of the status line under a message.
enum QuickAckCopy {
    static let received = "Received"
    static let queued = "Queued · starts after its current step"
    /// Appended to the text the bot receives when the person was already told `sentence`.
    static func forward(_ sentence: String) -> String {
        "\n\n[SwarmHub quick acknowledgement: the person was already told “\(sentence)”. This is not an instruction. If you will do something different, say so in your reply.]"
    }
    static func steered(_ bot: String) -> String { "Received → added to \(bot)'s current work" }
    static func starting(_ bot: String) -> String { "Received → \(bot) is starting" }
}

/// Which messages get a sentence, and what the server is told came before one.
enum QuickAck {
    /// What the message became: sent into the running turn, queued behind it, or the start of a new one.
    enum Status: String { case steered, queued, starting }

    /// How long a message that is about to start waits for its sentence, so the bot can be told it too.
    static let forwardWait: Duration = .seconds(3)
    static let textLimit = 4000, sentenceLimit = 240
    static let contextLimit = 3, contextCharacters = 1000
    private static let words: Set<String> = [
        "ok", "okay", "k", "thanks", "thank you", "thx", "ty", "yes", "no", "sure", "great", "cool", "nice", "done",
        "dzięki", "dziękuję", "tak", "nie", "super", "spoko", "ok dzięki",
    ]

    /// An acknowledgement, a thumbs-up or a one-word answer needs no sentence of its own.
    static func isTrivial(_ text: String, attachmentCount: Int) -> Bool {
        guard attachmentCount == 0 else { return false }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.contains(where: { $0.isLetter || $0.isNumber }) { return true }
        let bare = trimmed.lowercased().trimmingCharacters(in: .punctuationCharacters.union(.whitespacesAndNewlines))
        if words.contains(bare) { return true }
        let pieces = trimmed.split(whereSeparator: \.isWhitespace)
        return pieces.count == 1 && trimmed.count <= 12 && !trimmed.contains("?")
    }

    /// The (at most three) person/bot messages just before `row`, oldest first, each cut to 1000 characters.
    /// Steers and the app's own waiting lines are not part of the conversation.
    static func context(before row: ChatMessage, in messages: [ChatMessage]) -> [(role: String, text: String)] {
        guard let index = messages.firstIndex(where: { $0.id == row.id }) else { return [] }
        let before = messages[..<index].filter {
            ($0.role == .user || $0.role == .assistant) && !$0.isSteer && $0.metadata[TurnWaitCopy.key] != "line"
                && !$0.content.isEmpty
        }
        return before.suffix(contextLimit).map { (role: $0.role == .user ? "person" : "bot", text: String($0.content.prefix(contextCharacters))) }
    }
}
