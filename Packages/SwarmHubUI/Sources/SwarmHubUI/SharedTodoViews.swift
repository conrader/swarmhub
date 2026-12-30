import Foundation
import SwarmHubCore
import SwiftUI

/// Semantic visual tone for a tracked todo item.
public enum SharedTodoTone: Equatable, Hashable, Sendable {
    case failure
    case caution
    case accent
    case good
    case neutral

    public var color: Color {
        switch self {
        case .failure: .red
        case .caution: .orange
        case .accent: .accentColor
        case .good: .green
        case .neutral: .secondary
        }
    }
}

/// Pure, unit-testable presentation helpers for tracked Todos across macOS and iOS.
public enum SharedTodoPresentation {
    /// SF Symbol name for a todo row icon: locked items show `lock.fill`, otherwise `todo.symbolName`.
    public static func iconName(for todo: FleetBotTodo) -> String {
        todo.isBlocked && !todo.isWaiting ? "lock.fill" : todo.symbolName
    }

    /// Semantic tone for a todo's status icon and badges.
    public static func tone(for todo: FleetBotTodo, highlightAllStatuses: Bool = true) -> SharedTodoTone {
        if todo.isBlocked { return .neutral }
        if !highlightAllStatuses {
            return todo.isApprovalGate ? .caution : .neutral
        }
        if todo.isFailed { return .failure }
        if todo.isApprovalGate { return .caution }
        if todo.isInProgress { return .accent }
        if todo.isDone { return .good }
        return .neutral
    }

    /// VoiceOver label combining display title and status label.
    public static func accessibilityTitleLabel(for todo: FleetBotTodo, parent: FleetBotTodo? = nil) -> String {
        "\(todo.displayTitle(parent: parent)), \(todo.statusLabel)"
    }

    /// VoiceOver label for the Reopen button on `in_review` or `failed` todos.
    public static func reopenAccessibilityLabel(for todo: FleetBotTodo, parent: FleetBotTodo? = nil) -> String {
        SwarmHubL10n.tr("Reopen %@", todo.displayTitle(parent: parent))
    }

    /// VoiceOver label for the Dismiss button on open todos.
    public static func dismissAccessibilityLabel(for todo: FleetBotTodo, parent: FleetBotTodo? = nil) -> String {
        SwarmHubL10n.tr("Dismiss %@", todo.displayTitle(parent: parent))
    }

    /// Formatted ETA string shown for queued todos with a non-empty ETA.
    public static func formattedETA(for todo: FleetBotTodo) -> String? {
        guard todo.isQueued,
              let eta = todo.eta?.trimmingCharacters(in: .whitespacesAndNewlines),
              !eta.isEmpty else {
            return nil
        }
        return SwarmHubL10n.tr("ETA %@", eta)
    }

    /// Detail text shown inline on fleet todo rows (always for approval gates, optionally for failed todos).
    public static func visibleDetail(for todo: FleetBotTodo, includeFailed: Bool = true) -> String? {
        guard todo.isApprovalGate || (includeFailed && todo.isFailed),
              let detail = todo.detail?.trimmingCharacters(in: .whitespacesAndNewlines),
              !detail.isEmpty else {
            return nil
        }
        return detail
    }

    /// What a waiting todo waits for, in its bot's words.
    public static func waitingReason(for todo: FleetBotTodo) -> String? {
        guard todo.isWaiting,
              let what = todo.waiting?.what.trimmingCharacters(in: .whitespacesAndNewlines),
              !what.isEmpty else {
            return nil
        }
        return SwarmHubL10n.tr("Waits for: %@", what)
    }

    /// When the bot of a waiting todo looks at it again.
    public static func nextCheck(for todo: FleetBotTodo, locale: Locale = .autoupdatingCurrent) -> String? {
        guard todo.isWaiting, let next = todo.waiting?.nextCheckText(locale: locale) else { return nil }
        return SwarmHubL10n.tr("Next check: %@", next)
    }

    /// VoiceOver label for ending the wait of a todo.
    public static func continueAccessibilityLabel(for todo: FleetBotTodo, parent: FleetBotTodo? = nil) -> String {
        SwarmHubL10n.tr("Continue %@ now", todo.displayTitle(parent: parent))
    }

    /// Tooltip/help copy derived from blocked reference badges.
    public static func blockedHelpText(for todo: FleetBotTodo) -> String? {
        todo.blockedReferencesText?.replacingOccurrences(of: " · ", with: ". ")
    }

    /// Ratio pill string (`"done/total"`) for grouped todo tree parents.
    public static func treeRatioBadge(done: Int, total: Int) -> String {
        "\(done)/\(total)"
    }

