import Foundation

/// One line of a bot's chat on the phone.
struct ChatLine: Identifiable, Equatable, Sendable {
    enum Role: Equatable, Sendable { case person, bot, system }
    let id: String
    let role: Role
    let text: String
    let atMs: Int64
    /// What the person answered, when the line is an answer to a question card.
    var answering: String? = nil
    /// A question card in a bot's reply: the question and its options.
    var choices: Choices? = nil
    /// The line has not reached the agent (yet).
    var pending: Bool = false
    var delivery: MessageDelivery? = nil
    /// Retain the identity of a local bubble when its journal row arrives.
    var localID: String? = nil
    /// The server's journal row ID when this line came from session history.
    var journalID: Int? = nil
    /// The journal row ID of the user message this bot reply answers, when reported.
    var replyToID: Int? = nil
    /// A short excerpt of the user message this bot reply answers, when reported.
    var replyToExcerpt: String? = nil
    /// The journal row ID of the bot reply that answered this user message, when reported.
    var answerID: Int? = nil
    /// Local image attachments for optimistic/pending outbox bubbles.
    var attachments: [TaskAttachment] = []
    /// Attachment filenames parsed from server history when local image bytes are absent.
    var attachmentNames: [String] = []
    /// Structured inter-bot exchange metadata rendered with `BotExchangeCardView`.
    var exchange: BotExchangeInfo? = nil
    var displayID: String { localID ?? id }

    struct Choices: Equatable, Sendable {
        let prompt: String
        let options: [String]
        var recommended: String? = nil
        var isMultiple: Bool = false
    }
}

/// Turns what the server keeps into what a person reads: their own messages without the app's wrapping, the bot's
/// replies without hidden blocks and report lines, and what the workspace typed by itself as short system lines.
enum Transcript {
    static let firstTaskMarker = "\n\nMy first message:\n"
    static let instructionsLead = "Standing instructions for this whole conversation:\n"

    /// The first task of a new agent, as the Mac app writes it: the bot's standing instructions, then the message.
    static func firstTask(_ text: String, instructions: String) -> String {
        let rules = instructions.trimmingCharacters(in: .whitespacesAndNewlines)
        return rules.isEmpty ? text : instructionsLead + String(decoding: rules.utf8.prefix(14_000), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines) + firstTaskMarker + text
    }

    /// The answer to a question card, as the Mac app sends it.
    static func answer(_ option: String, to prompt: String, from bot: String) -> String {
        "In reply to “\(bot): \(prompt)”\n\(option)"
    }

