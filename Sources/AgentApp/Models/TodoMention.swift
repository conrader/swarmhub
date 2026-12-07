import Foundation
import Observation

/// A single todo item offered by `#` autocomplete in the chat composer or inserted from the right-panel Todos tab.
struct TodoMentionItem: Identifiable, Equatable, Hashable, Sendable {
    enum Kind: String, CaseIterable, Equatable, Hashable, Sendable {
        case step
        case promise
        case handoff
        case goal
        case checkin

        var label: String {
            switch self {
            case .step: "Step"
            case .promise: "Promise"
            case .handoff: "Hand-off"
            case .goal: "Goal"
            case .checkin: "Check-in"
            }
        }

        var defaultSymbol: String {
            switch self {
            case .step: "checklist"
            case .promise: "checkmark.circle"
            case .handoff: "arrow.left.arrow.right"
            case .goal: "flag"
            case .checkin: "clock"
            }
        }
    }

    let id: String
    let kind: Kind
    let token: String
    let title: String
    let subtitle: String?
    let symbol: String
    let isCurrentBot: Bool

    init(
        id: String,
        kind: Kind,
        token: String,
        title: String,
        subtitle: String? = nil,
        symbol: String? = nil,
        isCurrentBot: Bool = true
    ) {
        self.id = id
        self.kind = kind
        self.token = token
        self.title = title
        self.subtitle = subtitle
        self.symbol = symbol ?? kind.defaultSymbol
        self.isCurrentBot = isCurrentBot
    }

    /// Clean unambiguous completion inserted into the composer, e.g. `#1 (Run tests on mini-m4)` or `#promise-14 (Send invoice)`.
    var insertionText: String {
        let short = TodoMention.truncatedTitle(title)
        return short.isEmpty ? token : "\(token) (\(short))"
    }
}

/// Pure `#` todo-item mention parsing, filtering, ranking, and completion rules.
enum TodoMention {
    static let maxSuggestions = 8
    static let titleTruncationLimit = 60

    /// Collapses newlines/whitespace and truncates long titles cleanly so composer text stays crisp.
    static func truncatedTitle(_ raw: String, limit: Int = titleTruncationLimit) -> String {
        let collapsed = raw
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")
        guard collapsed.count > limit else { return collapsed }
        guard limit > 1 else { return String(collapsed.prefix(limit)) }
        let prefix = String(collapsed.prefix(limit - 1)).trimmingCharacters(in: .whitespaces)
        return prefix + "…"
    }

    /// Returns the query typed after a trailing `#`, or `nil` when `#` should not trigger todo autocomplete.
    ///
    /// Rules:
    /// - Triggers ONLY when `#` is at the start of the draft or immediately preceded by whitespace/newline
    ///   (never inside URLs like `https://x.com#top`, bot disambiguators like `@Bot#1a2b3c4d`, or markdown `##`).
    /// - Stops at newlines or completed `)` (so `#promise-14 (Send invoice) ` never retriggers).
    /// - Does not trigger on `# ` (space right after `#`, e.g. a markdown heading).
    static func typedQuery(in text: String) -> String? {
        guard let hash = text.lastIndex(of: "#") else { return nil }
        if hash > text.startIndex {
            let before = text[text.index(before: hash)]
            guard before.isWhitespace || before.isNewline else { return nil }
        }
        let partial = String(text[text.index(after: hash)...])
        guard !partial.contains("\n"), !partial.contains("\r"), !partial.contains(")") else { return nil }
        if let first = partial.first, first.isWhitespace { return nil }
        return partial
    }

    /// Filters and ranks candidate todo items for `query`, sorting current-bot items first and limiting to `limit`.
    static func suggestions(for query: String, in items: [TodoMentionItem], limit: Int = maxSuggestions) -> [TodoMentionItem] {
        guard limit > 0, !items.isEmpty else { return [] }
        let q = query.lowercased()
        let qNoHash = q.hasPrefix("#") ? String(q.dropFirst()) : q

        let scored: [(index: Int, item: TodoMentionItem, matchRank: Int)] = items.enumerated().compactMap { index, item in
            if q.isEmpty {
                return (index, item, 0)
            }
            let tokenLower = item.token.lowercased()
            let tokenNoHash = tokenLower.hasPrefix("#") ? String(tokenLower.dropFirst()) : tokenLower
            let titleLower = item.title.lowercased()
            let kindRawLower = item.kind.rawValue.lowercased()
            let kindLabelLower = item.kind.label.lowercased()
            let subtitleLower = item.subtitle?.lowercased() ?? ""

            let rank: Int?
            if tokenLower == q || tokenNoHash == qNoHash {
                rank = 0
            } else if tokenLower.hasPrefix(q) || tokenNoHash.hasPrefix(qNoHash) {
                rank = 1
            } else if titleLower.hasPrefix(q) {
                rank = 2
            } else if tokenLower.contains(q) || (!qNoHash.isEmpty && tokenNoHash.contains(qNoHash)) {
                rank = 3
            } else if titleLower.contains(q) {
                rank = 4
            } else if kindRawLower.contains(qNoHash) || kindLabelLower.contains(qNoHash) {
                rank = 5
            } else if !subtitleLower.isEmpty, subtitleLower.contains(q) {
                rank = 6
            } else {
                rank = nil
            }
            guard let rank else { return nil }
            return (index, item, rank)
        }

        let sorted = scored.sorted { lhs, rhs in
            if lhs.item.isCurrentBot != rhs.item.isCurrentBot {
                return lhs.item.isCurrentBot
            }
            if lhs.matchRank != rhs.matchRank {
                return lhs.matchRank < rhs.matchRank
            }
            return lhs.index < rhs.index
        }
        return Array(sorted.prefix(limit).map(\.item))
    }

    /// Replaces the trailing `#query` with `item.insertionText + " "`.
    static func complete(_ text: String, with item: TodoMentionItem) -> String {
        guard let hash = text.lastIndex(of: "#") else { return text }
        return String(text[..<hash]) + item.insertionText + " "
    }

    /// Inserts `insertion` into `draft` (replacing an active `#query` if one is open, else appending with clean spacing).
    static func insert(_ insertion: String, into draft: String) -> String {
        if typedQuery(in: draft) != nil, let hash = draft.lastIndex(of: "#") {
            return String(draft[..<hash]) + insertion + " "
        }
        if draft.isEmpty {
            return insertion + " "
        }
        if let last = draft.last, last.isWhitespace || last.isNewline {
            return draft + insertion + " "
        }
        return draft + " " + insertion + " "
    }
}

/// Keyboard state for the `#` todo-item mention popup in `ComposerView` (mirrors `MentionMenu`).
@Observable final class TodoMentionMenu {
    enum Action: Equatable {
        case highlight(TodoMentionItem)
        case insert(TodoMentionItem)
        case dismiss
        case unhandled
    }

    private(set) var active: String?
    private(set) var dismissed: String?

    func reset() {
        active = nil
        dismissed = nil
    }

    func handle(key: UInt16, choices: [TodoMentionItem], selected: TodoMentionItem, draft: String) -> Action {
        switch key {
        case 125, 126: // Down, Up
            guard let index = choices.firstIndex(of: selected) else { return .unhandled }
            let step = key == 125 ? 1 : choices.count - 1
            let next = choices[(index + step) % choices.count]
            active = next.id
            return .highlight(next)
        case 36, 76, 48: // Return, keypad Enter, Tab
            return .insert(selected)
        case 53: // Escape
            dismissed = draft
            return .dismiss
        default:
            return .unhandled
        }
    }
}
