import SwarmHubUI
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
        self.body = HerdrPassedOn.strippingInjectedGuidance(message.content)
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
        BotExchangePresentation.parseLegacyTitle(title)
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

    var deliveryTooltip: String {
        BotExchangePresentation.deliveryTooltip(wakes: wakes, recipient: to)
    }

    static func deliveryLabel(wakes: Bool) -> String {
        BotExchangePresentation.deliveryLabel(wakes: wakes)
    }

    static func deliverySymbol(wakes: Bool) -> String {
        BotExchangePresentation.deliverySymbol(wakes: wakes)
    }

    static func deliveryTooltip(wakes: Bool, recipient: String) -> String {
        BotExchangePresentation.deliveryTooltip(wakes: wakes, recipient: recipient)
    }

    var routeTitle: String {
        BotExchangePresentation.routeTitle(from: from, to: to)
    }

    var summary: String {
        BotExchangePresentation.firstSentence(of: body)
    }

    /// The folded preview at several word-cut lengths, longest first.
    var summaries: [String] {
        BotExchangePresentation.summaries(of: body)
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

private extension String {
    var nonEmpty: String? { isEmpty ? nil : self }
}

/// Compact pill clearly distinguishing wake-up inter-bot messages from passive informational ones.
struct BotExchangeDeliveryBadge: View {
    let wakes: Bool
    var recipient: String = ""

    var body: some View {
        SharedBotExchangeDeliveryBadge(wakes: wakes, recipient: recipient)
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

    private var isOpen: Bool { folds.state.isOpen(info.id) }
    private var senderColours: BotTint { sender?.colours ?? .app }

    var body: some View {
        SharedBotExchangeCard(
            from: info.from,
            to: info.to,
            kindLabel: info.kindLabel,
            wakes: info.wakes,
            summary: info.summary,
            summaries: info.summaries,
            bodyText: info.body,
            styledBody: { PassedOnCopy.styled(info.body) },
            accessibilityHeaderLabel: info.accessibilityHeaderLabel,
            senderColor: sender?.colours.ink,
            receiverColor: receiver?.colours.ink,
            isOpen: isOpen,
            onToggle: { folds.state.toggle(info.id) }
        ) {
            if let sender {
                BotAvatar(bot: sender, size: SharedBotExchangeMetrics.avatarSize)
            } else {
                SharedBotExchangeFallbackAvatar(wakes: info.wakes, tint: senderColours.ink)
            }
        }
    }
}
