import Foundation

/// Why a choice card no longer waits for the person. The workspace server decides for the cards it records
/// (`HerdrWorkspace/src/bots/card_life.rs`, sent as `cards` in the history feed); for any other card, and on a
/// server older than that, the app reads the same rules from the chat (`ChoiceLifecycle.local`).
enum ChoiceClosure: Equatable {
    case answered
    case answeredInChat
    case replaced
    case outOfDate(asked: Date)
    case sessionEnded
    case withdrawn(String?)
    /// A state a newer server named that this app does not know: shown in the server's words.
    case other(String)

    func reason(now: Date) -> String {
        switch self {
        case .answered: "Answered"
        case .answeredInChat: "Answered in chat"
        case .replaced: "Replaced by a newer question"
        case .outOfDate(let asked): "Out of date (asked \(ChoiceLifecycle.ago(now.timeIntervalSince(asked))) ago)"
        case .sessionEnded: "The bot's session ended"
        case .withdrawn(let note?) where !note.trimmingCharacters(in: .whitespaces).isEmpty: "Withdrawn by the bot: \(note)"
        case .withdrawn: "Withdrawn by the bot"
        case .other(let reason): reason
        }
    }

    /// Only an out-of-date card offers to ask its question again.
    var asksAgain: Bool { if case .outOfDate = self { true } else { false } }

    /// The server's state of a card; nil while it is open.
    init?(server state: String, asked: Date, note: String?, reason: String) {
        switch state {
        case "open": return nil
        case "answered": self = .answered
        case "answered_in_chat": self = .answeredInChat
        case "replaced": self = .replaced
        case "out_of_date": self = .outOfDate(asked: asked)
        case "session_ended": self = .sessionEnded
        case "withdrawn": self = .withdrawn(note)
        default: self = .other(reason.isEmpty ? "Closed" : reason)
        }
    }
}

enum ChoiceLifecycle {
    /// A card older than this is out of date, unless its bot keeps it open (the server's `MAX_AGE_MS`).
    static let maxAge: TimeInterval = 24 * 60 * 60
    /// The server sends every open card and the cards asked in this window (`FEED_MS`): a saved "open" older than it
    /// may have closed while this Mac was away, so the chat's own rules decide again.
    static let feedWindow: TimeInterval = 3 * 24 * 60 * 60

    /// What the person sends to ask an out-of-date question again.
    static let askAgainPrefix = "Is this still relevant?"
    static func askAgainText(_ question: String) -> String { "\(askAgainPrefix) \(question)" }

    /// On the reply row: the server's state of its card `key` (`picked.3`), as "state\taskedMs\tnote\treason\tseenMs"
    /// (`seenMs`: when the feed last said so).
    static func serverKey(_ key: String) -> String { "cardState." + key }

    /// On the person's "Ask again" row: the card it asks about (not an answer, not the person moving on).
    static let askAgainKey = "askedChoiceAgain"

    static func encode(state: String, askedMs: Int64, note: String?, reason: String, seen: Date? = nil) -> String {
        let seenMs = seen.map { Int64($0.timeIntervalSince1970 * 1000) } ?? askedMs
        return [state, String(askedMs), note ?? "", reason, String(seenMs)].map { $0.replacingOccurrences(of: "\t", with: " ") }.joined(separator: "\t")
    }

    /// The state of a card the server's main bot decides before the person sees it. The app shows it greyed out with
    /// the server's reason (`ChoiceClosure.other`) until the state is `open`, and raises no alert for it meanwhile.
    static let withMainBot = "with_main_bot"

    /// The states of a card the person has nothing to decide on: the main bot has it, or it closed, perhaps by the
    /// main bot's answer before this Mac heard of the card. A state this app does not know still alerts.
    private static let settledStates: Set<String> = [
        withMainBot, "answered", "answered_in_chat", "replaced", "out_of_date", "session_ended", "withdrawn"
    ]

