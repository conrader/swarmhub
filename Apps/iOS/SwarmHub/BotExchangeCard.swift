import Foundation
import SwarmHubUI
import SwiftUI
import UIKit

/// Structured representation of an inter-bot exchange rendered in iOS chat history.
/// Mirrors macOS `BotExchangeInfo` (`Sources/AgentApp/Views/BotExchangeCard.swift`)
/// and `HerdrPassedOn` (`Sources/AgentApp/Backends/HerdrPassedOn.swift`).
struct BotExchangeInfo: Equatable, Sendable {
    typealias DedupeKey = BotExchangeDedupeKey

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
        BotExchangeDedupeKey.keys(exchangeID: exchangeID, aboutID: aboutID, isReply: isReply)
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
        BotExchangePresentation.parseLegacyTitle(title)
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
            Transcript.launchMessagePrefix,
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
            if let match = Self.openHandoffRegex.firstMatch(in: trimmedRest, range: NSRange(trimmedRest.startIndex..., in: trimmedRest)),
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
            if let match = Self.declineRegex.firstMatch(in: trimmedRest, range: NSRange(trimmedRest.startIndex..., in: trimmedRest)),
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

    private static let openHandoffRegex = try! NSRegularExpression(pattern: #"^You were working on hand-off #(\d+) from ([^:\n]+):\s*([\s\S]*)$"#)
    private static let declineRegex = try! NSRegularExpression(pattern: #"^([^\n]+?) declined your (ask|hand-off|handoff) #(\d+)\.\s*Its reason:\s*([\s\S]*)$"#)
    private static let messageHeaderSuffixRegex = try! NSRegularExpression(pattern: #"^(ask|tell|hand-off|handoff|accept|reply|decline)\s+#(\d+)$"#, options: .caseInsensitive)
    private static let askReplySuffixRegex = try! NSRegularExpression(pattern: #"^to your ask\s+#(\d+)$"#, options: .caseInsensitive)
    private static let handoffReplySuffixRegex = try! NSRegularExpression(pattern: #"^on your hand-off\s+#(\d+)$"#, options: .caseInsensitive)

    private static func parseMessageHeaderSuffix(_ afterBracket: String) -> (kind: String, id: Int?, body: String) {
        let lines = afterBracket.components(separatedBy: "\n")
        let firstLine = lines.first?.trimmingCharacters(in: .whitespaces) ?? ""
        let remainder = lines.dropFirst().joined(separator: "\n")

        if let match = Self.messageHeaderSuffixRegex.firstMatch(in: firstLine, range: NSRange(firstLine.startIndex..., in: firstLine)),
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

        let regex: NSRegularExpression? = switch marker {
        case "to your ask": Self.askReplySuffixRegex
        case "on your hand-off": Self.handoffReplySuffixRegex
        default: try? NSRegularExpression(pattern: #"^\#(NSRegularExpression.escapedPattern(for: marker))\s+#(\d+)$"#, options: .caseInsensitive)
        }
        if let regex,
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
        BotExchangePresentation.displayKind(kind)
    }

    static func displayKind(_ kind: String) -> String {
        BotExchangePresentation.displayKind(kind)
    }

    var deliveryLabel: String {
        BotExchangePresentation.deliveryLabel(wakes: wakes)
    }

    var deliverySymbol: String {
        BotExchangePresentation.deliverySymbol(wakes: wakes)
    }

    static func deliveryLabel(wakes: Bool) -> String {
        BotExchangePresentation.deliveryLabel(wakes: wakes)
    }

    static func deliverySymbol(wakes: Bool) -> String {
        BotExchangePresentation.deliverySymbol(wakes: wakes)
    }

    var routeTitle: String {
        BotExchangePresentation.routeTitle(from: from, to: to)
    }

    static let summaryLength = BotExchangePresentation.summaryLength

    var summary: String {
        BotExchangePresentation.firstSentence(of: body)
    }

    /// The folded preview at several word-cut lengths, longest first (exact macOS `BotExchangeInfo.summaries`).
    var summaries: [String] {
        BotExchangePresentation.summaries(of: body)
    }

    /// First readable sentence cut at a word boundary, matching macOS `HerdrPassedOn.firstSentence`.
    static func firstSentence(of text: String, limit: Int = summaryLength) -> String {
        BotExchangePresentation.firstSentence(of: text, limit: limit)
    }

    var accessibilityHeaderLabel: String {
        BotExchangePresentation.accessibilityHeaderLabel(
            from: from,
            to: to,
            kindLabel: kindLabel,
            deliveryLabel: deliveryLabel,
            summary: summary
        )
    }
}

/// Avatar ink helpers matching macOS `BotTint` for `BotExchangeCardView` on iOS.
/// Card surface, caution, separator, and text tokens come from shared `SwarmHubPalette` (`SwarmHubUI`).
enum BotExchangePalette {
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
/// Delegates to `SharedBotExchangeDeliveryBadge` (`SwarmHubUI`).
struct BotExchangeDeliveryBadge: View, Equatable {
    let wakes: Bool

    var body: some View {
        SharedBotExchangeDeliveryBadge(wakes: wakes)
    }
}

/// Collapsible native iOS card for inter-bot exchanges in chat history, backed by `SharedBotExchangeCard` (`SwarmHubUI`).
struct BotExchangeCardView: View, Equatable {
    let info: BotExchangeInfo
    let time: String
    let sender: BotExchangePartyLook?
    let receiver: BotExchangePartyLook?
    let isOpen: Bool
    let toggle: () -> Void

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
        SharedBotExchangeCard(
            from: info.from,
            to: info.to,
            kindLabel: info.kindLabel,
            wakes: info.wakes,
            summary: info.summary,
            summaries: info.summaries,
            bodyText: info.body,
            styledBody: { TranscriptRenderCache.inlineMarkdown(info.body) },
            accessibilityHeaderLabel: info.accessibilityHeaderLabel,
            senderColor: senderInk,
            receiverColor: receiverInk,
            timestamp: time,
            isOpen: isOpen,
            onToggle: toggle
        ) {
            if let sender {
                BotMark(
                    botID: sender.botID,
                    avatar: sender.avatar,
                    size: SharedBotExchangeMetrics.avatarSize,
                    working: false
                )
            } else {
                SharedBotExchangeFallbackAvatar(wakes: info.wakes)
            }
        }
    }
}
