import Foundation

/// Inline cards parsed from assistant Markdown (syntax documented in docs/reference.md → "Card syntax").
enum ChatBlock: Equatable {
    case markdown(String)
    case code(language: String, body: String)
    /// Question with options; picking one sends it as the user's reply. `fallback`: legacy `default:` and `deadline:`
    /// metadata parsed and stripped from closed fences so older bots do not leak raw metadata into the question text
    /// (automatic choice defaults are disabled and never trigger countdowns or auto-answers).
    /// `recommended`: the option the bot recommends (its `recommended:` line), which the card marks.
    case choices(prompt: String, options: [String], fallback: ChoiceFallback? = nil, recommended: String? = nil)
    case multiChoices(prompt: String, options: [String])
    /// Draft with inline Edit, Copy, and Send actions.
    case draft(DraftCard)
    case pageDraft(PageDraft)
    case image(alt: String, url: String)
}

/// Legacy `default:` / `deadline:` metadata parsed from closed `choices` fences so older bots do not leak raw lines
/// into the visible question, and so historical `Chosen automatically after ...` transcript entries still match their
/// original card. Automatic choice defaults are disabled: SwarmHub never triggers countdowns or auto-answers cards.
struct ChoiceFallback: Equatable, Hashable {
    let option: String
    let minutes: Int

    func deadline(after posted: Date) -> Date { posted.addingTimeInterval(TimeInterval(minutes) * 60) }

    /// "If you don't answer, Revert #382 in 45 min" — the time left, rounded up to the minute.
    func notice(posted: Date, now: Date) -> String {
        let left = deadline(after: posted).timeIntervalSince(now)
        guard left > 0 else { return "If you don't answer, \(option) is sent for you now" }
        return "If you don't answer, \(option) in \(Self.span(Int((left / 60).rounded(.up))))"
    }

    /// The only defaults the server sends for the person (`safe_default` in `HerdrWorkspace/src/bots/card_defaults.rs`,
    /// the source of these lists; `ChoiceDeadlineTests` checks they match): exactly a safe phrase, optionally with one
    /// reference (`#382`, `v0.8.153`), or a negated action ("Don't merge", "Nie wydawaj"). Any other default is shown
    /// and never sent.
    static let safe = ["hold", "wait", "do nothing", "not now", "postpone", "wstrzymaj", "poczekaj", "nic nie rób", "nie teraz", "odłóż"]
    /// Undoing something named: safe only with its reference ("Revert #382").
    static let undo = ["revert", "roll back", "cofnij"]
    static let negations = ["don't", "do not"]
    static let actions = ["merge", "release", "publish", "deploy", "push", "send"]
    static let plNegation = "nie"
    static let plActions = ["merguj", "wydawaj", "publikuj", "wdrażaj", "wypychaj", "wysyłaj"]

    private static func reference(_ token: Substring) -> Bool {
        if token.first == "#" { return token.count > 1 && token.dropFirst().allSatisfy { $0.isASCII && $0.isNumber } }
        let parts = (token.first == "v" ? token.dropFirst() : token).split(separator: ".", omittingEmptySubsequences: false)
        return (2...4).contains(parts.count) && parts.allSatisfy { !$0.isEmpty && $0.allSatisfy { $0.isASCII && $0.isNumber } }
    }