    /// Splits an `"In reply to “QUOTE”\nANSWER"` message into `(quote, answer)`, if present.
    static func splitAnswerQuote(_ text: String) -> (answering: String, body: String)? {
        guard text.hasPrefix("In reply to “"), let end = text.range(of: "”\n") else { return nil }
        let quoted = String(text[text.index(text.startIndex, offsetBy: 13)..<end.lowerBound])
        let answer = String(text[end.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        return (quoted, answer)
    }

    /// Normalizes a choice question the same way as macOS `ChoiceLifecycle.sameQuestion` and server `card_life`.
    static func normalizedQuestion(_ question: String) -> String {
        var text = question.lowercased().split(whereSeparator: \.isWhitespace).joined(separator: " ")
        while let last = text.last, "?.!: ".contains(last) { text.removeLast() }
        return text
    }

    /// Whether a quoted `"Bot: Question"` string answers a choice card with `prompt`.
    static func matchesChoiceQuote(_ answering: String, prompt: String) -> Bool {
        let normalizedPrompt = normalizedQuestion(prompt)
        guard !normalizedPrompt.isEmpty, let colon = answering.range(of: ": ") else { return false }
        let speaker = answering[..<colon.lowerBound].trimmingCharacters(in: .whitespaces)
        guard !speaker.isEmpty, speaker.count <= 64, !speaker.contains("\n") else { return false }
        let asked = String(answering[colon.upperBound...]).trimmingCharacters(in: .whitespaces)
        if asked.hasPrefix("…") {
            let suffix = normalizedQuestion(String(asked.dropFirst()))
            return !suffix.isEmpty && normalizedPrompt.hasSuffix(suffix)
        }
        let normalizedAsked = normalizedQuestion(asked)
        if normalizedAsked == normalizedPrompt { return true }
        // Match legacy iOS quotes that leaked trailing `recommended:`/`default:` metadata into the prompt.
        for marker in [" recommended:", " default:", " deadline:"] {
            if let range = normalizedAsked.range(of: marker) {
                var head = String(normalizedAsked[..<range.lowerBound])
                while let last = head.last, "?.!: ".contains(last) { head.removeLast() }
                if head == normalizedPrompt { return true }
            }
        }
        return false
    }

    static func lines(from items: [HistoryPage.Item], receiverName: String = "") -> [ChatLine] {
        items.compactMap { line($0, receiverName: receiverName) }
    }

    static func line(_ item: HistoryPage.Item, receiverName: String = "") -> ChatLine? {
        let id = "h\(item.id)"
        switch item.kind {
        case "task":
            let fileNames = (item.files ?? []).map(\.name)
            var line = task(item.text, id: id, at: item.atMs, state: item.state, fileNames: fileNames, receiverName: receiverName)
            line?.journalID = item.id
            if line?.role == .person {
                line?.delivery = MessageDelivery(journalState: item.state, detail: item.detail)
                line?.answerID = item.answerId
            }
            return line
        case "reply":
            let (text, choices) = reply(item.text)
            guard !text.isEmpty || choices != nil else { return nil }
            let replyToID = item.replyToId ?? item.replyToIds?.first
            return ChatLine(id: id, role: .bot, text: text, atMs: item.atMs, choices: choices,
                            journalID: item.id, replyToID: replyToID, replyToExcerpt: item.replyToExcerpt)
        default:
            return nil
        }
    }

    static func task(_ raw: String, id: String, at: Int64, state: String, fileNames: [String] = [], receiverName: String = "") -> ChatLine? {
        var text = raw
        if text.hasPrefix(instructionsLead), let range = text.range(of: firstTaskMarker) {
            text = String(text[range.upperBound...])
        }
        // The workspace's standing notes go before the first thing it types to a new agent: show what follows them.
        if text.hasPrefix("[SwarmHub notes") {
            let parts = text.components(separatedBy: "\n\n")
            if let at = parts.indices.dropFirst().last(where: { !parts[$0].hasPrefix("-") && !parts[$0].hasPrefix(" ") }) {
                text = parts[at...].joined(separator: "\n\n")
            } else {
                return ChatLine(id: id, role: .system, text: "SwarmHub notes for this bot", atMs: at)
            }
        }
        // The workspace adds the person's time zone to what is typed; it is not part of what they wrote.
        text = stripProfile(text)
        let normalized = BotExchangeInfo.stripFirstRunPrefix(text)
        if let exchange = BotExchangeInfo.parseJournalTask(normalized, receiverName: receiverName) {
            let lead = workspaceLead(normalized) ?? exchange.routeTitle
            return ChatLine(id: id, role: .system, text: lead, atMs: at, exchange: exchange)
        }
        // A task the workspace typed by itself: a check-in, a goal step, a mission cycle.
        if let lead = workspaceLead(normalized) {
            return ChatLine(id: id, role: .system, text: lead, atMs: at)
        }
        let pending = ["pending", "not_sent", "start_not_observed", "unconfirmed"].contains(state)
        if let split = splitAnswerQuote(text) {
            return ChatLine(id: id, role: .person, text: split.body, atMs: at, answering: split.answering, pending: pending)
        }
        var attachmentNames: [String] = []
        let attachedMarker = "\n\nAttached files (name and terminal path):\n"
        if let range = text.range(of: attachedMarker) {
            let jsonPart = String(text[range.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            if let data = jsonPart.data(using: .utf8),
               let rows = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
                let parsed = rows.compactMap { $0["name"] as? String }
                if parsed.count == rows.count {
                    attachmentNames = parsed
                    text = String(text[..<range.lowerBound])
                }
            }
        }
        if !fileNames.isEmpty {
            attachmentNames = fileNames
        }
        var trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if !attachmentNames.isEmpty && trimmed == TaskAttachment.emptyTextFallback {
            trimmed = ""
        }
        guard !trimmed.isEmpty || !attachmentNames.isEmpty else { return nil }
        return ChatLine(id: id, role: .person, text: trimmed, atMs: at, pending: pending, attachmentNames: attachmentNames)
    }

    static func stripProfile(_ text: String) -> String {
        guard let open = text.range(of: "[SwarmHub person profile]"),
              let close = text.range(of: "[/SwarmHub person profile]", range: open.upperBound..<text.endIndex) else { return text }
        var out = text
        out.removeSubrange(open.lowerBound..<close.upperBound)
        return out.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// A reply as blocks to show: headings, list items, paragraphs, code blocks, and channel draft cards.
    enum Block: Equatable { case heading(String), item(String), text(String), code(String), draft(ChannelDraftCard) }

    static func blocks(_ text: String) -> [Block] {
        var blocks: [Block] = [], paragraph: [String] = [], code: (language: String, lines: [String])? = nil
        func flush() { if !paragraph.isEmpty { blocks.append(.text(paragraph.joined(separator: "\n"))); paragraph = [] } }
        for line in text.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if var open = code {
                if trimmed.hasPrefix("```") {
                    if ["draft", "email", "message"].contains(open.language) {
                        blocks.append(.draft(ChannelDraftCard.parse(language: open.language, lines: open.lines)))
                    } else {
                        blocks.append(.code(open.lines.joined(separator: "\n")))
                    }
                    code = nil
                } else {
                    open.lines.append(line)
                    code = open
                }
                continue
            }
            if trimmed.hasPrefix("```") {
                flush()
                let language = trimmed.dropFirst(3).split(separator: " ").first.map { String($0).lowercased() } ?? ""
                code = (language, [])
                continue
            }
            if trimmed.isEmpty { flush(); continue }
            if trimmed.hasPrefix("#") {
                let heading = trimmed.drop { $0 == "#" }
                if heading.first == " " { flush(); blocks.append(.heading(heading.trimmingCharacters(in: .whitespaces))); continue }
            }
            if let item = listItem(trimmed), !trimmed.first!.isNumber { flush(); blocks.append(.item(item)); continue }
            paragraph.append(line)
        }
        if let open = code {
            if ["draft", "email", "message"].contains(open.language) {
                blocks.append(.draft(ChannelDraftCard.parse(language: open.language, lines: open.lines)))
            } else {
                blocks.append(.code(open.lines.joined(separator: "\n")))
            }
        }
        flush()
        return blocks
    }

    /// "Mission cycle 4" for `[Mission cycle 4, from SwarmHub] …`; nil for text the person wrote.
    static func workspaceLead(_ text: String) -> String? {
        guard text.hasPrefix("["), let close = text.firstIndex(of: "]") else { return nil }
        let inside = text[text.index(after: text.startIndex)..<close]
        guard inside.contains("SwarmHub") || inside.hasPrefix("Message from the bot") else { return nil }
        let label = inside.replacingOccurrences(of: ", from SwarmHub", with: "")
            .replacingOccurrences(of: ", passed on by SwarmHub", with: "")
        if label == "From SwarmHub" {
            let rest = text[text.index(after: close)...].trimmingCharacters(in: .whitespacesAndNewlines)
            return String(rest.prefix(140))
        }
        return String(label.prefix(140))
    }

    /// A reply without ```swarmhub blocks and a goal or mission report line; a ```choices block becomes a card.
    static func reply(_ raw: String) -> (String, ChatLine.Choices?) {
        var kept: [String] = []
        var choices: ChatLine.Choices?
        var fence: (language: String, body: [String])?
        for line in raw.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if var open = fence {
                if trimmed.hasPrefix("```") && trimmed.allSatisfy({ $0 == "`" }) {
                    if open.language == "choices", let card = card(open.body, isMultiple: false) { choices = card }
                    else if open.language == "choices-multiple", let card = card(open.body, isMultiple: true) { choices = card }
                    else if open.language != "swarmhub" && open.language != "choices" && open.language != "choices-multiple" {
                        kept.append("```" + open.language); kept.append(contentsOf: open.body); kept.append("```")
                    }
                    fence = nil
                } else {
                    open.body.append(line); fence = open
                }
                continue
            }
            if trimmed.hasPrefix("```") {
                let language = trimmed.dropFirst(3).split(separator: " ").first.map { String($0).lowercased() } ?? ""
                fence = (language, [])
                continue
            }
            kept.append(line)
        }
        // An unclosed fence is a reply still being written: keep what it holds unless it is hidden.
        if let open = fence, open.language != "swarmhub", open.language != "choices", open.language != "choices-multiple" {
            kept.append(contentsOf: open.body)
        }
        while let last = kept.last, last.trimmingCharacters(in: .whitespaces).isEmpty { kept.removeLast() }
        if let last = kept.last, isReportLine(last) { kept.removeLast() }
        return (kept.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines), choices)
    }

    static func isReportLine(_ line: String) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard trimmed.hasPrefix("{"), trimmed.hasSuffix("}"),
              let object = try? JSONSerialization.jsonObject(with: Data(trimmed.utf8)) as? [String: Any] else { return false }
        return object["iteration"] != nil || object["cycle"] != nil
    }

