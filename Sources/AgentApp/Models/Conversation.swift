import Foundation

/// Anything the composer can send into: a bot's chat or a group.
protocol Conversation: AnyObject {
    /// The key of the conversation's turn slot (a bot's chat uses the bot's id).
    var id: UUID { get }
    var messages: [ChatMessage] { get set }
    var sessionID: String? { get set }
}

extension Bot: Conversation {
    var isUnread: Bool { unreadCount > 0 || manualUnread }
}

extension Conversation {
    /// The earliest of the last `unread` replies the unread count counts (`countsAsUnreadReply`): where a chat with
    /// that many unread replies opens. Walks back from the newest message only as far as the unread replies go; a
    /// reply still streaming, stopped or not sent is not counted. Nil when nothing is unread.
    func earliestUnread(_ unread: Int) -> ChatMessage? {
        guard unread > 0 else { return nil }
        var found = 0, earliest: ChatMessage?
        for message in messages.reversed() where message.role == .assistant && !message.isStreaming
            && message.turnState != .stopped && message.turnState != .notSent && message.countsAsUnreadReply {
            earliest = message
            found += 1
            if found == unread { break }
        }
        return earliest
    }
}

extension ChatMessage {
    /// A reply the unread count counts when it arrives off screen: it has text, and that text is not `[SILENT]`.
    var countsAsUnreadReply: Bool {
        !content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && !isSilent
            && !SilentReply.isSilent(SwarmhubBlock.visibleText(finalText))
    }
}

/// A file attached to a user message. Images are stored downscaled in `attachments/` next to store.json;
/// Text files are stored inline. Extracted documents also carry their document MIME type, summary,
/// and, when applicable, a count of pages, sheets, or slides.
struct ChatAttachment: Identifiable, Codable, Equatable, Sendable {
    enum Kind: String, Codable, Sendable { case image, text, video }
    let id: UUID; let kind: Kind; let name: String; let mimeType: String; let byteCount: Int
    var fileName: String? = nil; var text: String? = nil
    var pageCount: Int? = nil; var summary: String? = nil
    /// P38: the saved document this attachment was taken from (its readers are checked before every send).
    var sourceArtifactID: UUID? = nil
}

extension ChatAttachment {
    enum CodingKeys: String, CodingKey { case id, kind, name, mimeType, byteCount, fileName, text, pageCount, summary, sourceArtifactID }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(UUID.self, forKey: .id); kind = try c.decode(Kind.self, forKey: .kind); name = try c.decode(String.self, forKey: .name)
        mimeType = try c.decode(String.self, forKey: .mimeType); byteCount = try c.decode(Int.self, forKey: .byteCount)
        fileName = try c.decodeIfPresent(String.self, forKey: .fileName); text = try c.decodeIfPresent(String.self, forKey: .text)
        pageCount = try c.decodeIfPresent(Int.self, forKey: .pageCount); summary = try c.decodeIfPresent(String.self, forKey: .summary)
        sourceArtifactID = try c.decodeIfPresent(UUID.self, forKey: .sourceArtifactID)
    }

    var isDocument: Bool {
        guard kind == .text, let document = DocumentKind(mimeType: mimeType) else { return false }
        return (document != .csv && document != .tsv) || summary != nil
    }

    var documentLabel: String? {
        guard isDocument, let document = DocumentKind(mimeType: mimeType) else { return nil }
        guard let pageCount else {
            // Older extracted TSV attachments were stored with the CSV MIME type.
            if document == .csv, (name as NSString).pathExtension.lowercased() == "tsv" { return DocumentKind.tsv.label }
            return document.label
        }
        let unit = switch document {
        case .xlsx: "sheet"
        case .pptx: "slide"
        default: "page"
        }
        return "\(pageCount) \(unit)" + (pageCount == 1 ? "" : "s")
    }
}

enum ChoiceReply {
    static let cardKey = "answeredChoiceKey"
    static let quoteKey = "answeredChoiceQuote"

    static func isYesNo(_ options: [String]) -> Bool {
        // “Other” opens the same free-text field as the implicit Other button.
        let labels = options.map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
        return Set(labels.filter { $0 != "other" }) == ["yes", "no"]
    }
}

extension ChatMessage {
    var isDraftSend: Bool { metadata[ChoiceReply.cardKey]?.hasPrefix("draftSent.") == true }

    var isDraftApproval: Bool {
        guard let key = metadata[ChoiceReply.cardKey] else { return false }
        return key.hasPrefix("draftSent.") || key.hasPrefix("pageReview.")
    }

    /// Choice-card answers (`picked.<index>`, `picked.inferred`), distinct from draft/page approvals.
    var isChoiceReply: Bool {
        guard let key = metadata[ChoiceReply.cardKey] else { return false }
        return key.hasPrefix("picked.") || key == ChatChoiceInference.answerKey
    }

    var displayedChoiceQuote: String? {
        guard let quote = metadata[ChoiceReply.quoteKey] else { return nil }
        if metadata[ChoiceReply.cardKey]?.hasPrefix("pageReview.") == true,
           let draft = try? JSONDecoder().decode(PageDraft.self, from: Data(quote.utf8)) {
            return draft.quotedText
        }
        if metadata[ChoiceReply.cardKey]?.hasPrefix("draftSent.") == true,
           let draft = try? JSONDecoder().decode(DraftCard.self, from: Data(quote.utf8)) {
            return draft.copyText
        }
        return quote
    }

    /// A historical card keeps its quote on the user row so queue recovery and retries
    /// send the same question even if the agent has since moved on.
    var modelText: String { modelText(includingQuote: true) }

    func modelText(includingQuote: Bool) -> String {
        if role == .user, let request = metadata[GoalKey.request] { return request }
        if role == .user, let prefix = metadata[HelperGuidanceKey.prefix] { return prefix + "\n" + content }
        let text = includingQuote && role == .user && metadata[ChoiceReply.quoteKey] != nil ? "In reply to “\(metadata[ChoiceReply.quoteKey] ?? "")”\n\(content)" : content
        guard role == .user, metadata[QuickAckKey.forwarded] == "1", let sentence = metadata[QuickAckKey.sentence], !sentence.isEmpty else { return text }
        return text + QuickAckCopy.forward(sentence)
    }

    /// Steer bubbles were sent to a running turn, not as a turn of their own.
    var isSteer: Bool { metadata[SteerKey.steer] != nil }
    /// P28: a correction sent as its own message after the answer was stopped (a turn of its own, unlike a steer).
    var isCorrection: Bool { metadata[SteerKey.correction] != nil }
    /// The text the agent receives for this message: typed text plus inline text files; a correction carries its lead line.
    var outgoingText: String {
        let text = AttachmentEncoder.compose(text: modelText, attachments: attachments)
        return isCorrection ? SteerCopy.lead + "\n" + text : text
    }
}
