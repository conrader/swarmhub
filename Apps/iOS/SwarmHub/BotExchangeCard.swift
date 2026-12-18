import Foundation
import SwiftUI
import UIKit

/// Structured representation of an inter-bot exchange rendered in iOS chat history.
/// Mirrors macOS `BotExchangeInfo` (`Sources/AgentApp/Views/BotExchangeCard.swift`)
/// and `HerdrPassedOn` (`Sources/AgentApp/Backends/HerdrPassedOn.swift`).
struct BotExchangeInfo: Equatable, Sendable {
    struct DedupeKey: Hashable, Sendable {
        let exchangeID: Int
        let isReply: Bool
    }

    let from: String
    let fromID: String?
    let to: String
    let toID: String?
    let kind: String
    let state: String?
    let wakes: Bool
    let body: String
    let exchangeID: Int?
    let aboutID: Int?
    let isReply: Bool

    init(
        from: String,
        fromID: String? = nil,
        to: String,
        toID: String? = nil,
        kind: String,
        state: String? = nil,
        wakes: Bool,
        body: String,
        exchangeID: Int? = nil,
        aboutID: Int? = nil,
        isReply: Bool = false
    ) {
        self.from = from
        self.fromID = fromID
        self.to = to
        self.toID = toID
        self.kind = kind
        self.state = state
        self.wakes = wakes
        self.body = body
        self.exchangeID = exchangeID
        self.aboutID = aboutID
        self.isReply = isReply
    }

    /// Creates structured exchange info from a server `BotHistory.Entry` (`kind == "message"`).
    init(entry: BotHistory.Entry, exchange: BotHistory.Exchange) {
        let normalizedKind = exchange.kind.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let rawBody = exchange.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? entry.text
            : exchange.text
        self.init(
            from: exchange.from.name.trimmingCharacters(in: .whitespacesAndNewlines),
            fromID: exchange.from.id,
            to: exchange.to.name.trimmingCharacters(in: .whitespacesAndNewlines),
            toID: exchange.to.id,
            kind: normalizedKind,
            state: exchange.state.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : exchange.state,
            wakes: exchange.resolvedWakes(notify: entry.notify),
            body: Self.cleanBody(rawBody),
            exchangeID: exchange.id,
            aboutID: exchange.about,
            isReply: normalizedKind == "reply" || normalizedKind == "decline"
        )
    }

    /// Canonical keys used to deduplicate an exchange present in both the session journal
    /// (`/api/history/...`) and the bot feed (`/api/bots/history`).
    var dedupeKeys: [DedupeKey] {
        var keys: [DedupeKey] = []
        if let exchangeID {
            keys.append(DedupeKey(exchangeID: exchangeID, isReply: isReply))
        }
        if isReply, let aboutID {
            keys.append(DedupeKey(exchangeID: aboutID, isReply: true))
        }
        return keys
    }

    /// Returns a copy with `to` filled in when the journal row didn't carry the receiver name.
    func withFallbackReceiver(_ name: String) -> BotExchangeInfo {
        let target = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard to.isEmpty, !target.isEmpty else { return self }
        return BotExchangeInfo(
            from: from,
            fromID: fromID,
            to: target,
            toID: toID,
            kind: kind,
            state: state,
            wakes: wakes,
            body: body,
            exchangeID: exchangeID,
            aboutID: aboutID,
            isReply: isReply
        )
    }

