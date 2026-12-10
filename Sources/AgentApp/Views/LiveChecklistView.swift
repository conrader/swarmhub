import SwiftUI

/// Collapsible live checklist pinned above the chat composer while a bot reports active steps.
struct LiveChecklistView: View {
    let steps: [HerdrTodoStep]
    let tint: BotTint

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var userExpanded: Bool?

    private var isExpanded: Bool {
        userExpanded ?? (steps.count <= 6)
    }

    private var allDone: Bool {
        !steps.isEmpty && steps.doneCount == steps.totalCount
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: allDone ? "checkmark.circle.fill" : "checklist")
                    .foregroundStyle(allDone ? AppColor.secondaryText : tint.ink)
                    .font(.caption)
                    .accessibilityHidden(true)
                Text("Checklist · \(steps.doneCount)/\(steps.totalCount)")
                    .font(.caption.weight(.semibold))
                    .monospacedDigit().lineLimit(1).layoutPriority(1)
                    .accessibilityAddTraits(.isHeader)
                if !isExpanded, let active = steps.activeTitle {
                    Text(active)
                        .font(.caption)
                        .foregroundStyle(AppColor.secondaryText)
                        .lineLimit(1)
                }
                Spacer(minLength: 4)
                Button {
                    withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.16)) {
                        userExpanded = !isExpanded
                    }
                } label: {
                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 22, height: 22)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .controlSize(.small)
                .help(isExpanded ? "Collapse checklist" : "Expand checklist")
                .accessibilityLabel(isExpanded ? "Collapse checklist" : "Expand checklist")
                .accessibilityIdentifier("chat.liveChecklist.toggle")
            }

            if isExpanded {
                if steps.count > 6 {
                    ScrollView { rows }
                        .frame(maxHeight: 168)
                } else {
                    rows
                }
            }
        }
        .padding(.vertical, 4)
        .overlay(alignment: .top) {
            Rectangle().fill(AppColor.separator.opacity(0.65)).frame(height: 0.5)
                .allowsHitTesting(false)
        }
        .padding(.horizontal, 28)
        .frame(maxWidth: 768)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("chat.liveChecklist")
    }

    private var rows: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(steps.enumerated()), id: \.offset) { _, step in
                LiveChecklistStepRow(step: step, reduceMotion: reduceMotion)
            }
        }
    }
}

struct LiveChecklistStepRow: View {
    let step: HerdrTodoStep
    let reduceMotion: Bool

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 7) {
            icon
                .font(.caption)
                .frame(width: 15, alignment: .center)
                .accessibilityHidden(true)
            Text(verbatim: step.title)
                .font(step.isInProgress ? .caption.weight(.medium) : .caption)
                .foregroundStyle(titleColor)
                .strikethrough(step.isSkipped, color: .secondary)
                .lineLimit(2)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(step.title), \(statusLabel)")
    }

    @ViewBuilder private var icon: some View {
        switch step.parsedStatus {
        case .done:
            Image(systemName: "checkmark")
                .foregroundStyle(AppColor.secondaryText)
        case .inProgress:
            Image(systemName: "circle.dotted")
                .foregroundStyle(Color.accentColor)
                .symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion)
        case .pending:
            Image(systemName: "circle")
                .foregroundStyle(.secondary)
        case .skipped:
            Image(systemName: "minus.circle")
                .foregroundStyle(.secondary)
        case .failed:
            Image(systemName: "xmark.circle.fill")
                .foregroundStyle(AppColor.failure)
        }
    }

    private var titleColor: Color {
        switch step.parsedStatus {
        case .done, .skipped: .secondary
        case .inProgress, .pending: .primary
        case .failed: AppColor.failure
        }
    }

    private var statusLabel: String {
        switch step.parsedStatus {
        case .done: "done"
        case .inProgress: "in progress"
        case .pending: "pending"
        case .skipped: "skipped"
        case .failed: "failed"
        }
    }
}
