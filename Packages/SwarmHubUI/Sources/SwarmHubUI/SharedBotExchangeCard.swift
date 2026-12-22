import Foundation
import SwarmHubCore
import SwiftUI

/// Layout constants shared by macOS and iOS bot exchange cards.
public enum SharedBotExchangeMetrics {
    public static let avatarSize: CGFloat = 28
    public static let headerGap: CGFloat = 10
    public static let maxWidth: CGFloat = 560
    public static let cornerRadius: CGFloat = 14
}

/// Shared copy, accessibility strings, and inline-markdown formatting for bot exchange cards.
public enum SharedBotExchangeCopy {
    public static var unfold: String { SwarmHubL10n.tr("Show the whole message") }
    public static var fold: String { SwarmHubL10n.tr("Fold the message") }
    public static var folded: String { SwarmHubL10n.tr("Folded") }
    public static var unfolded: String { SwarmHubL10n.tr("Unfolded") }
    public static let accessibilityIdentifier = "chat.bot_exchange"

    public static func accessibilityValue(isOpen: Bool) -> String {
        isOpen ? unfolded : folded
    }

    public static func accessibilityHint(isOpen: Bool) -> String {
        isOpen ? fold : unfold
    }

    public static func fallbackAvatarSymbol(wakes: Bool) -> String {
        wakes ? "bolt.horizontal.circle" : "arrow.left.arrow.right"
    }

    public static func styledBody(_ text: String) -> AttributedString {
        (try? AttributedString(
            markdown: text,
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        )) ?? AttributedString(text)
    }
}

/// Compact pill clearly distinguishing wake-up inter-bot messages from passive informational ones.
public struct SharedBotExchangeDeliveryBadge: View, Equatable {
    public let wakes: Bool
    public let recipient: String

    public init(wakes: Bool, recipient: String = "") {
        self.wakes = wakes
        self.recipient = recipient
    }

    public var body: some View {
        let label = BotExchangePresentation.deliveryLabel(wakes: wakes)
        let symbol = BotExchangePresentation.deliverySymbol(wakes: wakes)
        let tooltip = BotExchangePresentation.deliveryTooltip(wakes: wakes, recipient: recipient)

        let badge = HStack(spacing: 3) {
            Image(systemName: symbol)
                .font(.system(size: 9, weight: wakes ? .bold : .semibold))
            Text(label)
                .font(.caption2.weight(wakes ? .semibold : .medium))
                .lineLimit(1)
        }
        .foregroundStyle(wakes ? SwarmHubPalette.caution : SwarmHubPalette.secondaryText)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(
            Capsule().fill(
                wakes
                    ? AnyShapeStyle(SwarmHubPalette.caution.withOpacity(0.16))
                    : AnyShapeStyle(Color.primary.opacity(0.06))
            )
        )
        .overlay(
            Capsule().strokeBorder(
                wakes ? SwarmHubPalette.caution.withOpacity(0.35) : SwarmHubPalette.separator,
                lineWidth: 0.75
            )
        )
        .fixedSize()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(label)

        #if os(macOS)
        badge.help(tooltip)
        #else
        badge
        #endif
    }
}

/// Default circular fallback icon shown when a sender bot avatar cannot be resolved locally.
public struct SharedBotExchangeFallbackAvatar: View {
    public let wakes: Bool
    public let tint: Color?

    @Environment(\.colorScheme) private var colorScheme

    public init(wakes: Bool, tint: Color? = nil) {
        self.wakes = wakes
        self.tint = tint
    }

    public var body: some View {
        let iconColor = wakes
            ? SwarmHubPalette.caution.color(for: colorScheme)
            : (tint ?? SwarmHubPalette.fallbackInk.color(for: colorScheme))
        Image(systemName: SharedBotExchangeCopy.fallbackAvatarSymbol(wakes: wakes))
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(iconColor)
            .frame(width: SharedBotExchangeMetrics.avatarSize, height: SharedBotExchangeMetrics.avatarSize)
            .background(
                Circle().fill(
                    wakes
                        ? AnyShapeStyle(SwarmHubPalette.caution.withOpacity(0.16))
                        : AnyShapeStyle(Color.primary.opacity(0.07))
                )
            )
            .accessibilityHidden(true)
    }
}

/// Collapsible cross-platform inter-bot exchange card used by both macOS `BotExchangeCard` and iOS `BotExchangeCardView`.
public struct SharedBotExchangeCard<AvatarContent: View>: View {
    public let from: String
    public let to: String
    public let kindLabel: String
    public let wakes: Bool
    public let summary: String
    public let summaries: [String]
    public let bodyText: String
    public let styledBody: (() -> AttributedString)?
    public let accessibilityHeaderLabel: String
    public let senderColor: Color?
    public let receiverColor: Color?
    public let timestamp: String?
    public let isOpen: Bool
    public let onToggle: () -> Void
    private let avatar: () -> AvatarContent

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    public init(
        from: String,
        to: String,
        kindLabel: String,
        wakes: Bool,
        summary: String,
        summaries: [String],
        bodyText: String,
        styledBody: (() -> AttributedString)? = nil,
        accessibilityHeaderLabel: String,
        senderColor: Color? = nil,
        receiverColor: Color? = nil,
        timestamp: String? = nil,
        isOpen: Bool,
        onToggle: @escaping () -> Void,
        @ViewBuilder avatar: @escaping () -> AvatarContent
    ) {
        self.from = from
        self.to = to
        self.kindLabel = kindLabel
        self.wakes = wakes
        self.summary = summary
        self.summaries = summaries
        self.bodyText = bodyText
        self.styledBody = styledBody
        self.accessibilityHeaderLabel = accessibilityHeaderLabel
        self.senderColor = senderColor
        self.receiverColor = receiverColor
        self.timestamp = timestamp
        self.isOpen = isOpen
        self.onToggle = onToggle
        self.avatar = avatar
    }