    var needsConsent: Bool {
        // The server compares bytes: a decomposed "ó" never matches its list, so it is refused here too.
        guard Array(option.unicodeScalars) == Array(option.precomposedStringWithCanonicalMapping.unicodeScalars) else { return true }
        var text = option.lowercased().replacingOccurrences(of: "’", with: "'").replacingOccurrences(of: "‘", with: "'")
            .split(whereSeparator: \.isWhitespace).joined(separator: " ")
        if text.hasSuffix(".") || text.hasSuffix("!") { text.removeLast() }
        while text.last == " " { text.removeLast() }
        func after(_ lead: String) -> Substring? {
            guard text.hasPrefix(lead) else { return nil }
            let rest = text.dropFirst(lead.count)
            return rest.isEmpty || rest.first == " " ? rest : nil
        }
        func restOK(_ rest: Substring) -> Bool { rest.isEmpty || (rest.first == " " && Self.reference(rest.dropFirst())) }
        func withReference(_ rest: Substring) -> Bool { rest.first == " " && Self.reference(rest.dropFirst()) }
        if Self.safe.contains(where: { after($0).map(restOK) == true })
            || Self.undo.contains(where: { after($0).map(withReference) == true }) { return false }
        func negated(_ negations: [String], _ actions: [String]) -> Bool {
            negations.contains { negation in
                guard let rest = after(negation), rest.first == " " else { return false }
                let words = rest.dropFirst().split(separator: " ", maxSplits: 1, omittingEmptySubsequences: false)
                return actions.contains(String(words[0])) && (words.count == 1 || Self.reference(words[1]))
            }
        }
        return !(negated(Self.negations, Self.actions) || negated([Self.plNegation], Self.plActions))
    }
    /// For a default that needs the person's OK: shown, never sent.
    var consentNotice: String { "Suggested: \(option) (needs your answer; it is never chosen for you)" }

    /// On a server that does not send defaults (older than level 4): the default, and no promise of when.
    var unappliedNotice: String { "Suggested default: \(option) (this workspace server does not send it by itself)" }

    /// "45 min", "2 h", "1 h 30 min".
    static func span(_ minutes: Int) -> String {
        let hours = minutes / 60, rest = minutes % 60
        if hours == 0 { return "\(minutes) min" }
        return rest == 0 ? "\(hours) h" : "\(hours) h \(rest) min"
    }

    /// The `default:`, `deadline:` or `recommended:` field a prompt line holds, with its value.
    static func field(_ line: String) -> (key: String, value: String)? {
        guard let colon = line.firstIndex(of: ":") else { return nil }
        let key = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
        guard key == "default" || key == "deadline" || key == "recommended" else { return nil }
        return (key, line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces))
    }

    /// Both lines, valid: the default names one of the options (its text, any case, or its number from 1) and the
    /// deadline is from 1 minute to 7 days. Anything less is no default, and the lines stay in the question.
    /// Only a `default:` line makes a default: a `recommended:` one is a mark and is never sent.
    static func read(_ prompt: [String], options: [String]) -> ChoiceFallback? {
        var chosen: String?, minutes: Int?
        for line in prompt {
            guard let (key, value) = field(line) else { continue }
            switch key {
            case "deadline": minutes = duration(value)
            case "default": chosen = named(value, options: options)
            default: break
            }
        }
        guard let chosen, let minutes, (1...7 * 24 * 60).contains(minutes) else { return nil }
        return ChoiceFallback(option: chosen, minutes: minutes)
    }

    /// The option the last `recommended:` line names, as the server reads it: a last line that names no option
    /// means no recommendation.
    static func recommended(_ prompt: [String], options: [String]) -> String? {
        prompt.last { field($0)?.key == "recommended" }.flatMap { field($0).flatMap { named($0.value, options: options) } }
    }

    /// The option a field's value names: its text (any case, quotes dropped) or its number from 1.
    private static func named(_ value: String, options: [String]) -> String? {
        let wanted = value.trimmingCharacters(in: CharacterSet(charactersIn: "\"“”'"))
        if let number = Int(wanted), number >= 1, number <= options.count { return options[number - 1] }
        return options.first { $0.caseInsensitiveCompare(wanted) == .orderedSame }
    }

    /// "45", "45m", "45 min", "2h", "2 hours", "1h30m" → minutes.
    static func duration(_ text: String) -> Int? {
        let text = text.lowercased().replacingOccurrences(of: " ", with: "")
        if text.count <= 6, let plain = Int(text) { return plain }
        var total = 0, number = "", rest = Substring(text)
        var matched = false
        while let first = rest.first {
            if first.isASCII && first.isNumber { number.append(first); rest = rest.dropFirst(); continue }
            guard number.count <= 6, let value = Int(number) else { return nil }
            let units: [(String, Int)] = [("hours", 60), ("hour", 60), ("hrs", 60), ("hr", 60), ("h", 60),
                                          ("minutes", 1), ("minute", 1), ("mins", 1), ("min", 1), ("m", 1)]
            guard let (unit, scale) = units.first(where: { rest.hasPrefix($0.0) }) else { return nil }
            let (product, overflowed) = value.multipliedReportingOverflow(by: scale)
            let (sum, summed) = total.addingReportingOverflow(product)
            guard !overflowed, !summed, sum <= 7 * 24 * 60 else { return nil }
            total = sum; number = ""; matched = true
            rest = rest.dropFirst(unit.count)
        }
        return matched && number.isEmpty ? total : nil
    }

    /// A reply that holds a card with a default: by the bots' rules, a question that blocks work.
    static func blocksWork(_ content: String) -> Bool {
        guard content.contains("```"), content.range(of: "deadline", options: .caseInsensitive) != nil else { return false }
        return ChatCardParser.parseVisibleReply(content).contains {
            if case .choices(_, _, .some, _) = $0 { true } else { false }
        }
    }
}

