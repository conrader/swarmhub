import Foundation

/// One participant (sender or receiver) in an inter-bot exchange.
public struct BotExchangeParty: Codable, Sendable, Equatable, Hashable {
    public var id: String?
    public let name: String

    public init(id: String? = nil, name: String) {
        self.id = id
        self.name = name
    }
}

/// Structured inter-bot exchange message decoded from `/api/bots/history` or `/api/bots/exchanges`.
public struct BotExchange: Codable, Sendable, Equatable, Identifiable {
    public let id: Int
    public let from: BotExchangeParty
    public let to: BotExchangeParty
    public let kind: String
    public var state: String
    public var text: String
    public var about: Int?
    public var wakes: Bool?

    public enum CodingKeys: String, CodingKey {
        case id, from, to, kind, state, text, about, wakes
    }

    public init(
        id: Int,
        from: BotExchangeParty,
        to: BotExchangeParty,
        kind: String,
        state: String = "",
        text: String = "",
        about: Int? = nil,
        wakes: Bool? = nil
    ) {
        self.id = id
        self.from = from
        self.to = to
        self.kind = kind
        self.state = state
        self.text = text
        self.about = about
        self.wakes = wakes
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        from = try c.decode(BotExchangeParty.self, forKey: .from)
        to = try c.decode(BotExchangeParty.self, forKey: .to)
        kind = try c.decode(String.self, forKey: .kind)
        state = try c.decodeIfPresent(String.self, forKey: .state) ?? ""
        text = try c.decodeIfPresent(String.self, forKey: .text) ?? ""
        about = try c.decodeIfPresent(Int.self, forKey: .about)
        wakes = try c.decodeIfPresent(Bool.self, forKey: .wakes)
    }

    public var title: String {
        "\(from.name) → \(to.name) · \(kind.capitalized)"
    }

    /// Whether this inter-bot message wakes the receiving bot vs is passive/informational.
    /// Uses the server's `wakes` field when present and falls back cleanly for older servers.
    public func resolvedWakes(notify: Bool = false) -> Bool {
        if let wakes { return wakes }
        return Self.inferredWakes(kind: kind, notify: notify)
    }

    public static func inferredWakes(kind: String, notify: Bool = false) -> Bool {
        switch kind.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "ask", "handoff", "hand-off", "reply", "decline": true
        case "tell": notify
        case "accept": false
        default: false
        }
    }
}

/// Shared pure-Swift formatting and presentation rules for inter-bot exchange cards across macOS and iOS.
public enum BotExchangePresentation {
    /// The longest a folded summary line gets before being cut at a word boundary.
    public static let summaryLength = 110

    /// Parses `"From → To · Kind"` into its components.
    public static func parseLegacyTitle(_ title: String) -> (from: String, to: String, kind: String) {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let routePart: String
        let kindPart: String
        if let dotRange = trimmed.range(of: " · ", options: .backwards) {
            routePart = String(trimmed[..<dotRange.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
            kindPart = String(trimmed[dotRange.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        } else {
            routePart = trimmed
            kindPart = ""
        }

        if let arrowRange = routePart.range(of: " → ") {
            let from = String(routePart[..<arrowRange.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
            let to = String(routePart[arrowRange.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            return (from, to, kindPart.lowercased())
        }
        return (routePart, "", kindPart.lowercased())
    }

    public static func displayKind(_ kind: String) -> String {
        switch kind.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "ask": SwarmHubL10n.tr("Ask")
        case "handoff", "hand-off": SwarmHubL10n.tr("Hand-off")
        case "reply": SwarmHubL10n.tr("Reply")
        case "decline": SwarmHubL10n.tr("Decline")
        case "accept": SwarmHubL10n.tr("Accept")
        case "tell": SwarmHubL10n.tr("Tell")
        case "": ""
        default: kind.capitalized
        }
    }

    public static func deliveryLabel(wakes: Bool) -> String {
        wakes ? SwarmHubL10n.tr("Wakes bot") : SwarmHubL10n.tr("For bot info")
    }

    public static func deliverySymbol(wakes: Bool) -> String {
        wakes ? "bolt.fill" : "info.circle"
    }

    public static func deliveryTooltip(wakes: Bool, recipient: String) -> String {
        let target = recipient.trimmingCharacters(in: .whitespacesAndNewlines)
        if wakes {
            return target.isEmpty
                ? SwarmHubL10n.tr("Wakes the receiving bot immediately to handle this")
                : SwarmHubL10n.tr("Wakes %@ immediately to handle this", target)
        } else {
            return target.isEmpty
                ? SwarmHubL10n.tr("Shared for context — does not wake the receiving bot")
                : SwarmHubL10n.tr("Shared for context — does not wake %@", target)
        }
    }

    public static func routeTitle(from: String, to: String) -> String {
        if !from.isEmpty && !to.isEmpty { return "\(from) → \(to)" }
        return !from.isEmpty ? from : to
    }

    /// First readable sentence cut at a word boundary, stripping leading markdown block markers.
    public static func firstSentence(of text: String, limit: Int = summaryLength) -> String {
        let lines = text.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
        guard var line = lines.first(where: { line in line.contains { $0.isLetter || $0.isNumber } }) else { return "" }
        line = line.replacingOccurrences(of: #"^(#{1,6}\s+|[-*+]\s+|>\s*|\d+[.)]\s+)"#, with: "", options: .regularExpression)
        line = line.replacingOccurrences(of: #"(\*\*|__|`)"#, with: "", options: .regularExpression)
        if line.count > limit / 2,
           let sentence = line.range(of: #"^.{20,}?[.!?](?=\s+\S)"#, options: .regularExpression),
           line[sentence].count <= limit {
            return String(line[sentence])
        }
        guard line.count > limit else { return line }
        let head = line.prefix(limit)
        let cut = head.lastIndex(where: \.isWhitespace).map { head[..<$0] } ?? head
        return cut.trimmingCharacters(in: CharacterSet(charactersIn: " ,;:-–—")) + "…"
    }

    /// The folded preview at several word-cut lengths, longest first.
    public static func summaries(of body: String) -> [String] {
        var seen: Set<String> = []
        return [summaryLength, 90, 72, 56, 42, 30, 20]
            .map { firstSentence(of: body, limit: $0) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
    }

    public static func accessibilityHeaderLabel(
        from: String,
        to: String,
        kindLabel: String,
        deliveryLabel: String,
        summary: String
    ) -> String {
        var parts: [String] = []
        let route = routeTitle(from: from, to: to)
        if !from.isEmpty && !to.isEmpty {
            parts.append(SwarmHubL10n.tr("%@ to %@", from, to))
        } else if !route.isEmpty {
            parts.append(route)
        }
        if !kindLabel.isEmpty { parts.append(kindLabel) }
        parts.append(deliveryLabel)
        if !summary.isEmpty { parts.append(summary) }
        return parts.joined(separator: ". ")
    }
}