    /// Whether no card of a reply waits for the person, by the states saved on its row. Nil while the server has
    /// not named the state of each `choices` card.
    static func nothingToDecide(_ source: ChatMessage) -> Bool? {
        let keys = cards(in: source.content).keys
        // A draft beside them is the person's from the start.
        let others = ChatCardParser.parseVisibleReply(source.content).contains { block in
            switch block {
            case .draft, .pageDraft, .multiChoices: true
            default: false
            }
        }
        guard !keys.isEmpty, !others else { return false }
        let states = keys.map { source.metadata[serverKey($0)]?.components(separatedBy: "\t").first }
        guard !states.contains(nil) else { return nil }
        return states.allSatisfy { state in state.map { settledStates.contains($0) } ?? false }
    }

    /// Whether no card of journal reply `journal` waits for the person, by the feed that brought the reply.
    static func nothingToDecide(_ feed: [HerdrServerCard]?, bot: String, journal: Int?) -> Bool {
        guard let feed, let journal else { return false }
        let mine = feed.filter { $0.journal == journal && $0.bot.lowercased() == bot }
        return !mine.isEmpty && mine.allSatisfy { settledStates.contains($0.state) }
    }

    /// What the server last said about a card.
    enum ServerVerdict: Equatable {
        case none
        case open
        /// Open, but the feed has not said so for longer than `feedWindow`: it may have changed since.
        case staleOpen
        case closed(ChoiceClosure)
    }

    static func serverVerdict(_ source: ChatMessage, key: String, now: Date, inMemorySeen: Date? = nil) -> ServerVerdict {
        guard let saved = source.metadata[serverKey(key)] else { return .none }
        let parts = saved.components(separatedBy: "\t")
        guard parts.count >= 2, let askedMs = Int64(parts[1]) else { return .none }
        let asked = Date(timeIntervalSince1970: Double(askedMs) / 1000)
        let note = parts.count > 2 && !parts[2].isEmpty ? parts[2] : nil
        if let closure = ChoiceClosure(server: parts[0], asked: asked, note: note, reason: parts.count > 3 ? parts[3] : "") {
            return .closed(closure)
        }
        let seenMs = parts.count > 4 ? Int64(parts[4]) ?? askedMs : askedMs
        let persistedSeen = Date(timeIntervalSince1970: Double(seenMs) / 1000)
        let effectiveSeen = inMemorySeen.map { max($0, persistedSeen) } ?? persistedSeen
        return now.timeIntervalSince(effectiveSeen) > feedWindow ? .staleOpen : .open
    }

    /// "45 min", "26 h", "3 days".
    static func ago(_ seconds: TimeInterval) -> String {
        let minutes = max(1, Int(seconds / 60))
        if minutes < 60 { return "\(minutes) min" }
        if minutes < 48 * 60 { return "\(minutes / 60) h" }
        return "\(minutes / (24 * 60)) days"
    }

    /// A question as asked again: same words, any case, spacing or end punctuation (the server's `same_question`).
    static func sameQuestion(_ question: String) -> String {
        var text = question.lowercased().split(whereSeparator: \.isWhitespace).joined(separator: " ")
        while let last = text.last, "?.!: ".contains(last) { text.removeLast() }
        return text
    }

    /// Parsed cards and `choices` block indices by reply text (and by row identity + content fingerprint).
    private final class ParsedReplyCards {
        let cards: [String: Card]
        let choiceBlockIndices: [Int]
        init(cards: [String: Card], choiceBlockIndices: [Int]) {
            self.cards = cards
            self.choiceBlockIndices = choiceBlockIndices
        }
    }
    private final class RowParsedCards {
        let utf8Count: Int
        let contentHash: Int
        let content: String
        let parsed: ParsedReplyCards
        init(utf8Count: Int, contentHash: Int, content: String, parsed: ParsedReplyCards) {
            self.utf8Count = utf8Count
            self.contentHash = contentHash
            self.content = content
            self.parsed = parsed
        }
    }
    nonisolated(unsafe) private static let parsed: NSCache<NSString, ParsedReplyCards> = { let cache = NSCache<NSString, ParsedReplyCards>(); cache.countLimit = 2000; return cache }()
    nonisolated(unsafe) private static let parsedByRow: NSCache<NSUUID, RowParsedCards> = { let cache = NSCache<NSUUID, RowParsedCards>(); cache.countLimit = 2000; return cache }()
    private static let parseCountLock = NSLock()
    nonisolated(unsafe) private static var _cardParseCount = 0
    /// Number of times `parseReplyCards(in:)` executed (tests read it).
    static var cardParseCount: Int { parseCountLock.withLock { _cardParseCount } }