    static func card(_ body: [String], isMultiple: Bool = false) -> ChatLine.Choices? {
        var rawPrompt: [String] = [], options: [String] = []
        for line in body where !line.trimmingCharacters(in: .whitespaces).isEmpty {
            if let option = listItem(line) { options.append(option) } else { rawPrompt.append(line.trimmingCharacters(in: .whitespaces)) }
        }
        guard options.count >= 2 else { return nil }
        if isMultiple && Set(options).count != options.count { return nil }
        var prompt: [String] = []
        var recommended: String? = nil
        for line in rawPrompt {
            if let field = choiceField(line) {
                if field.key == "recommended", !isMultiple {
                    recommended = matchedOption(field.value, in: options)
                }
                continue
            }
            prompt.append(line)
        }
        return .init(prompt: prompt.joined(separator: " "), options: options, recommended: recommended, isMultiple: isMultiple)
    }

    private static func choiceField(_ line: String) -> (key: String, value: String)? {
        guard let colon = line.firstIndex(of: ":") else { return nil }
        let key = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
        guard key == "default" || key == "deadline" || key == "recommended" else { return nil }
        return (key, line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces))
    }

    private static func matchedOption(_ value: String, in options: [String]) -> String? {
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        if let exact = options.first(where: { $0.caseInsensitiveCompare(trimmed) == .orderedSame }) { return exact }
        if let index = Int(trimmed), (1...options.count).contains(index) { return options[index - 1] }
        return nil
    }

    /// `- x`, `* x`, `+ x`, `1. x` or `1) x` → `x`.
    static func listItem(_ line: String) -> String? {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if let first = trimmed.first, "-*+".contains(first), trimmed.dropFirst().first == " " {
            let rest = trimmed.dropFirst(2).trimmingCharacters(in: .whitespaces)
            return rest.isEmpty ? nil : rest
        }
        let digits = trimmed.prefix { $0.isASCII && $0.isNumber }
        guard !digits.isEmpty, digits.count <= 3 else { return nil }
        let rest = trimmed.dropFirst(digits.count)
        guard let mark = rest.first, mark == "." || mark == ")", rest.dropFirst().first == " " else { return nil }
        let option = rest.dropFirst(2).trimmingCharacters(in: .whitespaces)
        return option.isEmpty ? nil : option
    }

    /// A workspace notice or a bot's words to a turn the workspace started, from the bot's history.
    static func line(_ entry: BotHistory.Entry) -> ChatLine? {
        // Routine remediation and session rotation successes are not chat lines.
        if entry.code == "trigger_remediated" || entry.code == "context_rotation" { return nil }
        if entry.kind == "notice",
           entry.text == "Session rotated. Its next launch will receive the conversation handoff."
            || entry.text == "Idle session rotated. Its next launch will receive the conversation handoff."
            || entry.text.hasPrefix("Prepared a session handoff at ")
            || entry.text.hasPrefix("Prepared an idle session handoff at ") {
            return nil
        }
        switch entry.kind {
        case "notice":
            return ChatLine(id: "b\(entry.id)", role: .system, text: entry.text, atMs: entry.atMs)
        case "message":
            guard let exchange = entry.message else { return nil }
            let info = BotExchangeInfo(entry: entry, exchange: exchange)
            return ChatLine(
                id: "b\(entry.id)",
                role: .system,
                text: info.body.isEmpty ? info.routeTitle : info.body,
                atMs: entry.atMs,
                exchange: info
            )
        default:
            return nil
        }
    }
}