struct PageDraft: Codable, Equatable {
    let title: String
    let markdown: String

    var quotedText: String { title + "\n" + markdown }

    enum Decision: String {
        case approve, shorten

        var reply: String {
            switch self {
            case .approve: "I approve the wording of this Page draft."
            case .shorten: "Make this Page draft shorter and return a revised draft for review."
            }
        }
    }
}

struct DraftCard: Hashable, Codable {
    var to: String?
    var subject: String?
    var body: String
    var channel: String? = nil
    var from: String? = nil
    var emailFence: Bool? = nil
    var direction: String? = nil

    var isEmail: Bool {
        if emailFence == true || subject != nil { return true }
        let brand = ChannelBrand.detect(channel: channel, from: from, isEmail: false)
        if brand.isEmailChannel { return true }
        let hasChannel = channel?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false
        return !hasChannel && from != nil
    }

    var isInbound: Bool {
        guard let direction = direction?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else { return false }
        return direction == "inbound" || direction == "incoming" || direction == "received"
    }
}

enum ChatCardParser {
    static let choicesMarker = "<!-- choices -->"

    /// Parse the visible reply consistently for rendering, card indexes, and action validation.
    static func parseVisibleReply(_ text: String) -> [ChatBlock] {
        parse(SwarmhubBlock.visibleText(text, preservingWhitespace: true), preservingProseWhitespace: true)
    }

    /// Optionally recognize tilde fences when inspecting prose without changing saved card indexes.
    /// The renderer can keep prose whitespace for line structure and list indentation.
    static func parse(_ text: String, includingTildeFences: Bool = false, preservingProseWhitespace: Bool = false, interpretCards: Bool = true) -> [ChatBlock] {
        var settled = (lines: 0, blocks: 0)
        return parse(text, includingTildeFences: includingTildeFences, preservingProseWhitespace: preservingProseWhitespace, interpretCards: interpretCards, settled: &settled)
    }

    /// `parse`, and where its blocks settle: the lines up to the last closed fence that more lines follow, and the
    /// blocks they make. Nothing after those lines changes those blocks, and the lines after them parse alone to the
    /// rest, so a reply still streaming need not parse them again (`ReplyRenderCache`).
    static func parse(_ text: String, includingTildeFences: Bool = false, preservingProseWhitespace: Bool = false, interpretCards: Bool = true,
                      settled: inout (lines: Int, blocks: Int)) -> [ChatBlock] {
        var blocks: [ChatBlock] = []; var prose: [String] = []
        let lines = text.components(separatedBy: "\n"); var index = 0
        func flush() {
            guard !prose.isEmpty else { return }
            let text = prose.joined(separator: "\n")
            if interpretCards { blocks += proseBlocks(text, preservingWhitespace: preservingProseWhitespace) }
            else { appendMarkdown(text, preservingWhitespace: true, to: &blocks) }
            prose = []
        }
        while index < lines.count {
            guard let fence = fenceOpening(lines[index], includingTildeFences: includingTildeFences) else { prose.append(lines[index]); index += 1; continue }
            flush()
            var body: [String] = []; index += 1
            while index < lines.count, !closesFence(lines[index], mark: fence.mark, length: fence.length) { body.append(lines[index]); index += 1 }
            let closed = index < lines.count
            index += 1
            blocks.append(interpretCards ? fencedBlock(language: fence.info, body: body, closed: closed) : .code(language: fence.info, body: body.joined(separator: "\n")))
            if closed, index < lines.count { settled = (index, blocks.count) }
        }
        flush()
        return interpretCards ? markTrailingChoices(blocks, preservingWhitespace: preservingProseWhitespace) : blocks
    }

