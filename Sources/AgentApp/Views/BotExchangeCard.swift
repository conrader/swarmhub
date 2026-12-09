import SwiftUI

/// Structured representation of an inter-bot exchange message rendered in chat or Team Activity.
struct BotExchangeInfo: Equatable, Sendable {
    let id: UUID
    let from: String
    let to: String
    let kind: String
    let state: String?
    let wakes: Bool
    let body: String
    let exchangeID: Int?

    /// Parses structured exchange metadata from a `ChatMessage`, with graceful fallback to legacy
    /// `herdrExchangeTitle` ("From → To · Kind") so existing chat history upgrades immediately.
    init?(message: ChatMessage) {
        let meta = message.metadata
        guard meta["herdrExchangeTitle"] != nil || meta["herdrExchangeFrom"] != nil else { return nil }

        let parsed = meta["herdrExchangeTitle"].map(Self.parseLegacyTitle)
        let from = meta["herdrExchangeFrom"]?.trimmingCharacters(in: .whitespacesAndNewlines)
            .nonEmpty ?? parsed?.from ?? ""
        let to = meta["herdrExchangeTo"]?.trimmingCharacters(in: .whitespacesAndNewlines)
            .nonEmpty ?? parsed?.to ?? ""
        let kind = meta["herdrExchangeKind"]?.trimmingCharacters(in: .whitespacesAndNewlines)
            .nonEmpty ?? parsed?.kind ?? ""
        let state = meta["herdrExchangeState"]?.trimmingCharacters(in: .whitespacesAndNewlines).nonEmpty
        let exchangeID = meta["herdrExchangeID"].flatMap(Int.init)

        let wakes: Bool
        switch meta["herdrExchangeWakes"]?.lowercased() {
        case "true", "1":
            wakes = true
        case "false", "0":
            wakes = false
        default:
            wakes = HerdrClient.TeamPage.Exchange.inferredWakes(kind: kind, notify: false)
        }

        self.id = message.id
        self.from = from
        self.to = to
        self.kind = kind
        self.state = state
        self.wakes = wakes
        self.body = message.content
        self.exchangeID = exchangeID
    }

    init(
        id: UUID = UUID(),
        from: String,
        to: String,
        kind: String,
        state: String? = nil,
        wakes: Bool,
        body: String,
        exchangeID: Int? = nil
    ) {
        self.id = id
        self.from = from
        self.to = to
        self.kind = kind
        self.state = state
        self.wakes = wakes
        self.body = body
        self.exchangeID = exchangeID
    }

    /// Parses `"From → To · Kind"` into its components.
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

    var deliveryTooltip: String {
        Self.deliveryTooltip(wakes: wakes, recipient: to)
    }

    static func deliveryLabel(wakes: Bool) -> String {
        wakes ? "Wakes bot" : "For bot info"
    }

    static func deliverySymbol(wakes: Bool) -> String {
        wakes ? "bolt.fill" : "info.circle"
    }

    static func deliveryTooltip(wakes: Bool, recipient: String) -> String {
        let target = recipient.trimmingCharacters(in: .whitespacesAndNewlines)
        if wakes {
            return target.isEmpty
                ? "Wakes the receiving bot immediately to handle this"
                : "Wakes \(target) immediately to handle this"
        } else {
            return target.isEmpty
                ? "Shared for context — does not wake the receiving bot"
                : "Shared for context — does not wake \(target)"
        }
    }

    var routeTitle: String {
        if !from.isEmpty && !to.isEmpty { return "\(from) → \(to)" }
        return !from.isEmpty ? from : to
    }

    var summary: String {
        HerdrPassedOn.firstSentence(of: body)
    }