    /// The block index of the `ordinal`th `choices` card of a reply (the server counts its `choices` fences).
    static func key(ofCard ordinal: Int, in content: String) -> String? {
        guard ordinal >= 0, content.contains("```") || content.contains(ChatCardParser.choicesMarker) else { return nil }
        let indices = replyCards(in: content).choiceBlockIndices
        return ordinal < indices.count ? "picked.\(indices[ordinal])" : nil
    }

    /// The 0-based `choices` card ordinal for a block key (`picked.<blockIndex>`), matching `bot_cards.card`.
    static func cardOrdinal(forKey key: String, in content: String) -> Int? {
        guard key.hasPrefix("picked."), let blockIndex = Int(key.dropFirst("picked.".count)) else { return nil }
        return replyCards(in: content).choiceBlockIndices.firstIndex(of: blockIndex)
    }

    /// The block index of the `ordinal`th actionable outbound non-email `draft` card of a reply.
    static func key(ofDraft ordinal: Int, in content: String) -> String? {
        var seen = 0
        for (index, block) in ChatCardParser.parseVisibleReply(content).enumerated() {
            guard case .draft(let draft) = block, !draft.isEmail, !draft.isInbound else { continue }
            if seen == ordinal { return "draftSent.\(index)" }
            seen += 1
        }
        return nil
    }

    /// Server-reported closure for a draft card (`draftSent.<index>`), or nil while open.
    /// Drafts never close from local `answeredInChat`; only server-reported state applies.
    static func draftClosure(for source: ChatMessage, key: String) -> ChoiceClosure? {
        switch serverVerdict(source, key: key, now: Date()) {
        case .closed(let closure):
            return closure == .answeredInChat ? nil : closure
        case .open, .staleOpen, .none:
            return nil
        }
    }

    private static func draftSummary(_ draft: DraftCard) -> String {
        let channel = draft.channel?.trimmingCharacters(in: .whitespacesAndNewlines)
        let channelLabel = (channel?.isEmpty == false ? channel : nil) ?? "Message"
        let trimmedTo = draft.to?.trimmingCharacters(in: .whitespacesAndNewlines)
        let recipient = (trimmedTo?.isEmpty == false ? trimmedTo : nil).map { " to \($0)" } ?? ""
        let collapsed = draft.body.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        let preview = collapsed.count > 120 ? String(collapsed.prefix(120)) : collapsed
        return preview.isEmpty ? "\(channelLabel)\(recipient)" : "\(channelLabel)\(recipient): \(preview)"
    }

    /// The question each choice card of a reply asks, by its key.
    static func questions(in content: String) -> [String: String] { cards(in: content).mapValues(\.question) }

    struct Card: Equatable {
        let question: String
        let options: [String]
        /// The same question with the same options: a card asked again.
        func same(as other: Card) -> Bool { sameQuestion(question) == sameQuestion(other.question) && options == other.options }
    }

    /// Every choice card of a reply, by its key.
    static func cards(in content: String) -> [String: Card] {
        replyCards(in: content).cards
    }

    private static func replyCards(in content: String) -> ParsedReplyCards {
        guard content.contains("```") || content.contains(ChatCardParser.choicesMarker) else {
            return ParsedReplyCards(cards: [:], choiceBlockIndices: [])
        }
        if let hit = parsed.object(forKey: content as NSString) { return hit }
        let found = parseReplyCards(in: content)
        parsed.setObject(found, forKey: content as NSString)
        return found
    }