    /// Parses `"From → To · Kind"` into its components (matching macOS `BotExchangeInfo.parseLegacyTitle`).
    static func parseLegacyTitle(_ title: String) -> (from: String, to: String, kind: String) {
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

    /// Strips leading `"FIRST run: ... bot accept <id>\n"` wrapper on hand-off tasks, including when
    /// deferred riders, playbooks, or standing notes immediately follow it (`HerdrWorkspace/src/bots/desk.rs`).
    static func stripFirstRunPrefix(_ text: String) -> String {
        guard text.hasPrefix("FIRST run: "),
              let newline = text.firstIndex(of: "\n") else { return text }
        let rest = String(text[text.index(after: newline)...])
        let workspaceStarts = [
            "[Message from the bot ",
            "[Answer from the bot ",
            "[Report from the bot ",
            "[Open hand-off, from SwarmHub]",
            "[From SwarmHub]",
            "[Standing Rules",
            "[Matched Playbook: ",
            "[SwarmHub ",
            "Standing instructions for this whole conversation:\n",
            "Messages from other bots (no reply needed):\n",
            "SwarmHub notices (no reply needed):\n",
            "Open hand-offs given back to you after your session ended (they need your report):\n",
            "Read the full task with MCP bot_delivery_read",
        ]
        if workspaceStarts.contains(where: { rest.hasPrefix($0) }) {
            return rest
        }
        return text
    }

    /// Parses an inter-bot task recorded in `/api/history/...` (`HerdrWorkspace/src/bots/notes.rs`).
    static func parseJournalTask(_ rawText: String, receiverName: String = "") -> BotExchangeInfo? {
        let text = stripFirstRunPrefix(rawText).trimmingCharacters(in: .whitespacesAndNewlines)
        guard text.hasPrefix("["), let close = text.firstIndex(of: "]") else { return nil }
        let inside = String(text[text.index(after: text.startIndex)..<close])
        let afterBracket = String(text[text.index(after: close)...])

        let receiver = receiverName.trimmingCharacters(in: .whitespacesAndNewlines)

        // 1. [Message from the bot <From>, passed on by SwarmHub] <kind> #<id>\n<body>...
        if let from = extractPassedOnSender(inside, prefix: "Message from the bot ") {
            let (kind, id, restBody) = parseMessageHeaderSuffix(afterBracket)
            let normalizedKind = normalizeKind(kind)
            let effectiveKind = normalizedKind.isEmpty ? "tell" : normalizedKind
            return BotExchangeInfo(
                from: from,
                to: receiver,
                kind: effectiveKind,
                wakes: BotHistory.Exchange.inferredWakes(kind: effectiveKind, notify: false),
                body: cleanBody(restBody),
                exchangeID: id,
                isReply: false
            )
        }

        // 2. [Answer from the bot <From>, passed on by SwarmHub] to your ask #<id>\n<body>...
        if let from = extractPassedOnSender(inside, prefix: "Answer from the bot ") {
            let (id, restBody) = parseReplyHeaderSuffix(afterBracket, marker: "to your ask")
            return BotExchangeInfo(
                from: from,
                to: receiver,
                kind: "reply",
                wakes: true,
                body: cleanBody(restBody),
                exchangeID: id,
                aboutID: id,
                isReply: true
            )
        }

        // 3. [Report from the bot <From>, passed on by SwarmHub] on your hand-off #<id>\n<body>...
        if let from = extractPassedOnSender(inside, prefix: "Report from the bot ") {
            let (id, restBody) = parseReplyHeaderSuffix(afterBracket, marker: "on your hand-off")
            return BotExchangeInfo(
                from: from,
                to: receiver,
                kind: "reply",
                wakes: true,
                body: cleanBody(restBody),
                exchangeID: id,
                aboutID: id,
                isReply: true
            )
        }

        // 4. [Open hand-off, from SwarmHub] You were working on hand-off #<id> from <From>: <body>
        if inside == "Open hand-off, from SwarmHub" {
            let trimmedRest = afterBracket.trimmingCharacters(in: .whitespacesAndNewlines)
            if let regex = try? NSRegularExpression(pattern: #"^You were working on hand-off #(\d+) from ([^:\n]+):\s*([\s\S]*)$"#),
               let match = regex.firstMatch(in: trimmedRest, range: NSRange(trimmedRest.startIndex..., in: trimmedRest)),
               let idRange = Range(match.range(at: 1), in: trimmedRest),
               let fromRange = Range(match.range(at: 2), in: trimmedRest),
               let bodyRange = Range(match.range(at: 3), in: trimmedRest) {
                let id = Int(trimmedRest[idRange])
                let from = String(trimmedRest[fromRange]).trimmingCharacters(in: .whitespacesAndNewlines)
                let body = cleanBody(String(trimmedRest[bodyRange]))
                return BotExchangeInfo(
                    from: from,
                    to: receiver,
                    kind: "handoff",
                    wakes: true,
                    body: body,
                    exchangeID: id,
                    isReply: false
                )
            }
        }

        // 5. [From SwarmHub] <From> declined your <ask|hand-off> #<id>. Its reason: <reason>
        if inside == "From SwarmHub" {
            let trimmedRest = afterBracket.trimmingCharacters(in: .whitespacesAndNewlines)
            if let regex = try? NSRegularExpression(pattern: #"^([^\n]+?) declined your (ask|hand-off|handoff) #(\d+)\.\s*Its reason:\s*([\s\S]*)$"#),
               let match = regex.firstMatch(in: trimmedRest, range: NSRange(trimmedRest.startIndex..., in: trimmedRest)),
               let fromRange = Range(match.range(at: 1), in: trimmedRest),
               let idRange = Range(match.range(at: 3), in: trimmedRest),
               let reasonRange = Range(match.range(at: 4), in: trimmedRest) {
                let from = String(trimmedRest[fromRange]).trimmingCharacters(in: .whitespacesAndNewlines)
                let id = Int(trimmedRest[idRange])
                let body = cleanBody(String(trimmedRest[reasonRange]))
                return BotExchangeInfo(
                    from: from,
                    to: receiver,
                    kind: "decline",
                    wakes: true,
                    body: body,
                    exchangeID: id,
                    aboutID: id,
                    isReply: true
                )
            }
        }

        // 6. Riding passive message: [Message from <From>] <body>
        if inside.hasPrefix("Message from "), !inside.hasPrefix("Message from the bot ") {
            let from = String(inside.dropFirst("Message from ".count))
                .replacingOccurrences(of: ", passed on by SwarmHub", with: "")
                .replacingOccurrences(of: ", from SwarmHub", with: "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !from.isEmpty {
                return BotExchangeInfo(
                    from: from,
                    to: receiver,
                    kind: "tell",
                    wakes: false,
                    body: cleanBody(afterBracket),
                    exchangeID: nil,
                    isReply: false
                )
            }
        }

        return nil
    }

    private static func extractPassedOnSender(_ inside: String, prefix: String) -> String? {
        guard inside.hasPrefix(prefix) else { return nil }
        let stripped = inside
            .dropFirst(prefix.count)
            .replacingOccurrences(of: ", passed on by SwarmHub", with: "")
            .replacingOccurrences(of: ", from SwarmHub", with: "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return stripped.isEmpty ? nil : stripped
    }

    private static func parseMessageHeaderSuffix(_ afterBracket: String) -> (kind: String, id: Int?, body: String) {
        let lines = afterBracket.components(separatedBy: "\n")
        let firstLine = lines.first?.trimmingCharacters(in: .whitespaces) ?? ""
        let remainder = lines.dropFirst().joined(separator: "\n")

        if let regex = try? NSRegularExpression(pattern: #"^(ask|tell|hand-off|handoff|accept|reply|decline)\s+#(\d+)$"#, options: .caseInsensitive),
           let match = regex.firstMatch(in: firstLine, range: NSRange(firstLine.startIndex..., in: firstLine)),
           let kindRange = Range(match.range(at: 1), in: firstLine),
           let idRange = Range(match.range(at: 2), in: firstLine) {
            return (String(firstLine[kindRange]), Int(firstLine[idRange]), remainder)
        }
        if firstLine.isEmpty {
            return ("", nil, remainder)
        }
        return ("", nil, afterBracket)
    }

    private static func parseReplyHeaderSuffix(_ afterBracket: String, marker: String) -> (id: Int?, body: String) {
        let lines = afterBracket.components(separatedBy: "\n")
        let firstLine = lines.first?.trimmingCharacters(in: .whitespaces) ?? ""
        let remainder = lines.dropFirst().joined(separator: "\n")

        let escaped = NSRegularExpression.escapedPattern(for: marker)
        if let regex = try? NSRegularExpression(pattern: #"^\#(escaped)\s+#(\d+)$"#, options: .caseInsensitive),
           let match = regex.firstMatch(in: firstLine, range: NSRange(firstLine.startIndex..., in: firstLine)),
           let idRange = Range(match.range(at: 1), in: firstLine) {
            return (Int(firstLine[idRange]), remainder)
        }
        if firstLine.isEmpty {
            return (nil, remainder)
        }
        return (nil, afterBracket)
    }

    private static func normalizeKind(_ raw: String) -> String {
        switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "hand-off", "handoff": "handoff"
        default: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        }
    }

    /// Strips agent-only instructions appended by the workspace server (`HerdrWorkspace/src/bots/notes.rs`)
    /// so only the human-readable inter-bot message body is shown, matching macOS `HerdrPassedOn`.
    static func cleanBody(_ text: String) -> String {
        var kept: [String] = []
        let lines = text.components(separatedBy: "\n")
        for line in lines {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed == "---"
                || trimmed == "Standing instructions for this whole conversation:"
                || trimmed.hasPrefix("[SwarmHub notes for the bot")
                || trimmed.hasPrefix("[SwarmHub current state]")
                || trimmed.hasPrefix("Open persistent Todos (use `todo_list` for the queue):") {
                break
            }
            if isAgentInstructionLine(trimmed) {
                continue
            }
            kept.append(line)
        }
        return kept.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func isAgentInstructionLine(_ trimmed: String) -> Bool {
        if trimmed == "No reply needed." { return true }
        let prefixes = [
            "The person did not write this.",
            "(The person did not write this.",
            "(This is ",
            "(For your information:",
            "(Do not send it ",
            "(Your session ended before ",
            "Before acting, recover the original user decision",
            "Before finishing your turn,",
            "Background notices (for context;",
            "Other bots here:",
            "No reply is needed",
        ]
        if prefixes.contains(where: { trimmed.hasPrefix($0) }) { return true }
        if trimmed.hasPrefix("(") && (
            trimmed.contains(" needs an answer. The person did not write this")
            || trimmed.contains(" asks you to take this work over. The person did not write this")
            || trimmed.contains(" took this work over from you and reports its result.")
        ) {
            return true
        }
        return false
    }

    var kindLabel: String {
        Self.displayKind(kind)
    }

    static func displayKind(_ kind: String) -> String {
        switch kind.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "ask": "Ask"
        case "handoff", "hand-off": "Hand-off"
        case "reply": "Reply"
        case "decline": "Decline"
        case "accept": "Accept"
        case "tell": "Tell"
        case "": ""
        default: kind.capitalized
        }
    }

    var deliveryLabel: String {
        Self.deliveryLabel(wakes: wakes)
    }

    var deliverySymbol: String {
        Self.deliverySymbol(wakes: wakes)
    }

    static func deliveryLabel(wakes: Bool) -> String {
        wakes ? "Wakes bot" : "For bot info"
    }

    static func deliverySymbol(wakes: Bool) -> String {
        wakes ? "bolt.fill" : "info.circle"
    }

    var routeTitle: String {
        if !from.isEmpty && !to.isEmpty { return "\(from) → \(to)" }
        return !from.isEmpty ? from : to
    }

    static let summaryLength = 110

    var summary: String {
        Self.firstSentence(of: body)
    }

    /// The folded preview at several word-cut lengths, longest first (exact macOS `BotExchangeInfo.summaries`).
    var summaries: [String] {
        var seen: Set<String> = []
        return [Self.summaryLength, 90, 72, 56, 42, 30, 20]
            .map { Self.firstSentence(of: body, limit: $0) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
    }

    /// First readable sentence cut at a word boundary, matching macOS `HerdrPassedOn.firstSentence`.
    static func firstSentence(of text: String, limit: Int = summaryLength) -> String {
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

    var accessibilityHeaderLabel: String {
        var parts: [String] = []
        if !from.isEmpty && !to.isEmpty {
            parts.append("\(from) to \(to)")
        } else if !routeTitle.isEmpty {
            parts.append(routeTitle)
        }
        if !kindLabel.isEmpty { parts.append(kindLabel) }
        parts.append(deliveryLabel)
        if !summary.isEmpty { parts.append(summary) }
        return parts.joined(separator: ". ")
    }
}

/// Visual tokens matching macOS `AppColor` / `Palette` / `BotTint` for pixel-accurate `BotExchangeCard` styling on iOS.
enum BotExchangePalette {
    static let card = adaptive(light: 0xF8F9FB, dark: 0x17171D)
    static let separator = adaptive(light: 0xDCDDE0, dark: 0x303037)
    static let secondaryText = adaptive(light: 0x494D57, dark: 0xB4B7C2)
    static let caution = adaptive(light: 0x9A5B0A, dark: 0xE8B25C)
    static let fallbackInk = adaptive(light: 0x5C5F4C, dark: 0x8C8F78)

    static func adaptive(light: UInt32, dark: UInt32) -> Color {
        Color(uiColor: UIColor { traits in
            let hex = traits.userInterfaceStyle == .dark ? dark : light
            return UIColor(
                red: CGFloat((hex >> 16) & 0xFF) / 255,
                green: CGFloat((hex >> 8) & 0xFF) / 255,
                blue: CGFloat(hex & 0xFF) / 255,
                alpha: 1
            )
        })
    }

    /// Readable bot ink color derived from its shared `AvatarLook`, matching macOS `Bot.colours.ink`.
    static func ink(for avatar: BotListModel.Avatar?) -> Color? {
        guard let avatar else { return nil }
        switch avatar.look {
        case .mark(_, let colour):
            return ink(for: colour)
        case .classic:
            if let hex = avatar.accent, let parsed = parseHex(hex) {
                return adaptive(light: parsed, dark: parsed)
            }
            return adaptive(light: 0x2563EB, dark: 0x5B93FF)
        }
    }

    static func ink(for colour: AvatarColour) -> Color {
        switch colour {
        case .black: adaptive(light: 0x4A3F2B, dark: 0xEDE8D6)
        case .gray: adaptive(light: 0x5A5240, dark: 0xBDB8A2)
        case .brown: adaptive(light: 0x7A512A, dark: 0xC99E76)
        case .red: adaptive(light: 0xBF263B, dark: 0xF48592)
        case .orange: adaptive(light: 0xB55010, dark: 0xF59B60)
        case .yellow: adaptive(light: 0x966000, dark: 0xF2B84F)
        case .green: adaptive(light: 0x117A4C, dark: 0x5AD19B)
        case .cyan: adaptive(light: 0x0B786B, dark: 0x52CFC0)
        case .blue: adaptive(light: 0x2065BD, dark: 0x6EB0FA)
        case .violet: adaptive(light: 0x6C44C4, dark: 0xB399F8)
        case .magenta: adaptive(light: 0xBA2B76, dark: 0xF584BC)
        }
    }

    private static func parseHex(_ hex: String) -> UInt32? {
        let digits = hex.hasPrefix("#") ? String(hex.dropFirst()) : hex
        guard digits.count == 6 else { return nil }
        return UInt32(digits, radix: 16)
    }
}

/// Resolved visual identity for one party (sender or receiver) of a `BotExchangeCardView`.
struct BotExchangePartyLook: Equatable, Sendable {
    let botID: String
    let avatar: BotListModel.Avatar
}

/// Compact pill clearly distinguishing wake-up inter-bot messages from passive informational ones.
/// Matches macOS `BotExchangeDeliveryBadge`.
struct BotExchangeDeliveryBadge: View, Equatable {
    let wakes: Bool

    var body: some View {
        let label = BotExchangeInfo.deliveryLabel(wakes: wakes)
        let symbol = BotExchangeInfo.deliverySymbol(wakes: wakes)
        HStack(spacing: 3) {
            Image(systemName: symbol)
                .font(.system(size: 9, weight: wakes ? .bold : .semibold))
            Text(label)
                .font(.caption2.weight(wakes ? .semibold : .medium))
                .lineLimit(1)
        }
        .foregroundStyle(wakes ? BotExchangePalette.caution : BotExchangePalette.secondaryText)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(
            Capsule().fill(wakes ? BotExchangePalette.caution.opacity(0.16) : Color.primary.opacity(0.06))
        )
        .overlay(
            Capsule().strokeBorder(
                wakes ? BotExchangePalette.caution.opacity(0.35) : BotExchangePalette.separator,
                lineWidth: 0.75
            )
        )
        .fixedSize()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(label)
    }
}

/// Collapsible native iOS card for inter-bot exchanges in chat history, matching macOS `BotExchangeCard`.
struct BotExchangeCardView: View, Equatable {
    let info: BotExchangeInfo
    let time: String
    let sender: BotExchangePartyLook?
    let receiver: BotExchangePartyLook?
    let isOpen: Bool
    let toggle: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private static let avatarSize: CGFloat = 28
    private static let headerGap: CGFloat = 10
    private static let maxCardWidth: CGFloat = 560

    nonisolated static func == (lhs: BotExchangeCardView, rhs: BotExchangeCardView) -> Bool {
        lhs.info == rhs.info
            && lhs.time == rhs.time
            && lhs.sender == rhs.sender
            && lhs.receiver == rhs.receiver
            && lhs.isOpen == rhs.isOpen
    }

    private var senderInk: Color {
        BotExchangePalette.ink(for: sender?.avatar) ?? .primary
    }

    private var receiverInk: Color {
        BotExchangePalette.ink(for: receiver?.avatar) ?? .primary
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 14, style: .continuous)
        VStack(alignment: .leading, spacing: 3) {
            VStack(alignment: .leading, spacing: 0) {
                Button {
                    withAnimation(reduceMotion ? nil : .easeOut(duration: 0.18)) {
                        toggle()
                    }
                } label: {
                    header
                        .padding(.leading, info.wakes ? 14 : 10)
                        .padding(.trailing, 10)
                        .padding(.vertical, 8)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(info.accessibilityHeaderLabel)
                .accessibilityValue(isOpen ? "Unfolded" : "Folded")
                .accessibilityHint(isOpen ? "Fold the message" : "Show the whole message")
                .accessibilityAddTraits(.isButton)
                .accessibilityIdentifier("chat.bot_exchange")

                if isOpen, !info.body.isEmpty {
                    Text(TranscriptRenderCache.inlineMarkdown(info.body))
                        .font(.callout)
                        .lineSpacing(2)
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.leading, Self.avatarSize + Self.headerGap + (info.wakes ? 14 : 10))
                        .padding(.trailing, 16)
                        .padding(.bottom, 10)
                        .transition(.opacity)
                }
            }
            .frame(maxWidth: Self.maxCardWidth, alignment: .leading)
            .background(info.wakes ? BotExchangePalette.caution.opacity(0.08) : Color.clear, in: shape)
            .background(BotExchangePalette.card, in: shape)
            .overlay(alignment: .leading) {
                if info.wakes {
                    Capsule()
                        .fill(BotExchangePalette.caution)
                        .frame(width: 3)
                        .padding(.vertical, 8)
                        .padding(.leading, 5)
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
            .overlay(
                shape.strokeBorder(
                    info.wakes ? BotExchangePalette.caution.opacity(0.45) : BotExchangePalette.separator,
                    lineWidth: 1
                )
                .allowsHitTesting(false)
            )

            if !time.isEmpty {
                Text(time)
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                    .monospacedDigit()
                    .padding(.leading, 4)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var header: some View {
        HStack(alignment: .center, spacing: Self.headerGap) {
            if let sender {
                BotMark(botID: sender.botID, avatar: sender.avatar, size: Self.avatarSize, working: false)
            } else {
                Image(systemName: info.wakes ? "bolt.horizontal.circle" : "arrow.left.arrow.right")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(info.wakes ? BotExchangePalette.caution : BotExchangePalette.fallbackInk)
                    .frame(width: Self.avatarSize, height: Self.avatarSize)
                    .background(
                        Circle().fill(info.wakes ? BotExchangePalette.caution.opacity(0.16) : Color.primary.opacity(0.07))
                    )
                    .accessibilityHidden(true)
            }

            VStack(alignment: .leading, spacing: 3) {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .center, spacing: 6) {
                        routeView.fixedSize(horizontal: true, vertical: false)
                        badgesView
                    }
                    VStack(alignment: .leading, spacing: 3) {
                        routeView
                        badgesView
                    }
                }

                if !isOpen, !info.summary.isEmpty {
                    ViewThatFits(in: .horizontal) {
                        ForEach(info.summaries, id: \.self) { line in
                            Text(line)
                                .font(.callout)
                                .foregroundStyle(info.wakes ? AnyShapeStyle(.primary) : AnyShapeStyle(BotExchangePalette.secondaryText))
                                .lineLimit(1)
                                .fixedSize()
                        }
                        Text(info.summaries.last ?? "")
                            .font(.callout)
                            .foregroundStyle(info.wakes ? AnyShapeStyle(.primary) : AnyShapeStyle(BotExchangePalette.secondaryText))
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
            }

            Spacer(minLength: 6)

            Image(systemName: "chevron.right")
                .font(.system(size: 11, weight: .bold))
                .foregroundStyle(info.wakes ? BotExchangePalette.caution : BotExchangePalette.secondaryText)
                .rotationEffect(.degrees(isOpen ? 90 : 0))
                .frame(width: 22, height: 22)
                .background(
                    Circle().fill(info.wakes ? BotExchangePalette.caution.opacity(0.14) : Color.primary.opacity(0.06))
                )
                .accessibilityHidden(true)
        }
    }

    @ViewBuilder
    private var badgesView: some View {
        HStack(alignment: .center, spacing: 5) {
            if !info.kindLabel.isEmpty {
                Text(info.kindLabel)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(BotExchangePalette.secondaryText)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(Color.primary.opacity(0.06)))
                    .fixedSize()
            }
            BotExchangeDeliveryBadge(wakes: info.wakes)
        }
    }

    @ViewBuilder
    private var routeView: some View {
        if !info.from.isEmpty && !info.to.isEmpty {
            HStack(spacing: 4) {
                Text(info.from)
                    .foregroundStyle(senderInk)
                Text("→")
                    .foregroundStyle(BotExchangePalette.secondaryText)
                Text(info.to)
                    .foregroundStyle(receiverInk)
            }
            .font(.caption.weight(.semibold))
            .lineLimit(1)
        } else {
            Text(info.routeTitle)
                .font(.caption.weight(.semibold))
                .foregroundStyle(senderInk)
                .lineLimit(1)
        }
    }
}
