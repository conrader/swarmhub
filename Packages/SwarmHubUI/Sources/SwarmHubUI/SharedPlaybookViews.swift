import Foundation
import SwarmHubCore
import SwiftUI

/// Semantic visual tone for a `BotPlaybook` status pill.
public enum SharedPlaybookTone: Equatable, Hashable, Sendable {
    case disabled
    case standingRule
    case attention
    case active

    public var color: Color {
        switch self {
        case .disabled: .secondary
        case .standingRule: .accentColor
        case .attention: .orange
        case .active: .green
        }
    }
}

/// Pure, unit-testable presentation helpers for Standing Rules & Playbooks across macOS and iOS.
public enum SharedPlaybookPresentation {
    public static func statusTone(for playbook: BotPlaybook) -> SharedPlaybookTone {
        if !playbook.enabled { return .disabled }
        if playbook.isStandingRule { return .standingRule }
        if playbook.isUnverified || playbook.stale { return .attention }
        return .active
    }

    public static func shouldShowKeywordPills(for playbook: BotPlaybook) -> Bool {
        !playbook.isStandingRule && !playbook.triggers.keywords.isEmpty
    }

    public static func byteCountLabel(for playbook: BotPlaybook) -> String {
        "\(playbook.bodyByteCount) B"
    }

    public static func standingRuleCountLabel(_ count: Int) -> String {
        count == 1 ? SwarmHubL10n.tr("1 rule") : SwarmHubL10n.tr("%lld rules", count)
    }

    public static func bodySectionTitle(for playbook: BotPlaybook) -> String {
        playbook.isStandingRule ? SwarmHubL10n.tr("Rule text") : SwarmHubL10n.tr("Steps")
    }

    public static func standingRulesBudgetHelp() -> String {
        SwarmHubL10n.tr("Up to %lld active Standing Rules / 3.0 KiB total are always injected on every turn.", BotPlaybookDraft.standingRuleMaxCount)
    }

    public static func standingRulesHeaderRatio(for partition: BotPlaybookPartition) -> String {
        "\(partition.activeStandingRules.count)/\(BotPlaybookDraft.standingRuleMaxCount) · \(partition.budgetRatioText)"
    }
}

/// Shared status + scope + byte-size pills for a `BotPlaybook`.
public struct SharedPlaybookStatusBadge: View {
    public let playbook: BotPlaybook
    public let showStatusPill: Bool
    public let showByteCount: Bool

    public init(
        playbook: BotPlaybook,
        showStatusPill: Bool = true,
        showByteCount: Bool = true
    ) {
        self.playbook = playbook
        self.showStatusPill = showStatusPill
        self.showByteCount = showByteCount
    }

    public var body: some View {
        HStack(spacing: 4) {
            if showStatusPill {
                SharedPillBadge(
                    playbook.statusLabel,
                    color: SharedPlaybookPresentation.statusTone(for: playbook).color,
                    backgroundOpacity: 0.12
                )
            }
            if playbook.isFleet {
                SharedPillBadge(SwarmHubL10n.tr("Fleet"), color: .accentColor, backgroundOpacity: 0.14)
            }
            if showByteCount && playbook.isStandingRule {
                SharedPillBadge(
                    SharedPlaybookPresentation.byteCountLabel(for: playbook),
                    color: .secondary,
                    backgroundOpacity: 0.12
                )
            }
        }
    }
}

/// Shared trigger visualization for a `BotPlaybook`: horizontal keyword pills when available,
/// otherwise the concise `triggerSummary` text.
public struct SharedPlaybookTriggerPills: View {
    public let playbook: BotPlaybook
    public let fallbackLineLimit: Int
    public let fallbackFont: Font

    public init(
        playbook: BotPlaybook,
        fallbackLineLimit: Int = 2,
        fallbackFont: Font = .caption
    ) {
        self.playbook = playbook
        self.fallbackLineLimit = fallbackLineLimit
        self.fallbackFont = fallbackFont
    }

    public var body: some View {
        if SharedPlaybookPresentation.shouldShowKeywordPills(for: playbook) {
            let strip = ScrollView(.horizontal) {
                HStack(spacing: 4) {
                    ForEach(Array(playbook.triggers.keywords.enumerated()), id: \.offset) { _, keyword in
                        SharedPillBadge(keyword, color: .secondary, backgroundOpacity: 0.12)
                    }
                }
            }
            .scrollIndicators(.hidden)

            #if os(macOS)
            strip.help(playbook.triggerSummary)
            #else
            strip
            #endif
        } else {
            Text(playbook.triggerSummary)
                .font(fallbackFont)
                .foregroundStyle(.secondary)
                .lineLimit(fallbackLineLimit)
        }
    }
}