    private static func replyCards(for row: ChatMessage) -> ParsedReplyCards {
        let content = row.content
        guard content.contains("```") || content.contains(ChatCardParser.choicesMarker) else {
            return ParsedReplyCards(cards: [:], choiceBlockIndices: [])
        }
        let utf8Count = content.utf8.count
        let hash = content.hashValue
        let rowKey = row.id as NSUUID
        if let hit = parsedByRow.object(forKey: rowKey),
           hit.utf8Count == utf8Count,
           hit.contentHash == hash,
           hit.content == content {
            return hit.parsed
        }
        let found = replyCards(in: content)
        parsedByRow.setObject(RowParsedCards(utf8Count: utf8Count, contentHash: hash, content: content, parsed: found), forKey: rowKey)
        return found
    }

    private static func parseReplyCards(in content: String) -> ParsedReplyCards {
        parseCountLock.withLock { _cardParseCount &+= 1 }
        let blocks = ChatCardParser.parseVisibleReply(content)
        var found: [String: Card] = [:]
        var choiceBlockIndices: [Int] = []
        for (index, block) in blocks.enumerated() {
            let prompt: String, options: [String]
            switch block {
            case .choices(let text, let choices, _, _):
                choiceBlockIndices.append(index)
                (prompt, options) = (text, choices)
            case .multiChoices(let text, let choices):
                (prompt, options) = (text, choices)
            default: continue
            }
            var question = prompt
            if question.isEmpty, index > 0, case .markdown(let prose) = blocks[index - 1] { question = prose.trimmingCharacters(in: .whitespacesAndNewlines) }
            if question.isEmpty { question = "Choice \(index + 1) (\(options.joined(separator: " / ")))" }
            found["picked.\(index)"] = Card(question: question, options: options)
        }
        return ParsedReplyCards(cards: found, choiceBlockIndices: choiceBlockIndices)
    }

    /// Whether the person typed this row: not a row the app sends for them, and not any card's button (a choice, a
    /// multiple choice, a choice read from the bot's words, a draft's Send, a Page draft's decision, "Ask again",
    /// or a server-sent default). The server's rule is `card_life::typed`.
    static func personTyped(_ row: ChatMessage) -> Bool {
        let trimmed = row.content.trimmingCharacters(in: .whitespacesAndNewlines)
        return OpenCardIndex.personWrote(row) && row.metadata[ChoiceReply.cardKey] == nil
            && row.metadata[askAgainKey] == nil && row.metadata[ChoiceReply.automaticKey] == nil
            && !trimmed.isEmpty && !trimmed.hasPrefix(askAgainPrefix)
    }

    /// An older store's click on a sibling choice card of `source`, linked to `source.id` without `ChoiceReply.cardKey`.
    private static func isLegacySiblingPick(_ row: ChatMessage, of source: ChatMessage, excluding key: String) -> Bool {
        guard row.replyToID == source.id, row.metadata[ChoiceReply.cardKey] == nil else { return false }
        return source.metadata.contains { metaKey, value in
            metaKey != key && metaKey.hasPrefix("picked.") && value == row.content
        }
    }

    /// A question as both sides name it: `sameQuestion`, and a card with no question of its own by its options
    /// ("Choice 3 (Big / Small)": the app counts every block, the server only cards). The server's `question_key`.
    static func questionKey(_ question: String) -> String {
        let same = sameQuestion(question)
        guard same.hasPrefix("choice "), let open = same.range(of: " ("), same.hasSuffix(")") else { return same }
        let number = same[same.index(same.startIndex, offsetBy: 7)..<open.lowerBound]
        guard !number.isEmpty, number.allSatisfy(\.isASCII), number.allSatisfy(\.isNumber) else { return same }
        return "choice (" + same[open.upperBound...]
    }

