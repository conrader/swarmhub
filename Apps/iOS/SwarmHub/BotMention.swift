import Foundation

/// `@` mentions of bots in the message box. A mention is sent as plain text, `@Name`, as from the Mac. The rules are the
/// Mac's (`GroupRouting.typedMention`, `mentionName`, `complete`), read at the caret instead of at the end of the text.
enum BotMention {
    /// A bot under the name `@` reaches it by.
    struct Candidate: Identifiable, Equatable, Sendable {
        let bot: Bot
        let name: String
        var id: String { bot.id }
    }

    /// The `@partial` being typed. `range` covers the `@` and what a chosen name replaces, in UTF-16 units of `text`.
    struct Typed: Equatable, Sendable {
        let text: String
        let partial: String
        let range: NSRange

        /// Whether `draft` still has this mention: not after a send, or when another draft was put in the box.
        func stands(in draft: String) -> Bool {
            draft.hasPrefix((text as NSString).substring(to: range.location) + "@" + partial)
        }
    }

    /// The bots of the phone's list: the main bot first, then by name, so that rows do not move while messages arrive.
    /// Bots that share a name are told apart as `Name#1a2b3c4d`, by the start of their id.
    static func candidates(from bots: [Bot]) -> [Candidate] {
        let shared = Dictionary(grouping: bots) { $0.name.lowercased() }.filter { $0.value.count > 1 }
        return bots.sorted { a, b in
            if a.main != b.main { return a.main }
            let order = a.name.localizedCaseInsensitiveCompare(b.name)
            return order == .orderedSame ? a.id < b.id : order == .orderedAscending
        }.map { bot in
            Candidate(bot: bot, name: shared[bot.name.lowercased()] == nil ? bot.name : "\(bot.name)#\(bot.id.prefix(8).lowercased())")
        }
    }

    /// The mention that ends at `caret`, if any. `end` is the end of an open composition: the keyboard keeps the words it
    /// predicts in the text behind the caret, and a chosen name replaces them.
    static func typed(in text: String, caret: Int, compositionEnd end: Int? = nil) -> Typed? {
        let whole = text as NSString
        let end = max(caret, end ?? caret)
        guard caret > 0, end <= whole.length else { return nil }
        let head = whole.substring(to: caret)
        guard let at = head.lastIndex(of: "@") else { return nil }
        // `reader@example.com` is an address.
        if at > head.startIndex, isWordLike(head[head.index(before: at)]) { return nil }
        let partial = String(head[head.index(after: at)...])
        guard !partial.contains(where: \.isNewline), partial.first?.isWhitespace != true else { return nil }
        let start = head[..<at].utf16.count
        return Typed(text: text, partial: partial, range: NSRange(location: start, length: end - start))
    }

    /// The bots whose name begins with `partial`. A name that is already written in full needs no suggestion.
    static func suggestions(for partial: String, in candidates: [Candidate]) -> [Candidate] {
        let partial = partial.lowercased()
        return candidates.filter { candidate in
            let name = candidate.name.lowercased()
            return name.hasPrefix(partial) && name != partial
        }
    }

    /// The text with `@name ` in place of what was typed, and where the caret goes: behind the space.
    static func complete(_ typed: Typed, with name: String) -> (text: String, caret: Int) {
        let whole = typed.text as NSString
        let start = whole.substring(to: typed.range.location) + "@" + name + " "
        var rest = whole.substring(from: NSMaxRange(typed.range))
        // The caret can stand inside a mention that is already written in full.
        let remaining = String(name.dropFirst(typed.partial.count))
        if let written = rest.range(of: remaining, options: [.anchored, .caseInsensitive]),
           rest[written.upperBound...].first.map({ $0.isLetter || $0.isNumber }) != true {
            rest = String(rest[written.upperBound...])
        }
        if rest.hasPrefix(" ") { rest.removeFirst() }
        return (start + rest, start.utf16.count)
    }

    private static func isWordLike(_ character: Character) -> Bool {
        character.isLetter || character.isNumber || "._-+@".contains(character)
    }
}
