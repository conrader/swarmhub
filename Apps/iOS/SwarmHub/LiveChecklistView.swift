import SwiftUI

/// Compact collapsible banner shown above the chat composer while a bot has active live checklist steps.
struct LiveChecklistView: View {
    let steps: [TodoStep]
    @State private var expanded = false

    private var headerIcon: String {
        if steps.hasFailed { return "exclamationmark.circle.fill" }
        if steps.hasInProgress { return "circle.inset.filled" }
        if steps.allFinished { return "checkmark.circle.fill" }
        return "checklist"
    }

    private var headerColor: Color {
        if steps.hasFailed { return .red }
        if steps.hasInProgress { return .accentColor }
        if steps.allFinished { return .green }
        return .secondary
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                withAnimation(.snappy(duration: 0.22)) { expanded.toggle() }
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: headerIcon)
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(headerColor)
                    Text(steps.summaryLine)
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                    Spacer(minLength: 4)
                    Image(systemName: expanded ? "chevron.down" : "chevron.up")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Live checklist: \(steps.summaryLine)")
            .accessibilityHint(expanded ? "Collapses the step list" : "Expands the full step list")
            .accessibilityIdentifier("chat.liveChecklist.toggle")

            if expanded {
                Divider()
                    .padding(.horizontal, 12)
                ScrollView {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(Array(steps.enumerated()), id: \.offset) { _, step in
                            TodoStepRow(step: step)
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                }
                .frame(maxHeight: 200)
                .fixedSize(horizontal: false, vertical: steps.count <= 6)
            }
        }
        .background(.quaternary.opacity(0.45), in: RoundedRectangle(cornerRadius: 12))
        .padding(.horizontal, 12)
        .padding(.top, 6)
        .padding(.bottom, 2)
    }
}

/// Single step row with SF Symbol status indicator, shared by `LiveChecklistView` and `FleetTodosView`.
struct TodoStepRow: View, Equatable {
    let step: TodoStep

    private var iconColor: Color {
        switch step.status {
        case .pending: .secondary
        case .inProgress: .accentColor
        case .done: .green
        case .skipped: .secondary
        case .failed: .red
        }
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: step.status.symbolName)
                .font(.caption.weight(.semibold))
                .foregroundStyle(iconColor)
                .frame(width: 14)
            Text(step.title)
                .font(.footnote.weight(step.status == .inProgress ? .semibold : .regular))
                .foregroundStyle(step.status == .done || step.status == .skipped ? Color.secondary : Color.primary)
                .strikethrough(step.status == .skipped, color: .secondary)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(step.title), \(step.status.label)")
    }
}