    fileprivate static func maxCardsByJournal(from cards: [HerdrServerCard]) -> (choice: [Int: Int], draft: [Int: Int]) {
        var choice: [Int: Int] = [:]
        var draft: [Int: Int] = [:]
        for item in cards {
            if item.isDraft {
                if let prev = draft[item.journal] {
                    if item.card > prev { draft[item.journal] = item.card }
                } else {
                    draft[item.journal] = item.card
                }
            } else {
                if let prev = choice[item.journal] {
                    if item.card > prev { choice[item.journal] = item.card }
                } else {
                    choice[item.journal] = item.card
                }
            }
        }
        return (choice, draft)
    }

    /// The key of server card `card` in `row`, whose journal replies on this server are `journals`. A row of one
    /// reply holds its cards in order; a turn of several holds each reply's cards after the earlier replies' (counted
    /// from the feed), and the card found there must ask the same question with the same options, else none.
    static func key(of card: HerdrServerCard, in row: ChatMessage, journals: [Int], feed: [HerdrServerCard]) -> String? {
        let maxByJournal = journals.count > 1 ? maxCardsByJournal(from: feed) : (choice: [:], draft: [:])
        return key(of: card, in: row, journals: journals,
                   maxChoiceCardByJournal: maxByJournal.choice,
                   maxDraftCardByJournal: maxByJournal.draft)
    }

    fileprivate static func key(of card: HerdrServerCard, in row: ChatMessage, journals: [Int],
                                maxChoiceCardByJournal: [Int: Int], maxDraftCardByJournal: [Int: Int]) -> String? {
        if card.isDraft {
            var earlier = 0
            if journals.count > 1 {
                for journal in journals where journal < card.journal {
                    if let maxCard = maxDraftCardByJournal[journal] { earlier += maxCard + 1 }
                }
            }
            guard let key = key(ofDraft: earlier + card.card, in: row.content),
                  let index = Int(key.dropFirst("draftSent.".count)) else { return nil }
            let blocks = ChatCardParser.parseVisibleReply(row.content)
            guard blocks.indices.contains(index), case .draft(let shown) = blocks[index] else { return nil }
            if let json = card.options?.first,
               let serverDraft = try? JSONDecoder().decode(DraftCard.self, from: Data(json.utf8)) {
                guard shown.body == serverDraft.body && shown.channel == serverDraft.channel
                        && shown.to == serverDraft.to && shown.from == serverDraft.from else { return nil }
            } else if let question = card.question {
                guard sameQuestion(draftSummary(shown)) == sameQuestion(question) else { return nil }
            } else if journals.count > 1 {
                return nil
            }
            return key
        }
        let parsed = replyCards(for: row)
        if journals.count <= 1 {
            guard card.card >= 0, card.card < parsed.choiceBlockIndices.count else { return nil }
            return "picked.\(parsed.choiceBlockIndices[card.card])"
        }
        guard let options = card.options, let question = card.question else { return nil }
        var earlier = 0
        for journal in journals where journal < card.journal {
            if let maxCard = maxChoiceCardByJournal[journal] { earlier += maxCard + 1 }
        }
        let ordinal = earlier + card.card
        guard ordinal >= 0, ordinal < parsed.choiceBlockIndices.count else { return nil }
        let key = "picked.\(parsed.choiceBlockIndices[ordinal])"
        guard let shown = parsed.cards[key],
              shown.options == options, questionKey(shown.question) == questionKey(question) else { return nil }
        return key
    }

