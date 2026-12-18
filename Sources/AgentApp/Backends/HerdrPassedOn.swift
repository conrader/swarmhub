import Foundation

/// What the chat shows of a message the app put into it for an agent: a bot's request for a new bot, a bot's message
/// or answer, the outcome of a request, or the app's own note. The agent reads the whole text, with the line that
/// says who wrote it and the lines that tell it how to answer; the person sees only the part that is someone's
/// words. Nothing is stored twice: this reads the stored text, so messages passed on by an older version read the
/// same way. Foundation only.
struct HerdrPassedOn: Equatable, Sendable {
    /// A bot asked for a new bot: its name, as a heading above the purpose.
    var botName: String? = nil
    /// The words to show; empty when the message was only instructions.
    var body: String

    /// Lines that are for the agent alone, by how they start.
    static let agentOnly = ["The person did not write this.", "(The person did not write this.", "(This is ", HerdrBotRelay.noReply, HerdrBotMessage.rosterLead]

    /// Words that are shown as they are (the app's own line about a message a bot sent).
    init(words: String) { body = words.trimmingCharacters(in: .whitespacesAndNewlines) }

    private static let standingRulesLead = "[Standing Rules"
    private static let standingRulesEnd = "[/Standing Rules]"
    private static let matchedPlaybookLead = "[Matched Playbook: "
    private static let matchedPlaybookEnd = "[/Matched Playbook]"
    private static let playbookHeadings = [
        "## Canonical State",
        "## Preflight",
        "## Steps",
        "## Known Error Recovery",
    ]

    private static func isUnmistakableBlockStart(_ paragraph: String) -> Bool {
        let prefixes = [
            "[SwarmHub message #",
            "[Message from ",
            "[Answer from ",
            "[Report from ",
            "[Request from ",
            "[Open hand-off, from SwarmHub]",
            "[From SwarmHub]",
            "[SwarmHub ",
            "[SwarmHub]",
            "[Planned check-in",
            "[Mission cycle ",
            "[Goal step ",
            "FIRST run: ",
            "Messages from other bots (no reply needed):",
            "SwarmHub notices (no reply needed):",
            "Open hand-offs given back to you after your session ended (they need your report):",
            "Read the full task with MCP bot_delivery_read",
            standingRulesLead,
            matchedPlaybookLead,
        ]
        return prefixes.contains { paragraph.hasPrefix($0) }
    }