    public var body: some View {
        let shape = RoundedRectangle(cornerRadius: SharedBotExchangeMetrics.cornerRadius, style: .continuous)
        let card = VStack(alignment: .leading, spacing: 0) {
            toggleButton
            if isOpen, !bodyText.isEmpty {
                Text(styledBody?() ?? SharedBotExchangeCopy.styledBody(bodyText))
                    .font(.callout)
                    .lineSpacing(2)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.leading, SharedBotExchangeMetrics.avatarSize + SharedBotExchangeMetrics.headerGap + (wakes ? 14 : 10))
                    .padding(.trailing, 16)
                    .padding(.bottom, 10)
                    .transition(.opacity)
            }
        }
        .frame(maxWidth: SharedBotExchangeMetrics.maxWidth, alignment: .leading)
        .background(
            wakes
                ? AnyShapeStyle(SwarmHubPalette.caution.withOpacity(0.08))
                : AnyShapeStyle(Color.clear),
            in: shape
        )
        .background(SwarmHubPalette.card, in: shape)
        .overlay(alignment: .leading) {
            if wakes {
                Capsule()
                    .fill(SwarmHubPalette.caution)
                    .frame(width: 3)
                    .padding(.vertical, 8)
                    .padding(.leading, 5)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
            }
        }
        .overlay(
            shape.strokeBorder(
                wakes ? SwarmHubPalette.caution.withOpacity(0.45) : SwarmHubPalette.separator,
                lineWidth: 1
            )
            .allowsHitTesting(false)
        )

        if let timestamp, !timestamp.isEmpty {
            VStack(alignment: .leading, spacing: 3) {
                card
                Text(timestamp)
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                    .monospacedDigit()
                    .padding(.leading, 4)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        } else {
            card
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var toggleButton: some View {
        let button = Button {
            withAnimation(reduceMotion ? nil : .easeOut(duration: 0.18)) {
                onToggle()
            }
        } label: {
            header
                .padding(.leading, wakes ? 14 : 10)
                .padding(.trailing, 10)
                .padding(.vertical, 8)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(accessibilityHeaderLabel)
        .accessibilityValue(SharedBotExchangeCopy.accessibilityValue(isOpen: isOpen))
        .accessibilityHint(SharedBotExchangeCopy.accessibilityHint(isOpen: isOpen))
        .accessibilityAddTraits(.isButton)
        .accessibilityIdentifier(SharedBotExchangeCopy.accessibilityIdentifier)

        #if os(macOS)
        return button.help(SharedBotExchangeCopy.accessibilityHint(isOpen: isOpen))
        #else
        return button
        #endif
    }

    private var header: some View {
        HStack(alignment: .center, spacing: SharedBotExchangeMetrics.headerGap) {
            avatar()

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

                if !isOpen, !summary.isEmpty {
                    let previewStyle: AnyShapeStyle = wakes
                        ? AnyShapeStyle(.primary)
                        : AnyShapeStyle(SwarmHubPalette.secondaryText)
                    ViewThatFits(in: .horizontal) {
                        ForEach(summaries, id: \.self) { line in
                            Text(line)
                                .font(.callout)
                                .foregroundStyle(previewStyle)
                                .lineLimit(1)
                                .fixedSize()
                        }
                        Text(summaries.last ?? summary)
                            .font(.callout)
                            .foregroundStyle(previewStyle)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
            }

            Spacer(minLength: 6)

            Image(systemName: "chevron.right")
                .font(.system(size: 11, weight: .bold))
                .foregroundStyle(wakes ? SwarmHubPalette.caution : SwarmHubPalette.secondaryText)
                .rotationEffect(.degrees(isOpen ? 90 : 0))
                .frame(width: 22, height: 22)
                .background(
                    Circle().fill(
                        wakes
                            ? AnyShapeStyle(SwarmHubPalette.caution.withOpacity(0.14))
                            : AnyShapeStyle(Color.primary.opacity(0.06))
                    )
                )
                .accessibilityHidden(true)
        }
    }

    private var badgesView: some View {
        HStack(alignment: .center, spacing: 5) {
            if !kindLabel.isEmpty {
                Text(kindLabel)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(SwarmHubPalette.secondaryText)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(Color.primary.opacity(0.06)))
                    .fixedSize()
            }
            SharedBotExchangeDeliveryBadge(wakes: wakes, recipient: to)
        }
    }

    @ViewBuilder
    private var routeView: some View {
        if !from.isEmpty && !to.isEmpty {
            HStack(spacing: 4) {
                Text(from)
                    .foregroundStyle(senderColor ?? .primary)
                Text("→")
                    .foregroundStyle(SwarmHubPalette.secondaryText)
                Text(to)
                    .foregroundStyle(receiverColor ?? .primary)
            }
            .font(.caption.weight(.semibold))
            .lineLimit(1)
        } else {
            Text(BotExchangePresentation.routeTitle(from: from, to: to))
                .font(.caption.weight(.semibold))
                .foregroundStyle(senderColor ?? .primary)
                .lineLimit(1)
        }
    }
}