    /// The chat's own rules for card `key` of `source`, which sits at `position` in `messages` (the server's, read
    /// from the chat). When unsure, the card stays open:
    /// - answered by a click on it;
    /// - replaced by a later card of the same bot with the same question and options;
    /// - answered in chat as soon as the person writes to the bot after the card's reply and before the bot's next
    ///   reply, including while queued or waiting for a reply (a click on another card, "Ask again" and rows the app
    ///   sends are not writing);
    /// - out of date after a day. Sleep never closes a card: only the server says a session ended.
    static func local(_ source: ChatMessage, key: String, messages: [ChatMessage], position: Int,
                      now: Date) -> ChoiceClosure? {
        if source.metadata[key] != nil { return .answered }
        let mine = cards(in: source.content)[key]
        let fromBot = { (row: ChatMessage) in row.role == .assistant && (source.authorID == nil || row.authorID == source.authorID) }
        // In a group, only what went to the card's bot (a message naming no one goes to everyone it routes to).
        let toBot = { (row: ChatMessage) -> Bool in
            guard let author = source.authorID, let ids = row.metadata[TurnWaitCopy.recipients] else { return true }
            return ids.split(separator: ",").contains { $0 == author.uuidString }
        }
        var wrote = false, replied = false
        for row in messages.dropFirst(position + 1) {
            if row.role == .user {
                if row.replyToID == source.id, row.metadata[ChoiceReply.cardKey] == key { return .answered }
                if !replied, toBot(row), personTyped(row), !isLegacySiblingPick(row, of: source, excluding: key) {
                    wrote = true
                }
                continue
            }
            guard fromBot(row), !row.isStreaming else { continue }
            if let mine, row.content.contains("```") || row.content.contains(ChatCardParser.choicesMarker),
               cards(in: row.content).values.contains(where: { $0.same(as: mine) }) { return .replaced }
            if !replied {
                replied = true
                if wrote { return .answeredInChat }
            }
        }
        if wrote { return .answeredInChat }
        let posted = ChoiceFallback.posted(source)
        if now.timeIntervalSince(posted) >= maxAge { return .outOfDate(asked: posted) }
        return nil
    }

    /// Card `key` of `source`: a click or a typed reply in chat closes it at once, even before the server reports
    /// back; otherwise the server decides where it said something, and the chat's own rules where it did not.
    /// A card the server reports open is never shown out of date.
    static func closure(_ source: ChatMessage, key: String, messages: [ChatMessage], position: Int, now: Date, inMemorySeen: Date? = nil) -> ChoiceClosure? {
        if source.metadata[key] != nil { return .answered }
        switch serverVerdict(source, key: key, now: now, inMemorySeen: inMemorySeen) {
        case .closed(let closure): return closure
        case .open:
            let verdict = local(source, key: key, messages: messages, position: position, now: now)
            switch verdict {
            case .answered, .answeredInChat:
                return verdict
            default:
                return nil
            }
        case .staleOpen:
            let local = local(source, key: key, messages: messages, position: position, now: now)
            if case .outOfDate = local { return nil }
            return local
        case .none:
            return local(source, key: key, messages: messages, position: position, now: now)
        }
    }
}

/// One card's state in the workspace server's history feed (`card_life::feed`).
struct HerdrServerCard: Decodable, Equatable, Sendable {
    let id: Int
    let bot: String
    /// The journal id of the reply that holds the card, and its place among the reply's `choices` cards.
    let journal: Int
    let card: Int
    let state: String
    let reason: String
    var note: String? = nil
    let askedMs: Int64
    var kept: Bool? = nil
    /// What the card asks and offers, to find it in a reply row that holds several journal replies.
    var question: String? = nil
    var options: [String]? = nil
    /// `'choice'` (default when omitted on older servers) or `'draft'`.
    var kind: String? = nil

    var isDraft: Bool { kind == "draft" }
}

extension AppStore {
    /// Why card `key` of `source` no longer waits for the person, or nil while it is open.
    func choiceClosure(_ source: ChatMessage, target: ConversationActionTarget, key: String) -> ChoiceClosure? {
        if source.metadata[key] != nil { return .answered }
        guard let (_, conversation) = actionConversation(target),
              let position = rowPosition(of: source, in: conversation) else { return nil }
        let seen = lookupCaches.serverCardSeenAt[.init(messageID: source.id, key: key)]
        return ChoiceLifecycle.closure(source, key: key, messages: conversation.messages, position: position,
                                       now: now(), inMemorySeen: seen)
    }

