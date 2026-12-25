import Foundation
import SwarmHubCore
import SwiftUI

/// Visual load state for the shared read-only Message Board list across macOS and iOS.
public enum SharedMessageBoardLoadState: Equatable, Sendable {
    case noServer
    case loading
    case unsupported
    case offline(String)
    case ready
}

/// Optional banner shown above the board list (for multi-server partial errors or older servers).
public struct SharedMessageBoardNotice: Identifiable, Equatable, Sendable {
    public let id: String
    public let symbol: String
    public let tone: SharedTodoTone
    public let text: String

    public init(id: String, symbol: String, tone: SharedTodoTone, text: String) {
        self.id = id
        self.symbol = symbol
        self.tone = tone
        self.text = text
    }
}

/// History fetch state inside the read-only Message Board detail view.
public enum SharedMessageBoardHistoryState: Equatable, Sendable {
    case loading
    case loaded([FleetBoardHistoryItem])
    case unsupported
    case failed(String)
}

/// Shared read-only row for a single Message Board entry, used on both macOS and iOS.
/// Displays sender, subject/summary, channel, wait time, owner bot, and explicit text badges for Urgent/Overdue.
public struct SharedMessageBoardRowView: View {
    public let entry: FleetBoardEntry
    public let nowMs: Int64
    public let rowIdentifier: String
    public let onTap: (() -> Void)?

    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    public init(
        entry: FleetBoardEntry,
        nowMs: Int64,
        rowIdentifier: String,
        onTap: (() -> Void)? = nil
    ) {
        self.entry = entry
        self.nowMs = nowMs
        self.rowIdentifier = rowIdentifier
        self.onTap = onTap
    }

    private var overdue: Bool { entry.isOverdue(nowMs: nowMs) }
    private var waitingText: String { FleetBoardPresentation.waitingLabel(for: entry, nowMs: nowMs) }
    private var ownerText: String { FleetBoardPresentation.ownerLabel(for: entry) }
    private var channelText: String { entry.channelLabel() }

    private var stateSymbol: String {
        switch entry.parsedState {
        case .open:
            overdue ? "clock.badge.exclamationmark" : (entry.isUrgent ? "exclamationmark.circle.fill" : "clock")
        case .claimed:
            "person.crop.circle.badge.checkmark"
        case .closed:
            "checkmark.circle.fill"
        }
    }

    private var stateColor: Color {
        switch entry.parsedState {
        case .open:
            if entry.isUrgent { return SwarmHubPalette.failure.color(for: colorScheme) }
            if overdue { return SwarmHubPalette.caution.color(for: colorScheme) }
            return .accentColor
        case .claimed:
            return .accentColor
        case .closed:
            return SwarmHubPalette.good.color(for: colorScheme)
        }
    }

    public var body: some View {
        Group {
            if let onTap {
                Button(action: onTap) {
                    rowBody
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            } else {
                rowBody
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel(FleetBoardPresentation.rowAccessibilityLabel(for: entry, nowMs: nowMs))
        .accessibilityHint(onTap != nil ? SwarmHubL10n.tr("Opens message details") : "")
        .accessibilityIdentifier(rowIdentifier)
    }

    private var rowBody: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: stateSymbol)
                .font(.body)
                .foregroundStyle(stateColor)
                .frame(width: 20, alignment: .center)
                .padding(.top, 2)
                .accessibilityHidden(true)

            VStack(alignment: .leading, spacing: 5) {
                headerLine
                titleBlock
                metadataLine
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            if onTap != nil {
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .padding(.top, 3)
                    .accessibilityHidden(true)
            }
        }
    }

    @ViewBuilder
    private var headerLine: some View {
        if dynamicTypeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 4) {
                senderAndChannel
                statusBadges
            }
        } else {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                senderAndChannel
                Spacer(minLength: 4)
                statusBadges
            }
        }
    }

    private var senderAndChannel: some View {
        HStack(spacing: 6) {
            Text(verbatim: entry.sender)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .lineLimit(dynamicTypeSize.isAccessibilitySize ? 2 : 1)
            if !channelText.isEmpty {
                SharedPillBadge(
                    channelText,
                    color: SwarmHubPalette.secondaryText.color(for: colorScheme),
                    backgroundOpacity: 0.14,
                    horizontalPadding: 6,
                    verticalPadding: 2
                )
            }
        }
    }

    @ViewBuilder
    private var statusBadges: some View {
        if entry.isUrgent || overdue {
            HStack(spacing: 5) {
                if entry.isUrgent {
                    SharedBoardAlertBadge(
                        text: SwarmHubL10n.tr("Urgent"),
                        symbol: "exclamationmark.circle.fill",
                        color: SwarmHubPalette.failure.color(for: colorScheme)
                    )
                    .accessibilityIdentifier("\(rowIdentifier).urgent")
                }
                if overdue {
                    SharedBoardAlertBadge(
                        text: SwarmHubL10n.tr("Overdue"),
                        symbol: "clock.badge.exclamationmark",
                        color: SwarmHubPalette.caution.color(for: colorScheme)
                    )
                    .accessibilityIdentifier("\(rowIdentifier).overdue")
                }
            }
        }
    }

    private var titleBlock: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(verbatim: entry.headline)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(dynamicTypeSize.isAccessibilitySize ? 4 : 2)
                .fixedSize(horizontal: false, vertical: true)
            if let secondary = entry.secondarySummary {
                Text(verbatim: secondary)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(dynamicTypeSize.isAccessibilitySize ? 4 : 2)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    @ViewBuilder
    private var metadataLine: some View {
        if dynamicTypeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 3) {
                waitingView
                ownerView
            }
        } else {
            HStack(spacing: 6) {
                waitingView
                Text("·")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                    .accessibilityHidden(true)
                ownerView
            }
        }
    }

    private var waitingView: some View {
        Text(verbatim: waitingText)
            .font(.caption.monospacedDigit())
            .foregroundStyle(overdue ? SwarmHubPalette.caution.color(for: colorScheme) : .secondary)
    }

    private var ownerView: some View {
        Text(verbatim: ownerText)
            .font(.caption)
            .foregroundStyle(entry.isClaimed ? .primary : .secondary)
            .lineLimit(dynamicTypeSize.isAccessibilitySize ? 2 : 1)
    }
}