    /// The folded preview at several word-cut lengths, longest first.
    var summaries: [String] {
        var seen: Set<String> = []
        return [HerdrPassedOn.summaryLength, 90, 72, 56, 42, 30, 20]
            .map { HerdrPassedOn.firstSentence(of: body, limit: $0) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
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

private extension String {
    var nonEmpty: String? { isEmpty ? nil : self }
}

/// Compact pill clearly distinguishing wake-up inter-bot messages from passive informational ones.
struct BotExchangeDeliveryBadge: View {
    let wakes: Bool
    var recipient: String = ""

    var body: some View {
        let label = BotExchangeInfo.deliveryLabel(wakes: wakes)
        let symbol = BotExchangeInfo.deliverySymbol(wakes: wakes)
        let tooltip = BotExchangeInfo.deliveryTooltip(wakes: wakes, recipient: recipient)
        HStack(spacing: 3) {
            Image(systemName: symbol)
                .font(.system(size: 9, weight: wakes ? .bold : .semibold))
            Text(label)
                .font(.caption2.weight(wakes ? .semibold : .medium))
                .lineLimit(1)
        }
        .foregroundStyle(wakes ? AppColor.caution : AppColor.secondaryText)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(
            Capsule().fill(wakes ? AppColor.caution.opacity(0.16) : Color.primary.opacity(0.06))
        )
        .overlay(
            Capsule().strokeBorder(wakes ? AppColor.caution.opacity(0.35) : AppColor.separator, lineWidth: 0.75)
        )
        .fixedSize()
        .help(tooltip)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(label)
    }
}

/// Collapsible native macOS card for inter-bot exchanges in chat history.
/// Uses `@Environment(\.chatFolds)` so expanded state persists across lazy list scrolling.
struct BotExchangeCard: View {
    let info: BotExchangeInfo

    var body: some View {
        StoreAware { relay in
            BotExchangeCardBody(store: relay.store, info: info)
        }
    }
}

private struct BotExchangeCardBody: View {
    let store: AppStore
    let info: BotExchangeInfo
    @Environment(\.chatFolds) private var shared
    @StateObject private var own = ChatFolds()

    var body: some View {
        BotExchangeFold(
            info: info,
            sender: matchBot(named: info.from),
            receiver: matchBot(named: info.to),
            folds: shared ?? own
        )
    }

    private func matchBot(named name: String) -> Bot? {
        let target = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !target.isEmpty else { return nil }
        return store.bots.first(where: { $0.backend == .herdr && $0.name.caseInsensitiveCompare(target) == .orderedSame })
            ?? store.bots.first(where: { $0.name.caseInsensitiveCompare(target) == .orderedSame })
    }
}

private struct BotExchangeFold: View {
    let info: BotExchangeInfo
    let sender: Bot?
    let receiver: Bot?
    @ObservedObject var folds: ChatFolds
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hovering = false

    private var isOpen: Bool { folds.state.isOpen(info.id) }
    private var senderColours: BotTint { sender?.colours ?? .app }

    var body: some View {
        let open = isOpen
        let shape = RoundedRectangle(cornerRadius: 14, style: .continuous)
        VStack(alignment: .leading, spacing: 8) {
            Button {
                withAnimation(reduceMotion ? nil : .easeOut(duration: 0.18)) {
                    folds.state.toggle(info.id)
                }
            } label: {
                header(open: open)
            }
            .buttonStyle(.plain)
            .help(open ? PassedOnCopy.fold : PassedOnCopy.unfold)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(info.accessibilityHeaderLabel)
            .accessibilityValue(open ? PassedOnCopy.unfolded : PassedOnCopy.folded)
            .accessibilityHint(open ? PassedOnCopy.fold : PassedOnCopy.unfold)
            .accessibilityAddTraits(.isButton)
            .accessibilityIdentifier("chat.bot_exchange")

            if open, !info.body.isEmpty {
                Text(PassedOnCopy.styled(info.body))
                    .font(.callout)
                    .lineSpacing(2)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.leading, PassedOnMetrics.face + PassedOnMetrics.gap)
                    .padding(.trailing, 6)
                    .padding(.bottom, 2)
                    .transition(.opacity)
            }
        }
        .padding(.leading, info.wakes ? 14 : 10)
        .padding(.trailing, 10)
        .padding(.vertical, 8)
        .frame(maxWidth: PassedOnMetrics.width, alignment: .leading)
        .background(cardBackground(open: open), in: shape)
        .background(AppColor.card, in: shape)
        .overlay(alignment: .leading) {
            if info.wakes {
                Capsule()
                    .fill(AppColor.caution)
                    .frame(width: 3)
                    .padding(.vertical, 8)
                    .padding(.leading, 5)
                    .accessibilityHidden(true)
            }
        }
        .overlay(
            shape.strokeBorder(
                info.wakes ? AppColor.caution.opacity(0.45) : AppColor.separator,
                lineWidth: 1
            )
        )
        .onHover { hovering = $0 }
    }

    private func cardBackground(open: Bool) -> Color {
        if info.wakes {
            return AppColor.caution.opacity(hovering && !open ? 0.13 : 0.08)
        }
        return Color.primary.opacity(hovering && !open ? 0.04 : 0.0)
    }

    private func header(open: Bool) -> some View {
        HStack(alignment: .center, spacing: PassedOnMetrics.gap) {
            if let sender {
                BotAvatar(bot: sender, size: PassedOnMetrics.face)
            } else {
                Image(systemName: info.wakes ? "bolt.horizontal.circle" : "arrow.left.arrow.right")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(info.wakes ? AppColor.caution : senderColours.ink)
                    .frame(width: PassedOnMetrics.face, height: PassedOnMetrics.face)
                    .background(
                        Circle().fill(info.wakes ? AppColor.caution.opacity(0.16) : Color.primary.opacity(0.07))
                    )
                    .accessibilityHidden(true)
            }

            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .center, spacing: 6) {
                    routeView
                    if !info.kindLabel.isEmpty {
                        Text(info.kindLabel)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(AppColor.secondaryText)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Capsule().fill(Color.primary.opacity(0.06)))
                            .fixedSize()
                    }
                    BotExchangeDeliveryBadge(wakes: info.wakes, recipient: info.to)
                }

                if !open, !info.summary.isEmpty {
                    ViewThatFits(in: .horizontal) {
                        ForEach(info.summaries, id: \.self) { line in
                            Text(line)
                                .font(.callout)
                                .foregroundStyle(info.wakes ? .primary : AppColor.secondaryText)
                                .lineLimit(1)
                                .fixedSize()
                        }
                        Text(info.summaries.last ?? "")
                            .font(.callout)
                            .foregroundStyle(info.wakes ? .primary : AppColor.secondaryText)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
            }

            Spacer(minLength: 6)

            Image(systemName: "chevron.right")
                .font(.system(size: 11, weight: .bold))
                .foregroundStyle(info.wakes ? AppColor.caution : AppColor.secondaryText)
                .rotationEffect(.degrees(open ? 90 : 0))
                .frame(width: 22, height: 22)
                .background(
                    Circle().fill(info.wakes ? AppColor.caution.opacity(0.14) : Color.primary.opacity(0.06))
                )
                .accessibilityHidden(true)
        }
        .contentShape(Rectangle())
    }

    @ViewBuilder
    private var routeView: some View {
        if !info.from.isEmpty && !info.to.isEmpty {
            HStack(spacing: 4) {
                Text(info.from)
                    .foregroundStyle(sender?.colours.ink ?? .primary)
                Text("→")
                    .foregroundStyle(AppColor.secondaryText)
                Text(info.to)
                    .foregroundStyle(receiver?.colours.ink ?? .primary)
            }
            .font(.caption.weight(.semibold))
            .lineLimit(1)
        } else {
            Text(info.routeTitle)
                .font(.caption.weight(.semibold))
                .foregroundStyle(sender?.colours.ink ?? .primary)
                .lineLimit(1)
        }
    }
}
