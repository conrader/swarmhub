import SwiftUI

/// Shared visual primitives for SwarmHub's Settings panes: a consistent macOS System Settings / Sequoia-Tahoe
/// aesthetic with centered reading width, grouped surface cards, crisp section headers, and aligned control rows.
enum SettingsMetrics {
    static let maxContentWidth: CGFloat = ReadingMetrics.width
    static let pagePadding: CGFloat = 24
    static let sectionSpacing: CGFloat = 20
    static let cardCorner: CGFloat = 12
    static let rowPadX: CGFloat = 14
    static let rowPadY: CGFloat = 11
}

/// Standard scrolling container for every Settings pane so all panes share the same rhythm, width, and top header.
struct SettingsPageContainer<Content: View>: View {
    let title: String
    var subtitle: String? = nil
    var symbol: String? = nil
    var colour: Color = AppColor.sky
    @ViewBuilder let content: () -> Content

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
                if symbol != nil || subtitle != nil {
                    HStack(alignment: .center, spacing: 12) {
                        if let symbol {
                            SymbolTile(symbol: symbol, colour: colour, size: 32)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text(title)
                                .font(.title2.weight(.semibold))
                                .accessibilityAddTraits(.isHeader)
                            if let subtitle, !subtitle.isEmpty {
                                Text(subtitle)
                                    .font(.callout)
                                    .foregroundStyle(AppColor.secondaryText)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                        Spacer(minLength: 0)
                    }
                    .padding(.bottom, 2)
                }
                content()
            }
            .padding(SettingsMetrics.pagePadding)
            .frame(maxWidth: SettingsMetrics.maxContentWidth, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .center)
        }
    }
}

/// A grouped System Settings card with an optional title/subtitle header above and a subtle raised surface.
struct SettingsSectionCard<HeaderAccessory: View, Content: View>: View {
    let title: String?
    var subtitle: String? = nil
    var inset: CGFloat = SettingsMetrics.rowPadX
    @ViewBuilder let headerAccessory: () -> HeaderAccessory
    @ViewBuilder let content: () -> Content
    @Environment(\.colorScheme) private var scheme

    init(
        title: String? = nil,
        subtitle: String? = nil,
        inset: CGFloat = SettingsMetrics.rowPadX,
        @ViewBuilder headerAccessory: @escaping () -> HeaderAccessory,
        @ViewBuilder content: @escaping () -> Content
    ) {
        self.title = title
        self.subtitle = subtitle
        self.inset = inset
        self.headerAccessory = headerAccessory
        self.content = content
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: SettingsMetrics.cardCorner, style: .continuous)
        VStack(alignment: .leading, spacing: 8) {
            if let title, !title.isEmpty {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(title)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.primary)
                            .accessibilityAddTraits(.isHeader)
                        if let subtitle, !subtitle.isEmpty {
                            Text(subtitle)
                                .font(.callout)
                                .foregroundStyle(AppColor.secondaryText)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    Spacer(minLength: 8)
                    headerAccessory()
                }
                .padding(.horizontal, 2)
            }
            VStack(alignment: .leading, spacing: 0) {
                content()
            }
            .padding(inset)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(AppColor.card, in: shape)
            .overlay {
                shape.strokeBorder(
                    scheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.08),
                    lineWidth: 1
                )
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

extension SettingsSectionCard where HeaderAccessory == EmptyView {
    init(
        title: String? = nil,
        subtitle: String? = nil,
        inset: CGFloat = SettingsMetrics.rowPadX,
        @ViewBuilder content: @escaping () -> Content
    ) {
        self.init(title: title, subtitle: subtitle, inset: inset, headerAccessory: { EmptyView() }, content: content)
    }
}

/// Hairline divider between rows inside a `SettingsSectionCard`.
struct SettingsRowDivider: View {
    var leadingInset: CGFloat = 0
    var body: some View {
        Rectangle()
            .fill(AppColor.separator.opacity(0.65))
            .frame(height: 1)
            .padding(.leading, leadingInset)
            .padding(.vertical, 10)
    }
}

/// Standard two-column Settings row: optional tinted icon badge + title/subtitle on the left, control on the right.
struct SettingsControlRow<Control: View>: View {
    let title: String
    var detail: String? = nil
    var symbol: String? = nil
    var colour: Color = AppColor.sky
    var alignment: VerticalAlignment = .center
    @ViewBuilder let control: () -> Control

    var body: some View {
        HStack(alignment: alignment, spacing: 12) {
            if let symbol {
                SymbolTile(symbol: symbol, colour: colour, size: 26)
            }
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.body.weight(.medium))
                if let detail, !detail.isEmpty {
                    Text(detail)
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 12)
            control()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Compact key-value metadata row for About / Diagnostics / Server info cards.
struct SettingsInfoRow<Value: View>: View {
    let label: String
    @ViewBuilder let value: () -> Value

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(label)
                .font(.body)
                .foregroundStyle(.secondary)
            Spacer(minLength: 12)
            value()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Calm status pill with a small indicator dot and semantic tone.
struct SettingsStatusPill: View {
    let text: String
    var tone: FactChipTone = .neutral
    var dotColor: Color? = nil

    var body: some View {
        HStack(spacing: 5) {
            if let dotColor {
                Circle()
                    .fill(dotColor)
                    .frame(width: 6, height: 6)
                    .accessibilityHidden(true)
            }
            Text(text)
                .font(.caption.weight(.medium))
                .fixedSize()
        }
        .foregroundStyle(dotColor ?? AppColor.secondaryText)
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background((dotColor ?? Color.primary).opacity(0.10), in: Capsule())
    }
}