/// Explicit text + icon badge so Urgent and Overdue never rely on colour alone.
public struct SharedBoardAlertBadge: View {
    public let text: String
    public let symbol: String
    public let color: Color

    public init(text: String, symbol: String, color: Color) {
        self.text = text
        self.symbol = symbol
        self.color = color
    }

    public var body: some View {
        HStack(spacing: 3) {
            Image(systemName: symbol)
                .font(.caption2.weight(.semibold))
                .accessibilityHidden(true)
            Text(verbatim: text)
                .font(.caption2.weight(.semibold))
                .lineLimit(1)
        }
        .foregroundStyle(color)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(color.opacity(0.15), in: Capsule())
        .overlay {
            Capsule().strokeBorder(color.opacity(0.35), lineWidth: 0.75)
        }
    }
}

/// Shared read-only grouped list for the Message Board across macOS and iOS.
/// Groups entries into Waiting / Claimed / Closed (with Closed collapsed by default)
/// and renders clear empty, loading, offline, and old-server (404) states.
public struct SharedMessageBoardListView<Item: Identifiable & Sendable>: View {
    public let items: [Item]
    public let entry: (Item) -> FleetBoardEntry
    public let nowMs: Int64
    public let loadState: SharedMessageBoardLoadState
    public let notices: [SharedMessageBoardNotice]
    public let useCardRows: Bool
    public let onSelect: (Item) -> Void
    public let onRefresh: (() -> Void)?

    @State private var closedExpanded = false
    @Environment(\.colorScheme) private var colorScheme

    public init(
        items: [Item],
        entry: @escaping (Item) -> FleetBoardEntry,
        nowMs: Int64,
        loadState: SharedMessageBoardLoadState,
        notices: [SharedMessageBoardNotice] = [],
        useCardRows: Bool = true,
        onSelect: @escaping (Item) -> Void,
        onRefresh: (() -> Void)? = nil
    ) {
        self.items = items
        self.entry = entry
        self.nowMs = nowMs
        self.loadState = loadState
        self.notices = notices
        self.useCardRows = useCardRows
        self.onSelect = onSelect
        self.onRefresh = onRefresh
    }

    private var groups: [FleetBoardGroup<Item>] {
        FleetBoardGrouping.group(items, entry: entry)
    }