    /// Whether an open card of Needs Attention has closed by the lifecycle rules (choices and outbound drafts).
    func choiceCardClosed(_ card: OpenCard, in chat: SidebarChat) -> Bool {
        guard card.kind.hasLifecycle else { return false }
        let target: ConversationActionTarget
        switch chat {
        case .bot(let bot): target = .bot(botID: bot.id)
        case .group(let group):
            guard let author = card.authorID else { return false }
            target = .group(groupID: group.id, botID: author)
        }
        guard let (_, conversation) = actionConversation(target),
              let source = conversation.messages.last(where: { $0.id == card.messageID }) else { return false }
        if card.kind == .message {
            return ChoiceLifecycle.draftClosure(for: source, key: card.key) != nil
        }
        return choiceClosure(source, target: target, key: card.key) != nil
    }

    /// What a Needs Attention card's state is read from, besides the chat's revision and the minute.
    func choiceCardStamp(_ card: OpenCard, in chat: SidebarChat, revision: Int, minute: Int, indexedMessage: ChatMessage? = nil) -> String {
        let source: ChatMessage?
        if let indexedMessage, indexedMessage.id == card.messageID {
            source = indexedMessage
        } else {
            let messages = switch chat {
            case .bot(let bot): bot.messages
            case .group(let group): group.messages
            }
            source = messages.last { $0.id == card.messageID }
        }
        return [String(revision), String(minute),
                source?.metadata[card.key] ?? "", source?.metadata[ChoiceLifecycle.serverKey(card.key)] ?? ""].joined(separator: "|")
    }

    /// Saves the server's state of each card on its reply row. Returns whether any meaningful card state changed.
    /// Freshness (`seen`) is tracked in memory so repeating unchanged cards never triggers hourly persistence churn.
    @discardableResult func applyServerCards(_ cards: [HerdrServerCard]?, on server: HerdrServer) -> Bool {
        guard let cards, !cards.isEmpty else { return false }
        let currentNow = now()
        let currentSec = currentNow.timeIntervalSince1970

        var serverBots: [Bot] = []
        var botRevisions: [UUID: Int] = [:]
        for bot in bots where bot.backend == .herdr && herdrServer(for: bot) == server {
            serverBots.append(bot)
            botRevisions[bot.id] = bot.historyRevision
        }
        var groupRevisions: [UUID: Int] = [:]
        groupRevisions.reserveCapacity(groups.count)
        for group in groups {
            groupRevisions[group.id] = group.historyRevision
        }

        let generation = lookupCaches.serverCardsGeneration
        if var cached = lookupCaches.serverCardsCache[server.id],
           cached.generation == generation,
           cached.botRevisions == botRevisions,
           cached.groupRevisions == groupRevisions,
           cached.cards == cards {
            // Keep in-memory freshness current without rescanning chats or mutating persisted metadata.
            if currentSec - cached.lastSeenUpdatedAt >= 60 {
                for seenKey in cached.seenKeys {
                    lookupCaches.serverCardSeenAt[seenKey] = currentNow
                }
                cached.lastSeenUpdatedAt = currentSec
                lookupCaches.serverCardsCache[server.id] = cached
            }
            return false
        }

        lookupCaches.serverCardsEvaluations &+= 1
        let byBot = Dictionary(grouping: cards, by: \.bot)
        var changed = false
        var seenKeys: [AppStoreLookupCaches.ServerCardSeenKey] = []
        let prefix = server.id + ":"
        var botJournalCache = lookupCaches.serverBotJournalCache[server.id] ?? [:]

        for bot in serverBots {
            guard let mine = byBot[bot.id.uuidString.lowercased()] else { continue }
            let rows: [Int: (row: ChatMessage, journals: [Int])]
            if let cachedRows = botJournalCache[bot.id],
               cachedRows.generation == generation,
               cachedRows.botRevision == bot.historyRevision,
               cachedRows.groupRevisions == groupRevisions {
                rows = cachedRows.rows
            } else {
                // Its replies in its own chat and in every group it wrote in, by journal id, with all the row's ids.
                var built: [Int: (row: ChatMessage, journals: [Int])] = [:]
                func indexRow(_ row: ChatMessage) {
                    guard let ids = row.metadata["herdrJournal"] else { return }
                    let journals = ids.split(separator: " ").filter { $0.hasPrefix(prefix) }.compactMap { Int($0.dropFirst(prefix.count)) }.sorted()
                    for journal in journals { built[journal] = (row, journals) }
                }
                for row in bot.messages where row.role == .assistant {
                    indexRow(row)
                }
                for group in groups {
                    for row in group.messages where row.role == .assistant && row.authorID == bot.id {
                        indexRow(row)
                    }
                }
                botJournalCache[bot.id] = AppStoreLookupCaches.BotJournalIndex(
                    botRevision: bot.historyRevision,
                    groupRevisions: groupRevisions,
                    generation: generation,
                    rows: built
                )
                rows = built
            }
            let maxByJournal = ChoiceLifecycle.maxCardsByJournal(from: mine)
            // A key gets one card's state per pass: two cards never take turns on the same row.
            var done: Set<String> = []
            for card in mine {
                guard let (row, journals) = rows[card.journal],
                      let key = ChoiceLifecycle.key(of: card, in: row, journals: journals,
                                                    maxChoiceCardByJournal: maxByJournal.choice,
                                                    maxDraftCardByJournal: maxByJournal.draft),
                      done.insert(row.id.uuidString + key).inserted else { continue }
                let seenKey = AppStoreLookupCaches.ServerCardSeenKey(messageID: row.id, key: key)
                lookupCaches.serverCardSeenAt[seenKey] = currentNow
                seenKeys.append(seenKey)

                // Keep seen freshness in memory unless a meaningful card state (state/askedMs/note/reason) changes.
                let saved = row.metadata[ChoiceLifecycle.serverKey(key)]?.components(separatedBy: "\t")
                let value = ChoiceLifecycle.encode(state: card.state, askedMs: card.askedMs, note: card.note, reason: card.reason, seen: currentNow)
                let fresh = value.components(separatedBy: "\t")
                let prefixChanged = saved.map({ Array($0.prefix(4)) }) != Array(fresh.prefix(4))
                if prefixChanged {
                    row.metadata[ChoiceLifecycle.serverKey(key)] = value
                    changed = true
                }
            }
        }
        if changed { attentionCache.invalidate() }
        lookupCaches.serverBotJournalCache[server.id] = botJournalCache
        lookupCaches.serverCardsCache[server.id] = AppStoreLookupCaches.ServerCardsSnapshot(
            cards: cards,
            botRevisions: botRevisions,
            groupRevisions: groupRevisions,
            seenKeys: seenKeys,
            lastSeenUpdatedAt: currentSec,
            generation: generation
        )
        return changed
    }