    /// VoiceOver value (`"X of Y steps done"`) for grouped todo tree parents.
    public static func treeProgressValue(done: Int, total: Int) -> String {
        SwarmHubL10n.tr("%lld of %lld steps done", done, total)
    }

    /// VoiceOver label for grouped todo tree parents, prefixing bot name when shown across bots.
    public static func treeAccessibilityLabel(for todo: FleetBotTodo, showsBotTag: Bool) -> String {
        showsBotTag ? "\(todo.botName), \(todo.title)" : todo.title
    }
}

/// Shared status icon / badge for tracked todos, supporting both inspector pulse animations and compact fleet rows.
public struct SharedTodoStatusBadge: View {
    public let todo: FleetBotTodo
    public let highlightAllStatuses: Bool
    public let animateInProgress: Bool
    public let font: Font

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme

    public init(
        todo: FleetBotTodo,
        highlightAllStatuses: Bool = true,
        animateInProgress: Bool = false,
        font: Font = .body
    ) {
        self.todo = todo
        self.highlightAllStatuses = highlightAllStatuses
        self.animateInProgress = animateInProgress
        self.font = font
    }

    private var symbolName: String {
        if animateInProgress {
            switch todo.parsedStatus {
            case .failed: return "exclamationmark.triangle.fill"
            case .inReview: return "checkmark.shield.fill"
            case .inProgress: return todo.parsedSource == .helper ? "bolt.circle.fill" : "circle.dotted"
            case .queued: return todo.isBlocked ? "lock.fill" : "circle"
            case .waiting, .unknown, .dismissed: return todo.symbolName
            case .done: return "checkmark.circle.fill"
            }
        }
        return SharedTodoPresentation.iconName(for: todo)
    }

    private var resolvedColor: Color {
        switch SharedTodoPresentation.tone(for: todo, highlightAllStatuses: highlightAllStatuses) {
        case .failure: SwarmHubPalette.failure.color(for: colorScheme)
        case .caution: SwarmHubPalette.caution.color(for: colorScheme)
        case .accent: .accentColor
        case .good: SwarmHubPalette.good.color(for: colorScheme)
        case .neutral: .secondary
        }
    }

    public var body: some View {
        let icon = Image(systemName: symbolName)
            .font(font)
            .foregroundStyle(resolvedColor)
            .accessibilityHidden(true)

        if animateInProgress && todo.isInProgress {
            icon.symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion)
        } else {
            icon
        }
    }
}

/// Why a todo waits and when its bot looks at it again. Shows nothing for a todo that does not wait.
public struct SharedTodoWaitLines: View {
    public let todo: FleetBotTodo
    public let font: Font

    public init(todo: FleetBotTodo, font: Font = .caption) {
        self.todo = todo
        self.font = font
    }

    public var body: some View {
        if let reason = SharedTodoPresentation.waitingReason(for: todo) {
            Text(verbatim: reason)
                .font(font)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        if let next = SharedTodoPresentation.nextCheck(for: todo) {
            Label(next, systemImage: "calendar")
                .font(font)
                .foregroundStyle(.secondary)
        }
    }
}

/// Shared section header for grouped todo lists across macOS and iOS.
public struct SharedTodoSectionHeader: View {
    public let title: String
    public let count: Int
    public let symbol: String
    public let tint: Color?
    public let compact: Bool

    public let listSectionStyle: Bool

    public init(
        title: String,
        count: Int,
        symbol: String,
        tint: Color? = nil,
        compact: Bool = false,
        listSectionStyle: Bool = false
    ) {
        self.title = title
        self.count = count
        self.symbol = symbol
        self.tint = tint
        self.compact = compact
        self.listSectionStyle = listSectionStyle
    }

    public var body: some View {
        if listSectionStyle {
            HStack(spacing: 5) {
                Image(systemName: symbol)
                    .foregroundStyle(tint ?? .secondary)
                    .accessibilityHidden(true)
                Text(title)
                    .foregroundStyle(tint.map { AnyShapeStyle($0) } ?? AnyShapeStyle(.secondary))
                Text("\(count)")
                    .monospacedDigit()
                    .foregroundStyle(countStyle)
            }
            .accessibilityElement(children: .combine)
            .accessibilityAddTraits(.isHeader)
        } else {
            HStack(spacing: compact ? 5 : 6) {
                Image(systemName: symbol)
                    .font(compact ? .caption2.weight(.semibold) : .callout.weight(.semibold))
                    .foregroundStyle(tint ?? .secondary)
                    .accessibilityHidden(true)
                Text(title)
                    .font(compact ? .caption.weight(.semibold) : .headline)
                    .foregroundStyle(tint.map { AnyShapeStyle($0) } ?? AnyShapeStyle(.primary))
                Text("\(count)")
                    .font(compact ? .caption2.monospacedDigit() : .callout.monospacedDigit())
                    .foregroundStyle(countStyle)
            }
            .accessibilityElement(children: .combine)
            .accessibilityAddTraits(.isHeader)
        }
    }