    public var body: some View {
        switch loadState {
        case .noServer:
            SharedEmptyTodosView(
                symbol: "server.rack",
                title: SwarmHubL10n.tr("No workspace server configured"),
                detail: SwarmHubL10n.tr("Connect a workspace server to view the message board.")
            )
            .accessibilityIdentifier("board.state.noServer")

        case .loading where items.isEmpty:
            VStack(spacing: 10) {
                ProgressView()
                Text(verbatim: SwarmHubL10n.tr("Loading message board…"))
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .padding(24)
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("board.state.loading")

        case .unsupported where items.isEmpty:
            SharedEmptyTodosView(
                symbol: "arrow.up.circle",
                title: SwarmHubL10n.tr("Message board not available on this workspace yet"),
                detail: SwarmHubL10n.tr("Update your workspace server to enable GET /api/fleet/board.")
            )
            .accessibilityIdentifier("board.state.unsupported")

        case .offline(let message) where items.isEmpty:
            SharedEmptyTodosView(
                symbol: "wifi.exclamationmark",
                title: SwarmHubL10n.tr("Message board unavailable"),
                detail: message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ? SwarmHubL10n.tr("Could not reach the workspace server. Check your connection and try again.")
                    : message,
                actionTitle: onRefresh != nil ? SwarmHubL10n.tr("Refresh") : nil,
                onAction: onRefresh
            )
            .accessibilityIdentifier("board.state.offline")

        default:
            if useCardRows {
                cardScrollContent
            } else {
                insetListContent
            }
        }
    }

    private var cardScrollContent: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                ForEach(notices) { notice in
                    noticeBanner(notice)
                }

                if items.isEmpty {
                    emptyBoardState
                        .padding(.top, 36)
                } else {
                    ForEach(groups) { group in
                        cardSection(group)
                    }
                }
            }
            .padding(18)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var insetListContent: some View {
        List {
            if !notices.isEmpty {
                Section {
                    ForEach(notices) { notice in
                        Label(notice.text, systemImage: notice.symbol)
                            .font(.footnote)
                            .foregroundStyle(resolvedToneColor(notice.tone))
                    }
                }
            }

            ForEach(groups) { group in
                if group.collapsedByDefault {
                    Section {
                        if closedExpanded {
                            ForEach(group.items) { item in
                                let rowEntry = entry(item)
                                SharedMessageBoardRowView(
                                    entry: rowEntry,
                                    nowMs: nowMs,
                                    rowIdentifier: "board.entry.\(rowEntry.id)",
                                    onTap: { onSelect(item) }
                                )
                                .padding(.vertical, 2)
                            }
                        }
                    } header: {
                        collapsibleSectionHeader(group, listSectionStyle: true)
                    }
                } else {
                    Section {
                        ForEach(group.items) { item in
                            let rowEntry = entry(item)
                            SharedMessageBoardRowView(
                                entry: rowEntry,
                                nowMs: nowMs,
                                rowIdentifier: "board.entry.\(rowEntry.id)",
                                onTap: { onSelect(item) }
                            )
                            .padding(.vertical, 2)
                        }
                    } header: {
                        SharedTodoSectionHeader(
                            title: group.title,
                            count: group.items.count,
                            symbol: group.symbolName,
                            listSectionStyle: true
                        )
                        .accessibilityIdentifier("board.section.\(group.section.rawValue)")
                    }
                }
            }
        }
        #if os(iOS)
        .listStyle(.insetGrouped)
        #endif
        .overlay {
            if items.isEmpty && notices.isEmpty {
                emptyBoardState
            }
        }
    }

    @ViewBuilder
    private func cardSection(_ group: FleetBoardGroup<Item>) -> some View {
        if group.collapsedByDefault {
            VStack(alignment: .leading, spacing: 8) {
                collapsibleSectionHeader(group, listSectionStyle: false)
                    .padding(.top, 4)
                if closedExpanded {
                    ForEach(group.items) { item in
                        cardRow(item)
                    }
                }
            }
        } else {
            VStack(alignment: .leading, spacing: 8) {
                SharedTodoSectionHeader(
                    title: group.title,
                    count: group.items.count,
                    symbol: group.symbolName
                )
                .padding(.top, 4)
                .accessibilityIdentifier("board.section.\(group.section.rawValue)")

                ForEach(group.items) { item in
                    cardRow(item)
                }
            }
        }
    }

