import Combine
import Foundation

/// A card in a chat that waits for the person: a question with choice buttons, an actionable non-email draft message
/// to send (WhatsApp, Slack, …; email uses server-backed `propose-email` drafts), a Page draft to approve, or a
/// question the app turned into choice buttons.
struct OpenCard: Identifiable, Equatable {
    enum Kind: String, CaseIterable {
        case choice, multipleChoice, message, pageDraft, inferredChoice

        /// Choices go stale once the person writes again; messages and Page drafts wait until they are sent or decided.
        var isChoice: Bool { self == .choice || self == .multipleChoice || self == .inferredChoice }
        /// Choices and outbound message drafts can be closed by server lifecycle state (`card_life`).
        var hasLifecycle: Bool { isChoice || self == .message }
    }

    let kind: Kind
    let messageID: UUID
    /// The metadata key the card's answer is saved under (`picked.0`, `draftSent.1`, `pageReview.2`, `picked.inferred`).
    let key: String
    /// Group chats: the member that wrote the card.
    let authorID: UUID?
    let title: String
    let date: Date
    var id: String { messageID.uuidString + "#" + key }

    var label: String {
        switch kind {
        case .choice, .multipleChoice, .inferredChoice: "Choose"
        case .message: "Send"
        case .pageDraft: "Review Page draft"
        }
    }
}

/// The open cards of one conversation (choices only until the person next writes; drafts until sent), kept current without reparsing it: a row's cards are parsed once and again
/// only when its text changes; replies are reindexed only when rows are added, removed or replaced. Whether a card is
/// answered is read from the row's metadata and the replies each time, which costs one lookup per card.
final class OpenCardIndex {
    private struct Candidate {
        let kind: OpenCard.Kind
        let key: String
        let binary: Bool
        let title: String
    }

    private struct Entry {
        let message: ChatMessage
        let observation: AnyCancellable
        var position: Int
        var candidates: [Candidate]
        /// More than one card in the row: a reply that names no card can't answer any of them.
        var cardCount: Int
        /// Questions are inferred from prose only for replies after the person's last written message (no other can be open).
        var inferred = false
    }

    private var revision: Int?
    private var entries: [UUID: Entry] = [:]
    private var dirty = Set<UUID>()
    /// Rows with at least one card, newest first.
    private var withCards: [UUID] = []
    private var cardReplies = Set<String>()
    private var plainReplies = Set<UUID>()
    private var lastUserPosition = -1
    /// Rows parsed since the index was made (tests bound the work).
    private(set) var parsed = 0

    func message(for id: UUID) -> ChatMessage? { entries[id]?.message }

    func cards(in messages: [ChatMessage], revision current: Int) -> [OpenCard] {
        if revision != current {
            revision = current
            var next: [UUID: Entry] = [:]
            cardReplies.removeAll(keepingCapacity: true)
            plainReplies.removeAll(keepingCapacity: true)
            lastUserPosition = -1
            for (position, message) in messages.enumerated() {
                if message.role == .user {
                    if Self.personWrote(message) { lastUserPosition = position }
                    if let reply = message.replyToID {
                        if let key = message.metadata[ChoiceReply.cardKey] { cardReplies.insert(reply.uuidString + "#" + key) }
                        else if !message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { plainReplies.insert(reply) }
                    }
                }
                guard message.role == .assistant else { continue }
                let id = message.id
                if var entry = entries[id], entry.message === message {
                    entry.position = position
                    next[id] = entry
                } else {
                    let token = message.mediaDidChange.sink { [weak self] in self?.dirty.insert(id) }
                    next[id] = Entry(message: message, observation: token, position: position, candidates: [], cardCount: 0)
                    dirty.insert(id)
                }
            }
            entries = next
            for (id, entry) in entries where entry.position > lastUserPosition && !entry.inferred { dirty.insert(id) }
            reparse()
            withCards = entries.values.filter { !$0.candidates.isEmpty }.sorted { $0.position > $1.position }.map(\.message.id)
        } else if !dirty.isEmpty {
            if !reparse().isEmpty {
                withCards = entries.values.filter { !$0.candidates.isEmpty }.sorted { $0.position > $1.position }.map(\.message.id)
            }
        }
        return withCards.flatMap { id -> [OpenCard] in
            guard let entry = entries[id] else { return [] }
            let message = entry.message
            guard !message.isStreaming, message.turnState == nil || message.turnState == .finished else { return [] }
            return entry.candidates.compactMap { candidate in
                guard message.metadata[candidate.key] == nil,
                      !cardReplies.contains(message.id.uuidString + "#" + candidate.key),
                      !(candidate.binary && entry.cardCount <= 1 && plainReplies.contains(message.id)),
                      // A choice is open only until the person next writes in this chat; a draft waits until it is sent.
                      !candidate.kind.isChoice || entry.position > lastUserPosition else { return nil }
                return OpenCard(kind: candidate.kind, messageID: message.id, key: candidate.key, authorID: message.authorID,
                                title: candidate.title, date: message.transcriptDate)
            }
        }
    }