    /// First cut at or after the receipt that keeps a fenced block in one bubble.
    /// An unfinished block continues in its original row until its closing line arrives.
    static func steerBoundary(in text: String, after prefix: String) -> String.Index? {
        let cut = text.index(text.startIndex, offsetBy: prefix.count)
        guard prefix.contains("`") || prefix.contains("~") else { return cut }
        var lineStart = text.startIndex
        while lineStart < cut {
            let lineEnd = text[lineStart...].firstIndex(of: "\n") ?? text.endIndex
            let next = lineEnd == text.endIndex ? lineEnd : text.index(after: lineEnd)
            guard let fence = fenceOpening(String(text[lineStart..<lineEnd]), includingTildeFences: true) else {
                lineStart = next
                continue
            }
            lineStart = next
            var closed = false
            while lineStart < text.endIndex {
                let end = text[lineStart...].firstIndex(of: "\n") ?? text.endIndex
                closed = closesFence(String(text[lineStart..<end]), mark: fence.mark, length: fence.length)
                lineStart = end == text.endIndex ? end : text.index(after: end)
                if closed { break }
            }
            if !closed { return nil }
            if lineStart >= cut { return lineStart }
        }
        return cut
    }

    private static func fenceOpening(_ line: String, includingTildeFences: Bool) -> (mark: Character, length: Int, info: String)? {
        let trimmed = line.drop { $0 == " " }
        guard line.count - trimmed.count <= 3, let mark = trimmed.first, mark == "`" || (includingTildeFences && mark == "~") else { return nil }
        let length = trimmed.prefix { $0 == mark }.count
        guard length >= 3 else { return nil }
        let info = trimmed.dropFirst(length).trimmingCharacters(in: .whitespaces)
        guard mark != "`" || !info.contains("`") else { return nil }
        return (mark, length, info.split(whereSeparator: \.isWhitespace).first.map(String.init) ?? "")
    }