    private func cardRow(_ item: Item) -> some View {
        let rowEntry = entry(item)
        return SharedMessageBoardRowView(
            entry: rowEntry,
            nowMs: nowMs,
            rowIdentifier: "board.entry.\(rowEntry.id)",
            onTap: { onSelect(item) }
        )
        .padding(10)
        .background(SwarmHubPalette.raised.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 8))
        .overlay {
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme).opacity(0.6), lineWidth: 0.5)
        }
    }

    private func collapsibleSectionHeader(_ group: FleetBoardGroup<Item>, listSectionStyle: Bool) -> some View {
        Button {
            withAnimation(.easeInOut(duration: 0.18)) {
                closedExpanded.toggle()
            }
        } label: {
            HStack(spacing: 6) {
                Image(systemName: closedExpanded ? "chevron.down" : "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                SharedTodoSectionHeader(
                    title: group.title,
                    count: group.items.count,
                    symbol: group.symbolName,
                    listSectionStyle: listSectionStyle
                )
                Spacer(minLength: 4)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(group.title), \(FleetBoardPresentation.entryCountLabel(group.items.count))")
        .accessibilityValue(closedExpanded ? SwarmHubL10n.tr("Expanded") : SwarmHubL10n.tr("Collapsed"))
        .accessibilityAddTraits(.isHeader)
        .accessibilityIdentifier("board.section.closed.toggle")
    }

    private var emptyBoardState: some View {
        SharedEmptyTodosView(
            symbol: "tray",
            title: SwarmHubL10n.tr("Message board is empty"),
            detail: SwarmHubL10n.tr("Unrouted messages from bots appear here until claimed and closed.")
        )
        .accessibilityIdentifier("board.state.empty")
    }

    private func noticeBanner(_ notice: SharedMessageBoardNotice) -> some View {
        HStack(spacing: 8) {
            Image(systemName: notice.symbol)
                .foregroundStyle(resolvedToneColor(notice.tone))
                .accessibilityHidden(true)
            Text(verbatim: notice.text)
                .font(.callout)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(10)
        .background(SwarmHubPalette.raised.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 8))
        .overlay {
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme))
        }
    }

    private func resolvedToneColor(_ tone: SharedTodoTone) -> Color {
        switch tone {
        case .failure: SwarmHubPalette.failure.color(for: colorScheme)
        case .caution: SwarmHubPalette.caution.color(for: colorScheme)
        case .accent: .accentColor
        case .good: SwarmHubPalette.good.color(for: colorScheme)
        case .neutral: .secondary
        }
    }
}

/// Shared read-only detail view for a single Message Board entry, showing metadata and a short history timeline.
public struct SharedMessageBoardDetailView: View {
    public let entry: FleetBoardEntry
    public let nowMs: Int64
    public let historyState: SharedMessageBoardHistoryState

    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    public init(
        entry: FleetBoardEntry,
        nowMs: Int64,
        historyState: SharedMessageBoardHistoryState
    ) {
        self.entry = entry
        self.nowMs = nowMs
        self.historyState = historyState
    }