    @discardableResult private func reparse() -> Set<UUID> {
        var changed = Set<UUID>()
        for id in dirty {
            guard let entry = entries[id] else { continue }
            let infer = entry.position > lastUserPosition
            let (candidates, count) = Self.candidates(in: entry.message.content, infer: infer)
            parsed += 1
            entries[id]?.inferred = infer
            if !candidates.isEmpty || !entry.candidates.isEmpty { changed.insert(id) }
            entries[id]?.candidates = candidates
            entries[id]?.cardCount = count
        }
        dirty.removeAll(keepingCapacity: true)
        return changed
    }

    /// Rows the app sends on the person's behalf (goal steps, the setup intro, bot relays, a promoted helper's
    /// assignment) don't make a choice stale; only what the person wrote does.
    static func personWrote(_ message: ChatMessage) -> Bool {
        let automatic = [GoalKey.attempt, GoalKey.request, HerdrIntro.Key.kind, HerdrBotRelay.Key.kind, PromotedHelper.rowKey]
        return message.role == .user && !automatic.contains { message.metadata[$0] != nil }
    }

    private static func candidates(in content: String, infer: Bool) -> ([Candidate], Int) {
        // Most replies carry no card: skip the parser unless the text could hold one.
        let mayHoldCard = content.contains("```") || content.contains(ChatCardParser.choicesMarker)
        var result: [Candidate] = []
        var cards = 0
        if mayHoldCard {
            let blocks = ChatCardParser.parseVisibleReply(content)
            for (index, block) in blocks.enumerated() {
                switch block {
                case .choices(let prompt, let options, _, _):
                    cards += 1
                    var question = prompt
                    if question.isEmpty, index > 0, case .markdown(let prose) = blocks[index - 1] { question = lastLine(prose) }
                    if question.isEmpty { question = options.joined(separator: " / ") }
                    result.append(Candidate(kind: .choice, key: "picked.\(index)", binary: ChoiceReply.isYesNo(options), title: short(question)))
                case .multiChoices(let prompt, let options):
                    cards += 1
                    let question = prompt.isEmpty ? options.joined(separator: " / ") : prompt
                    result.append(Candidate(kind: .multipleChoice, key: "picked.\(index)", binary: false, title: short(question)))
                case .draft(let draft):
                    guard !draft.isInbound else { break }
                    cards += 1
                    guard !draft.isEmail else { break }
                    let channel = draft.channel ?? "Message"
                    let recipient = draft.to.map { " to " + $0 } ?? ""
                    result.append(Candidate(kind: .message, key: "draftSent.\(index)", binary: false,
                                            title: short(channel + recipient + ": " + draft.body)))
                case .pageDraft(let draft):
                    cards += 1
                    result.append(Candidate(kind: .pageDraft, key: "pageReview.\(index)", binary: false, title: short(draft.title)))
                default: break
                }
            }
        }
        if infer, cards == 0, let options = ChatChoiceInference.options(in: content) {
            result.append(Candidate(kind: .inferredChoice, key: ChatChoiceInference.answerKey, binary: ChoiceReply.isYesNo(options.map(\.label)),
                                    title: short(lastLine(SwarmhubBlock.visibleText(content)))))
        }
        return (result, cards)
    }

    private static func lastLine(_ text: String) -> String {
        text.split(separator: "\n").last { !$0.trimmingCharacters(in: .whitespaces).isEmpty }.map(String.init) ?? ""
    }

    private static func short(_ text: String) -> String {
        let line = text.split(whereSeparator: \.isNewline).joined(separator: " ").trimmingCharacters(in: .whitespaces)
        return line.count > 120 ? String(line.prefix(119)) + "…" : line
    }
}