    private var countStyle: AnyShapeStyle {
        guard let tint else { return AnyShapeStyle(.secondary) }
        if tint == .secondary {
            return AnyShapeStyle(.tertiary)
        }
        return AnyShapeStyle(tint.opacity(0.8))
    }
}

/// Shared tracked-todo row used by both macOS `FleetTodosView` and iOS `FleetTodosView`.
/// Shows status (including `in_review` reviewer detail) and optional Reopen / Dismiss controls;
/// never shows a person-facing Approve button on `bot_todos`.
public struct SharedTodoRowView: View {
    public let todo: FleetBotTodo
    public let parent: FleetBotTodo?
    public let rowIdentifier: String
    public let updating: Bool
    public let highlightAllStatuses: Bool
    public let showETA: Bool
    public let showFailedDetail: Bool
    public let onTap: (() -> Void)?
    public let onReopen: (() -> Void)?
    public let onContinue: (() -> Void)?
    public let onDismiss: (() -> Void)?

    public init(
        todo: FleetBotTodo,
        parent: FleetBotTodo? = nil,
        rowIdentifier: String,
        updating: Bool = false,
        highlightAllStatuses: Bool = true,
        showETA: Bool = true,
        showFailedDetail: Bool = true,
        onTap: (() -> Void)? = nil,
        onReopen: (() -> Void)? = nil,
        onContinue: (() -> Void)? = nil,
        onDismiss: (() -> Void)? = nil
    ) {
        self.todo = todo
        self.parent = parent
        self.rowIdentifier = rowIdentifier
        self.updating = updating
        self.highlightAllStatuses = highlightAllStatuses
        self.showETA = showETA
        self.showFailedDetail = showFailedDetail
        self.onTap = onTap
        self.onReopen = onReopen
        self.onContinue = onContinue
        self.onDismiss = onDismiss
    }

    private var displayTitle: String {
        todo.displayTitle(parent: parent)
    }