    private static func stripLeadingMatchedPlaybook(_ trimmed: String) -> String {
        guard trimmed.hasPrefix(matchedPlaybookLead) else { return trimmed }
        let searchStart = trimmed.index(trimmed.startIndex, offsetBy: matchedPlaybookLead.count)
        let nextLead = trimmed.range(of: matchedPlaybookLead, range: searchStart..<trimmed.endIndex)
        if let close = trimmed.range(of: matchedPlaybookEnd),
           nextLead == nil || close.lowerBound < nextLead!.lowerBound
        {
            return String(trimmed[close.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        }

        // Legacy unclosed `[Matched Playbook: ...]` fallback (pre-delimiter rows).
        let parts = trimmed.components(separatedBy: "\n\n")
        guard parts.count >= 2 else { return "" }

        for index in 1..<parts.count {
            let candidate = parts[index]
            if candidate == "---" { break }
            if isUnmistakableBlockStart(candidate)
                && !candidate.hasPrefix(matchedPlaybookLead)
                && !candidate.hasPrefix("[STALE PLAYBOOK")
            {
                return parts[index...].joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }

        var index = 0
        while index < parts.count && parts[index].hasPrefix(matchedPlaybookLead) {
            let headerParagraph = parts[index]
            let isStructured = headerParagraph.contains("\n## Canonical State")
                || (index + 1 < parts.count && parts[index + 1].hasPrefix("## Canonical State"))
                || (index + 2 < parts.count
                    && parts[index + 1].hasPrefix("[STALE PLAYBOOK")
                    && parts[index + 2].hasPrefix("## Canonical State"))
            index += 1

            if let nextPlaybook = parts[index...].firstIndex(where: { $0.hasPrefix(matchedPlaybookLead) }) {
                index = nextPlaybook
                continue
            }

            if index < parts.count && parts[index].hasPrefix("[STALE PLAYBOOK") {
                index += 1
            }

            if isStructured {
                var nextHeadingSlot = headerParagraph.contains("\n## Canonical State") ? 1 : 0
                while index < parts.count && nextHeadingSlot < playbookHeadings.count {
                    let remainingHeadings = playbookHeadings[nextHeadingSlot...]
                    if let matchedOffset = remainingHeadings.indices.first(where: { hIdx in
                        parts[index].hasPrefix(playbookHeadings[hIdx])
                    }) {
                        index += 1
                        nextHeadingSlot = matchedOffset + 1
                    } else if let futureHeadingIdx = parts[(index + 1)...].firstIndex(where: { part in
                        remainingHeadings.contains(where: { part.hasPrefix($0) })
                    }) {
                        index = futureHeadingIdx
                    } else {
                        break
                    }
                }
            }
        }
        guard index < parts.count else { return "" }
        return parts[index...].joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Strips leading `[Standing Rules — follow on every turn] ... [/Standing Rules]` and
    /// `[Matched Playbook: ...]` blocks if workspace prompt prefixes ever appear in displayed text.
    static func strippingInjectedGuidance(_ text: String) -> String {
        var result = text
        while true {
            let trimmed = result.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.hasPrefix(standingRulesLead) {
                if let end = trimmed.range(of: standingRulesEnd) {
                    result = String(trimmed[end.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
                    continue
                }
                // Unclosed `[Standing Rules ...]` block: jump only to the next unmistakable block start,
                // never leaking trailing rule paragraphs.
                let parts = trimmed.components(separatedBy: "\n\n")
                if let nextBlock = parts.indices.dropFirst().first(where: { index in
                    let candidate = parts[index]
                    return isUnmistakableBlockStart(candidate) && !candidate.hasPrefix(standingRulesLead)
                }) {
                    result = parts[nextBlock...].joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
                    continue
                }
                return ""
            }
            if trimmed.hasPrefix(matchedPlaybookLead) {
                let next = stripLeadingMatchedPlaybook(trimmed)
                if next == result { return result }
                result = next
                continue
            }
            return result
        }
    }

    init(_ text: String) {
        let cleaned = Self.strippingInjectedGuidance(text)
        var lines = cleaned.components(separatedBy: "\n")
        // "[Request from the bot Boppy, passed on by SwarmHub]": the caption says that in plain words.
        if let first = lines.first?.trimmingCharacters(in: .whitespaces), first.hasPrefix("["), first.hasSuffix("]") { lines.removeFirst() }
        lines.removeAll { line in
            let line = line.trimmingCharacters(in: .whitespaces)
            return Self.agentOnly.contains { line.hasPrefix($0) }
        }
        var words = lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        // `Boppy asks for a new bot named "Legal". Purpose: …` reads as the name and the purpose.
        if let asks = words.range(of: " asks for a new bot named \""), let purpose = words.range(of: "\". Purpose: ", range: asks.upperBound..<words.endIndex) {
            botName = String(words[asks.upperBound..<purpose.lowerBound])
            words = String(words[purpose.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            if words == "(none given)" { words = "" }
        }
        body = words
    }

    /// The card's one line while it is folded: the bot it asks for, when it asks for one, and the first sentence of
    /// the words.
    var summary: String { summary(limit: Self.summaryLength) }

    /// The same line cut to at most about `limit` characters, at a word.
    func summary(limit: Int) -> String {
        let first = Self.firstSentence(of: body, limit: limit)
        guard let botName else { return first }
        return first.isEmpty ? botName : "\(botName): \(first)"
    }

    /// The longest a folded line gets before it is cut at a word.
    static let summaryLength = 110

    /// The first line of `text` with words in it, without the marks that open a heading, a list item or a quote; of
    /// a long line only its first sentence; and of a sentence that is still too long, whole words up to
    /// `summaryLength` and "…". Never cut inside a word.
    static func firstSentence(of text: String, limit: Int = summaryLength) -> String {
        let lines = text.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
        guard var line = lines.first(where: { line in line.contains { $0.isLetter || $0.isNumber } }) else { return "" }
        line = line.replacingOccurrences(of: #"^(#{1,6}\s+|[-*+]\s+|>\s*|\d+[.)]\s+)"#, with: "", options: .regularExpression)
        line = line.replacingOccurrences(of: #"(\*\*|__|`)"#, with: "", options: .regularExpression)
        // A long line gives its first sentence, when that is a sentence and not an abbreviation's full stop.
        if line.count > limit / 2, let sentence = line.range(of: #"^.{20,}?[.!?](?=\s+\S)"#, options: .regularExpression), line[sentence].count <= limit {
            return String(line[sentence])
        }
        guard line.count > limit else { return line }
        let head = line.prefix(limit)
        let cut = head.lastIndex(where: \.isWhitespace).map { head[..<$0] } ?? head
        return cut.trimmingCharacters(in: CharacterSet(charactersIn: " ,;:-–—")) + "…"
    }
}

/// Which cards of one chat are unfolded. A message between bots is folded when it is drawn, an old one and a new
/// one alike; a click unfolds it and another folds it again. This is kept while the chat is on screen, and never
/// saved: the next time the chat opens, every card is folded.
struct FoldState: Equatable, Sendable {
    private(set) var open: Set<UUID> = []

    init(open: Set<UUID> = []) { self.open = open }

    func isOpen(_ id: UUID) -> Bool { open.contains(id) }
    mutating func toggle(_ id: UUID) { if open.contains(id) { open.remove(id) } else { open.insert(id) } }
    /// Another chat is shown: its cards start folded.
    mutating func foldAll() { open = [] }
}