    private static func closesFence(_ line: String, mark: Character, length: Int) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        return trimmed.count >= length && trimmed.allSatisfy { $0 == mark }
    }

    private static func fencedBlock(language: String, body: [String], closed: Bool) -> ChatBlock {
        switch language.lowercased() {
        case "choices", "choices-multiple":
            var prompt: [String] = [], options: [String] = []
            for line in body where !line.trimmingCharacters(in: .whitespaces).isEmpty {
                if let option = listItem(line) { options.append(option) } else { prompt.append(line.trimmingCharacters(in: .whitespaces)) }
            }
            if language.lowercased() == "choices-multiple", closed, options.count >= 2, Set(options).count == options.count {
                // Bots name a pick on every card; a multiple choice has none to mark, so the line just goes.
                return .multiChoices(prompt: prompt.filter { ChoiceFallback.field($0)?.key != "recommended" }.joined(separator: " "), options: options)
            }
            // The default and its deadline are read only from a closed fence: a streaming card is not yet final.
            let fallback = closed ? ChoiceFallback.read(prompt, options: options) : nil
            let recommended = closed ? ChoiceFallback.recommended(prompt, options: options) : nil
            if fallback != nil { prompt = prompt.filter { ChoiceFallback.field($0)?.key != "default" && ChoiceFallback.field($0)?.key != "deadline" } }
            if recommended != nil { prompt = prompt.filter { ChoiceFallback.field($0)?.key != "recommended" } }
            return language.lowercased() == "choices" && options.count >= 2 ? .choices(prompt: prompt.joined(separator: " "), options: options, fallback: fallback, recommended: recommended) : .code(language: language, body: body.joined(separator: "\n"))
        case "page-draft":
            let json = body.joined(separator: "\n")
            guard closed, let draft = try? JSONDecoder().decode(PageDraft.self, from: Data(json.utf8)),
                  !draft.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  !draft.markdown.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                return .code(language: language, body: json)
            }
            return .pageDraft(draft)
        case "draft", "email", "message":
            var draft = DraftCard(body: "")
            let emailFence = language.lowercased() == "email"
            var headerLines: [(key: String, value: String)] = []
            var rest = body[...]
            headers: while let line = rest.first, let colon = line.firstIndex(of: ":") {
                let key = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
                let value = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
                switch key {
                case "to", "from", "account", "subject", "channel", "via", "direction":
                    headerLines.append((key, value))
                default: break headers
                }
                rest = rest.dropFirst()
            }
            let hasBlankLineAfter = rest.first?.trimmingCharacters(in: .whitespaces).isEmpty == true
            let hasCoreHeader = headerLines.contains { $0.key == "to" || $0.key == "subject" || $0.key == "channel" || $0.key == "via" }
            if emailFence || hasBlankLineAfter || hasCoreHeader {
                for (key, value) in headerLines {
                    switch key {
                    case "to": draft.to = value
                    case "from", "account":
                        if key == "from" || draft.from == nil {
                            draft.from = value.isEmpty ? nil : value
                        }
                    case "subject": draft.subject = value
                    case "channel", "via": draft.channel = value.isEmpty ? nil : value
                    case "direction": draft.direction = value.isEmpty ? nil : value.lowercased()
                    default: break
                    }
                }
                if hasBlankLineAfter { rest = rest.dropFirst() }
            } else {
                rest = body[...]
            }
            if emailFence {
                if draft.channel == nil { draft.channel = "Email" }
                else if draft.channel?.caseInsensitiveCompare("Email") != .orderedSame { draft.emailFence = true }
            }
            draft.body = rest.joined(separator: "\n")
            return .draft(draft)
        default:
            return .code(language: language, body: body.joined(separator: "\n"))
        }
    }

    /// `- x`, `* x`, `+ x`, `1. x` or `1) x` → `x`.
    static func listItem(_ line: String) -> String? {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if let first = trimmed.first, "-*+".contains(first), trimmed.dropFirst().first == " " { return nonEmpty(trimmed.dropFirst(2)) }
        return numberedItem(trimmed)
    }

    static func numberedItem(_ line: String) -> String? {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        let digits = trimmed.prefix { $0.isASCII && $0.isNumber }
        guard !digits.isEmpty, digits.count <= 3 else { return nil }
        let rest = trimmed.dropFirst(digits.count)
        guard let mark = rest.first, mark == "." || mark == ")", rest.dropFirst().first == " " else { return nil }
        return nonEmpty(rest.dropFirst(2))
    }

    private static func nonEmpty(_ value: Substring) -> String? {
        let trimmed = value.trimmingCharacters(in: .whitespaces)
        return trimmed.isEmpty ? nil : trimmed
    }

    /// A numbered list that ends the message and is introduced by `<!-- choices -->` becomes a choices card.
    private static func markTrailingChoices(_ blocks: [ChatBlock], preservingWhitespace: Bool) -> [ChatBlock] {
        guard case .markdown(let text)? = blocks.last, let marker = text.range(of: choicesMarker, options: .backwards) else { return blocks }
        let tail = text[marker.upperBound...].components(separatedBy: "\n").filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
        let options = tail.compactMap(numberedItem)
        guard options.count >= 2, options.count == tail.count else { return blocks }
        var result = Array(blocks.dropLast())
        appendMarkdown(String(text[..<marker.lowerBound]), preservingWhitespace: preservingWhitespace, to: &result)
        result.append(.choices(prompt: "", options: options))
        return result
    }

    // MARK: Images and links

    private static let imagePattern = try! NSRegularExpression(pattern: #"!\[([^\]\n]*)\]\(([^)\s]+)\)"#)
    private static let linkPattern = try! NSRegularExpression(pattern: #"(?<!!)\[[^\]\n]*\]\((https?://[^)\s]+)\)"#)
    private static let bareURLPattern = try! NSRegularExpression(pattern: #"(?<!\]\()(?<![<\[/\w])https?://[^\s<>()\[\]`"]+"#)
    private static let inlineCodePattern = try! NSRegularExpression(pattern: "`[^`\n]*`")

    static func isDisplayableImageURL(_ url: String) -> Bool {
        let lowered = url.lowercased()
        return lowered.hasPrefix("https://") || lowered.hasPrefix("http://") || lowered.hasPrefix("data:image/")
    }

    /// Splits prose around Markdown images with an http(s) or `data:image/` source.
    private static func proseBlocks(_ text: String, preservingWhitespace: Bool) -> [ChatBlock] {
        var blocks: [ChatBlock] = []; var cursor = text.startIndex
        for match in imagePattern.matches(in: text, range: NSRange(text.startIndex..., in: text)) {
            guard let range = Range(match.range, in: text), let alt = Range(match.range(at: 1), in: text), let url = Range(match.range(at: 2), in: text),
                  isDisplayableImageURL(String(text[url])) else { continue }
            appendMarkdown(String(text[cursor..<range.lowerBound]), preservingWhitespace: preservingWhitespace, to: &blocks)
            blocks.append(.image(alt: String(text[alt]), url: String(text[url]))); cursor = range.upperBound
        }
        appendMarkdown(String(text[cursor...]), preservingWhitespace: preservingWhitespace, to: &blocks)
        return blocks
    }

    private static func appendMarkdown(_ text: String, preservingWhitespace: Bool, to blocks: inout [ChatBlock]) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { blocks.append(.markdown(preservingWhitespace ? text : trimmed)) }
    }

    static func markdownImages(in text: String) -> [(alt: String, url: String)] {
        parse(text).compactMap { if case .image(let alt, let url) = $0 { (alt, url) } else { nil } }
    }

    /// Bare http(s) URLs outside Markdown links, inline code and angle brackets, de-duplicated in order.
    static func bareURLs(in markdown: String) -> [String] {
        let stripped = inlineCodePattern.stringByReplacingMatches(in: markdown, range: NSRange(markdown.startIndex..., in: markdown), withTemplate: "")
        var seen: Set<String> = []
        return bareURLPattern.matches(in: stripped, range: NSRange(stripped.startIndex..., in: stripped)).compactMap { match in
            guard let range = Range(match.range, in: stripped) else { return nil }
            let url = String(stripped[range]).trimmingCharacters(in: CharacterSet(charactersIn: ".,;:!?'*_"))
            return seen.insert(url).inserted ? url : nil
        }
    }

    /// Every link in a message's prose (Markdown links first, then bare URLs), excluding images and code.
    static func links(in text: String) -> [String] {
        var seen: Set<String> = []; var result: [String] = []
        for case .markdown(let prose) in parse(text, includingTildeFences: true) {
            for url in markdownLinks(in: prose) + bareURLs(in: prose) where seen.insert(url).inserted { result.append(url) }
        }
        return result
    }

    /// Bare URLs in prose only, excluding fenced code blocks (backtick and tilde) and inline code.
    static func proseBareURLs(in text: String) -> [String] {
        var seen: Set<String> = []; var result: [String] = []
        for case .markdown(let prose) in parse(text, includingTildeFences: true) {
            for url in bareURLs(in: prose) where seen.insert(url).inserted { result.append(url) }
        }
        return result
    }

    /// The http(s) targets of Markdown links in prose, in order, repeats kept. A link never spans lines.
    static func markdownLinks(in prose: String) -> [String] {
        linkPattern.matches(in: prose, range: NSRange(prose.startIndex..., in: prose)).compactMap { Range($0.range(at: 1), in: prose).map { String(prose[$0]) } }
    }

    /// "example.com/path…" for a pill label.
    static func pillLabel(_ url: String) -> String {
        guard let components = URLComponents(string: url), let host = components.host else { return url }
        let base = host.hasPrefix("www.") ? String(host.dropFirst(4)) : host
        let path = components.path == "/" ? "" : components.path
        let label = base + path
        return label.count > 42 ? String(label.prefix(41)) + "…" : label
    }
}