    public var body: some View {
        HStack(alignment: .top, spacing: 10) {
            SharedTodoStatusBadge(
                todo: todo,
                highlightAllStatuses: highlightAllStatuses,
                animateInProgress: false,
                font: .body
            )
            .frame(width: 20, alignment: .center)
            .padding(.top, 1)

            if let onTap {
                Button(action: onTap) {
                    detailsColumn
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            } else {
                detailsColumn
                    .frame(maxWidth: .infinity, alignment: .leading)
            }

            if todo.isOpen, (onReopen != nil && (todo.isInReview || todo.isFailed)) || onDismiss != nil {
                HStack(spacing: 6) {
                    if todo.isInReview || todo.isFailed, let onReopen {
                        reopenButton(action: onReopen)
                    }
                    if let onDismiss {
                        dismissButton(action: onDismiss)
                    }
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(rowIdentifier)
    }

    private var detailsColumn: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(verbatim: displayTitle)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.primary)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityLabel(SharedTodoPresentation.accessibilityTitleLabel(for: todo, parent: parent))

            HStack(spacing: 6) {
                Text(verbatim: todo.botName)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if showETA, let etaText = SharedTodoPresentation.formattedETA(for: todo) {
                    Text("·")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                    Text(verbatim: etaText)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            SharedTodoWaitLines(todo: todo)

            if let blockedText = todo.blockedReferencesText {
                let badge = SharedPillBadge(
                    blockedText,
                    color: .secondary,
                    backgroundOpacity: 0.14,
                    horizontalPadding: 7,
                    verticalPadding: 2
                )
                .accessibilityIdentifier("\(rowIdentifier).blocked")

                #if os(macOS)
                if let helpText = SharedTodoPresentation.blockedHelpText(for: todo) {
                    badge.help(helpText)
                } else {
                    badge
                }
                #else
                badge
                #endif
            }

            if let detail = SharedTodoPresentation.visibleDetail(for: todo, includeFailed: showFailedDetail) {
                Text(verbatim: detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(3)
            }
        }
    }

    private func reopenButton(action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Label(SwarmHubL10n.tr("Reopen"), systemImage: "arrow.uturn.backward")
                .labelStyle(.iconOnly)
        }
        .controlSize(.small)
        .buttonStyle(.bordered)
        .disabled(updating)
        .accessibilityLabel(SharedTodoPresentation.reopenAccessibilityLabel(for: todo, parent: parent))
        .accessibilityIdentifier("\(rowIdentifier).reopen")
    }

    /// Dismissing is rare and hides the task, so it sits in a menu instead of beside every row. So does ending a wait:
    /// a waiting todo has no Start button, because nothing is to be done yet.
    private func dismissButton(action: @escaping () -> Void) -> some View {
        Menu {
            if todo.isWaiting, !todo.isBlocked, let onContinue {
                Button(action: onContinue) {
                    Label(SwarmHubL10n.tr("Continue now"), systemImage: "play")
                }
                .accessibilityLabel(SharedTodoPresentation.continueAccessibilityLabel(for: todo, parent: parent))
                .accessibilityIdentifier("\(rowIdentifier).continue")
            }
            Button(role: .destructive, action: action) {
                Label(SwarmHubL10n.tr("Dismiss"), systemImage: "xmark")
            }
            .accessibilityLabel(SharedTodoPresentation.dismissAccessibilityLabel(for: todo, parent: parent))
            .accessibilityIdentifier("\(rowIdentifier).dismiss")
        } label: {
            Label(SwarmHubL10n.tr("More"), systemImage: "ellipsis")
                .labelStyle(.iconOnly)
        }
        .menuIndicator(.hidden)
        .fixedSize()
        .controlSize(.small)
        .buttonStyle(.bordered)
        .disabled(updating)
        .accessibilityIdentifier("\(rowIdentifier).more")
    }
}

/// Shared tree-group summary row header for parent todos (`BotTodoTree.Node`), showing `#id title`,
/// leaf completion ratio pill, optional bot name, and linear progress bar.
public struct SharedTodoTreeRow: View {
    public let todo: FleetBotTodo
    public let doneLeafCount: Int
    public let totalLeafCount: Int
    public let showsBotTag: Bool

    public init(
        node: BotTodoTree.Node,
        showsBotTag: Bool = false
    ) {
        self.todo = node.todo
        self.doneLeafCount = node.doneLeafCount
        self.totalLeafCount = node.totalLeafCount
        self.showsBotTag = showsBotTag
    }

    public init(
        todo: FleetBotTodo,
        doneLeafCount: Int,
        totalLeafCount: Int,
        showsBotTag: Bool = false
    ) {
        self.todo = todo
        self.doneLeafCount = doneLeafCount
        self.totalLeafCount = totalLeafCount
        self.showsBotTag = showsBotTag
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 5) {
                Text(verbatim: "#\(todo.id) \(todo.title)")
                    .font(.caption.weight(.semibold))
                    .frame(maxWidth: .infinity, alignment: .leading)
                SharedPillBadge(
                    SharedTodoPresentation.treeRatioBadge(done: doneLeafCount, total: totalLeafCount),
                    color: .accentColor,
                    backgroundOpacity: 0.14,
                    horizontalPadding: 5,
                    verticalPadding: 1
                )
                .accessibilityHidden(true)
            }
            if showsBotTag {
                Text(verbatim: todo.botName)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            ProgressView(
                value: Double(doneLeafCount),
                total: Double(max(totalLeafCount, 1))
            )
            .progressViewStyle(.linear)
            .controlSize(.mini)
            .accessibilityHidden(true)
        }
        .accessibilityLabel(SharedTodoPresentation.treeAccessibilityLabel(for: todo, showsBotTag: showsBotTag))
        .accessibilityValue(SharedTodoPresentation.treeProgressValue(done: doneLeafCount, total: totalLeafCount))
    }
}

/// Shared empty state view for Todos screens across macOS and iOS.
public struct SharedEmptyTodosView: View {
    public let symbol: String
    public let title: String
    public let detail: String
    public let actionTitle: String?
    public let onAction: (() -> Void)?

    public init(
        symbol: String,
        title: String,
        detail: String,
        actionTitle: String? = nil,
        onAction: (() -> Void)? = nil
    ) {
        self.symbol = symbol
        self.title = title
        self.detail = detail
        self.actionTitle = actionTitle
        self.onAction = onAction
    }

    public var body: some View {
        VStack(spacing: 8) {
            Image(systemName: symbol)
                .font(.system(size: 28))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(title)
                .font(.headline)
            Text(detail)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 360)
            if let actionTitle, let onAction {
                Button(actionTitle, action: onAction)
                    .buttonStyle(.borderedProminent)
                    .padding(.top, 4)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(24)
    }
}