/// Pre-parsed markdown blocks for a bot reply, cached by `(lineID, text)` so SwiftUI re-renders
/// never re-parse blocks or inline `AttributedString(markdown:)` on every keystroke or poll.
enum RenderedBlock: Equatable, Sendable {
    case heading(AttributedString)
    case item(AttributedString)
    case text(AttributedString)
    case code(String)
    case draft(ChannelDraftCard)
}

final class TranscriptRenderCache: @unchecked Sendable {
    static let shared = TranscriptRenderCache()

    struct Key: Hashable, Sendable {
        let lineID: String
        let text: String
    }

    private let lock = NSLock()
    private var entries: [Key: [RenderedBlock]] = [:]
    private var order: [Key] = []
    private let capacity: Int
    private var misses = 0

    init(capacity: Int = 512) {
        self.capacity = max(16, capacity)
    }

    func renderedBlocks(lineID: String, text: String) -> [RenderedBlock] {
        let key = Key(lineID: lineID, text: text)
        if let cached = lock.withLock({ entries[key] }) {
            return cached
        }
        let rendered = Self.render(text)
        lock.withLock {
            misses += 1
            if entries[key] == nil {
                order.append(key)
                if order.count > capacity {
                    let evicted = order.removeFirst()
                    entries.removeValue(forKey: evicted)
                }
            }
            entries[key] = rendered
        }
        return rendered
    }

    static func render(_ text: String) -> [RenderedBlock] {
        Transcript.blocks(text).map { block in
            switch block {
            case .heading(let s): .heading(inlineMarkdown(s))
            case .item(let s): .item(inlineMarkdown(s))
            case .text(let s): .text(inlineMarkdown(s))
            case .code(let s): .code(s)
            case .draft(let d): .draft(d)
            }
        }
    }

    static func inlineMarkdown(_ text: String) -> AttributedString {
        (try? AttributedString(markdown: text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(text)
    }

    func removeAll() {
        lock.withLock {
            entries.removeAll()
            order.removeAll()
            misses = 0
        }
    }

    var count: Int { lock.withLock { entries.count } }
    var missCount: Int { lock.withLock { misses } }
}