    private var overdue: Bool { entry.isOverdue(nowMs: nowMs) }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                summaryCard
                metadataCard
                historyCard
            }
            .padding(18)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("board.detail")
    }

    private var summaryCard: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                SharedPillBadge(
                    entry.stateLabel(),
                    color: statePillColor,
                    backgroundOpacity: 0.16,
                    horizontalPadding: 8,
                    verticalPadding: 3
                )
                if entry.isUrgent {
                    SharedBoardAlertBadge(
                        text: SwarmHubL10n.tr("Urgent"),
                        symbol: "exclamationmark.circle.fill",
                        color: SwarmHubPalette.failure.color(for: colorScheme)
                    )
                }
                if overdue {
                    SharedBoardAlertBadge(
                        text: SwarmHubL10n.tr("Overdue"),
                        symbol: "clock.badge.exclamationmark",
                        color: SwarmHubPalette.caution.color(for: colorScheme)
                    )
                }
                Spacer(minLength: 4)
                Text(verbatim: "#\(entry.id)")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            if !entry.headline.isEmpty {
                Text(verbatim: entry.headline)
                    .font(.headline)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }

            if let secondary = entry.secondarySummary {
                Text(verbatim: secondary)
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SwarmHubPalette.raised.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 10))
        .overlay {
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme).opacity(0.7), lineWidth: 0.5)
        }
    }

    private var metadataCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            metadataRow(label: SwarmHubL10n.tr("Sender"), value: entry.sender)
            if !entry.channelLabel().isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Channel"), value: entry.channelLabel())
            }
            if !entry.account.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Account"), value: entry.account)
            }
            metadataRow(
                label: SwarmHubL10n.tr("Waiting time"),
                value: FleetBoardPresentation.waitingLabel(for: entry, nowMs: nowMs)
            )
            if let owner = entry.ownerDisplayName {
                metadataRow(label: SwarmHubL10n.tr("Claimed"), value: owner)
            }
            if !entry.posterDisplayName.isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Posted"), value: entry.posterDisplayName)
            }
            if !entry.suggestedBots.isEmpty {
                metadataRow(
                    label: SwarmHubL10n.tr("Suggested bots"),
                    value: entry.suggestedBots.joined(separator: ", ")
                )
            }
            if let reason = entry.closeReason?.trimmingCharacters(in: .whitespacesAndNewlines), !reason.isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Close reason"), value: reason)
            }
            if !entry.link.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Original link"), value: entry.link)
            }
            if !entry.threadID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Thread"), value: entry.threadID)
            }
            if !entry.messageRef.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                metadataRow(label: SwarmHubL10n.tr("Reference"), value: entry.messageRef)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SwarmHubPalette.raised.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 10))
        .overlay {
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme).opacity(0.7), lineWidth: 0.5)
        }
    }

    @ViewBuilder
    private func metadataRow(label: String, value: String) -> some View {
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            Group {
                if dynamicTypeSize.isAccessibilitySize {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: label)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text(verbatim: trimmed)
                            .font(.callout)
                            .foregroundStyle(.primary)
                            .textSelection(.enabled)
                    }
                } else {
                    HStack(alignment: .firstTextBaseline, spacing: 12) {
                        Text(verbatim: label)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .frame(minWidth: 108, alignment: .leading)
                        Text(verbatim: trimmed)
                            .font(.callout)
                            .foregroundStyle(.primary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .textSelection(.enabled)
                    }
                }
            }
            .accessibilityElement(children: .combine)
        }
    }

    private var historyCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(verbatim: SwarmHubL10n.tr("History"))
                .font(.headline)
                .accessibilityAddTraits(.isHeader)

            switch historyState {
            case .loading:
                HStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                    Text(verbatim: SwarmHubL10n.tr("Loading history…"))
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("board.history.loading")

            case .unsupported:
                Label(
                    SwarmHubL10n.tr("Message board not available on this workspace yet"),
                    systemImage: "arrow.up.circle"
                )
                .font(.callout)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("board.history.unsupported")

            case .failed(let message):
                Label(
                    message.isEmpty ? SwarmHubL10n.tr("Could not load history.") : message,
                    systemImage: "wifi.exclamationmark"
                )
                .font(.callout)
                .foregroundStyle(SwarmHubPalette.caution.color(for: colorScheme))
                .accessibilityIdentifier("board.history.failed")

            case .loaded(let items):
                if items.isEmpty {
                    Text(verbatim: SwarmHubL10n.tr("No history recorded yet."))
                        .font(.callout)
                        .foregroundStyle(.secondary)
                } else {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(items.enumerated()), id: \.element.id) { index, item in
                            timelineRow(item, isLast: index == items.count - 1)
                        }
                    }
                    .accessibilityIdentifier("board.history.timeline")
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SwarmHubPalette.raised.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 10))
        .overlay {
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme).opacity(0.7), lineWidth: 0.5)
        }
    }

    private func timelineRow(_ item: FleetBoardHistoryItem, isLast: Bool) -> some View {
        let dotColor = timelineColor(for: item)
        let timestamp = Date(timeIntervalSince1970: Double(item.atMs) / 1000.0)
        let headline = FleetBoardPresentation.historyHeadline(for: item)
        let detail = FleetBoardPresentation.historyDetailText(for: item)

        return HStack(alignment: .top, spacing: 10) {
            VStack(spacing: 0) {
                Image(systemName: item.symbolName)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(dotColor)
                    .frame(width: 18, height: 18)
                    .accessibilityHidden(true)
                if !isLast {
                    Rectangle()
                        .fill(SwarmHubPalette.separator.color(for: colorScheme))
                        .frame(width: 1.5)
                        .frame(minHeight: 20, maxHeight: .infinity)
                        .accessibilityHidden(true)
                }
            }

            VStack(alignment: .leading, spacing: 2) {
                if dynamicTypeSize.isAccessibilitySize {
                    Text(verbatim: headline)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.primary)
                    Text(timestamp, format: .dateTime.month(.abbreviated).day().hour().minute())
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                } else {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(verbatim: headline)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.primary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        Text(timestamp, format: .dateTime.month(.abbreviated).day().hour().minute())
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                if let detail {
                    Text(verbatim: detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.bottom, isLast ? 0 : 12)
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("board.history.item.\(item.id)")
    }

    private var statePillColor: Color {
        switch entry.parsedState {
        case .open:
            overdue ? SwarmHubPalette.caution.color(for: colorScheme) : .accentColor
        case .claimed:
            .accentColor
        case .closed:
            SwarmHubPalette.good.color(for: colorScheme)
        }
    }

    private func timelineColor(for item: FleetBoardHistoryItem) -> Color {
        switch item.parsedAction {
        case .posted, .imported: .secondary
        case .claimed: .accentColor
        case .released: SwarmHubPalette.caution.color(for: colorScheme)
        case .closed: SwarmHubPalette.good.color(for: colorScheme)
        case .escalated: SwarmHubPalette.failure.color(for: colorScheme)
        case .other: .secondary
        }
    }
}