/// Shared section header for Standing Rules (with budget indicator) and conditional Playbooks.
public struct SharedPlaybookSectionHeader: View {
    public enum Kind {
        case standingRules(BotPlaybookPartition, compactBudget: Bool)
        case playbooks(count: Int?)
    }

    public let kind: Kind

    public init(_ kind: Kind) {
        self.kind = kind
    }

    public var body: some View {
        switch kind {
        case .standingRules(let partition, let compactBudget):
            HStack(spacing: 6) {
                Label(SwarmHubL10n.tr("Standing Rules"), systemImage: "pin.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer(minLength: 4)
                let budgetLabel = Text(
                    compactBudget
                        ? partition.budgetSummary
                        : SharedPlaybookPresentation.standingRulesHeaderRatio(for: partition)
                )
                .font(.caption2.monospacedDigit())
                .foregroundStyle(partition.overBudget ? Color.orange : .secondary)

                #if os(macOS)
                budgetLabel.help(SharedPlaybookPresentation.standingRulesBudgetHelp())
                #else
                budgetLabel
                #endif
            }
        case .playbooks(let count):
            HStack(spacing: 6) {
                Label(SwarmHubL10n.tr("Playbooks"), systemImage: "book.closed")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                if let count {
                    Spacer(minLength: 4)
                    Text("\(count)")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}

/// Shared row/card layout for a `BotPlaybook`, adaptable for both macOS inspector cards
/// (slug + status pills + footer disclosure/actions) and iOS list rows (tap-to-edit + trailing Toggle).
public struct SharedPlaybookRowView<Trailing: View, Footer: View>: View {
    public let playbook: BotPlaybook
    public let showSlug: Bool
    public let showStatusPill: Bool
    public let bodyPreviewLineLimit: Int?
    public let showKeywordPills: Bool
    public let onSelect: (() -> Void)?
    private let trailing: () -> Trailing
    private let footer: () -> Footer

    public init(
        playbook: BotPlaybook,
        showSlug: Bool = false,
        showStatusPill: Bool = true,
        bodyPreviewLineLimit: Int? = nil,
        showKeywordPills: Bool = true,
        onSelect: (() -> Void)? = nil,
        @ViewBuilder trailing: @escaping () -> Trailing = { EmptyView() },
        @ViewBuilder footer: @escaping () -> Footer = { EmptyView() }
    ) {
        self.playbook = playbook
        self.showSlug = showSlug
        self.showStatusPill = showStatusPill
        self.bodyPreviewLineLimit = bodyPreviewLineLimit
        self.showKeywordPills = showKeywordPills
        self.onSelect = onSelect
        self.trailing = trailing
        self.footer = footer
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack(alignment: .top, spacing: 12) {
                if let onSelect {
                    Button(action: onSelect) {
                        mainColumn
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                } else {
                    mainColumn
                }
                trailing()
            }

            footer()
        }
        .accessibilityElement(children: .contain)
    }

    private var mainColumn: some View {
        VStack(alignment: .leading, spacing: showSlug ? 7 : 4) {
            if showSlug {
                Text(verbatim: playbook.title)
                    .font(.subheadline.weight(.semibold))
                Text(verbatim: playbook.slug)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                SharedPlaybookStatusBadge(playbook: playbook, showStatusPill: showStatusPill, showByteCount: true)
            } else {
                HStack(spacing: 6) {
                    Text(verbatim: playbook.title)
                        .font(.body.weight(.semibold))
                        .foregroundStyle(.primary)
                    SharedPlaybookStatusBadge(playbook: playbook, showStatusPill: showStatusPill, showByteCount: false)
                }
            }

            if let bodyPreviewLineLimit {
                Text(verbatim: playbook.bodyMd)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(bodyPreviewLineLimit)
            }

            // Never nest a horizontal ScrollView inside a Button; fall back to non-scrolling summary when onSelect is set.
            if showKeywordPills, onSelect == nil {
                if !showSlug && playbook.isStandingRule {
                    HStack(spacing: 8) {
                        SharedPlaybookTriggerPills(
                            playbook: playbook,
                            fallbackLineLimit: 1,
                            fallbackFont: .caption2
                        )
                        Text(SharedPlaybookPresentation.byteCountLabel(for: playbook))
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.tertiary)
                    }
                } else {
                    SharedPlaybookTriggerPills(
                        playbook: playbook,
                        fallbackLineLimit: showSlug ? 2 : 1,
                        fallbackFont: showSlug ? .caption : .caption2
                    )
                }
            } else {
                HStack(spacing: 8) {
                    Text(playbook.triggerSummary)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    if playbook.isStandingRule {
                        Text(SharedPlaybookPresentation.byteCountLabel(for: playbook))
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.tertiary)
                    }
                }
            }
        }
    }
}