    /// Whether the person already asked card `key` of `source` again: "Ask again" is offered once.
    func askedChoiceAgain(_ source: ChatMessage, target: ConversationActionTarget, key: String) -> Bool {
        guard let (_, conversation) = actionConversation(target),
              let position = rowPosition(of: source, in: conversation) else { return false }
        return conversation.messages.suffix(from: position + 1).contains {
            $0.role == .user && $0.replyToID == source.id && $0.metadata[ChoiceLifecycle.askAgainKey] == key
        }
    }

    /// "Ask again" on an out-of-date card: the person asks the bot whether its question still holds.
    /// Sent as a reply linked to the card, so it is neither an answer nor the person moving on.
    @discardableResult func askChoiceAgain(target: ConversationActionTarget, source: ChatMessage, key: String, question: String) -> Bool {
        guard let (bot, conversation) = actionConversation(target), !askedChoiceAgain(source, target: target, key: key) else { return false }
        let text = ChoiceLifecycle.askAgainText(question)
        let metadata = [ChoiceLifecycle.askAgainKey: key, ChoiceReply.quoteKey: "\(bot.name): \(String(question.suffix(1200)))"]
        let sent = if let group = conversation as? GroupChat {
            send(text: text, to: group, recipientIDs: [bot.id], sourceMessageID: source.id, metadata: metadata)
        } else {
            send(text: text, bot: bot, conversation: conversation, replyToID: source.id, waitWhenFull: true, metadata: metadata)
        }
        if sent { chatScroll.personSent(conversation.id) }
        return sent
    }
}
