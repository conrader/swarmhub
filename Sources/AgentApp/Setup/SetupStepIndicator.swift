import SwiftUI

/// Visual step progression bar pinned at the top of the setup wizard.
/// Shows the steps everyone goes through with completed checkmarks and the current one marked, and a quiet pill on the
/// screens after them: the bot's own, More bots and Projects.
struct SetupStepIndicator: View {
    let flow: SetupFlow
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: 0) {
            ForEach(Array(SetupFlow.Step.coreSteps.enumerated()), id: \.element) { index, step in
                let state = flow.progressState(for: step)
                stepItem(index: index, title: WizardCopy.steps[index], state: state)
                if index < SetupFlow.Step.coreSteps.count - 1 {
                    connector(completed: state == .completed)
                }
            }
            if !SetupFlow.Step.coreSteps.contains(flow.step) {
                optionalBadge
                    .padding(.leading, 10)
                    .transition(.opacity)
            }
        }
        .padding(.horizontal, 24)
        .padding(.vertical, 12)
        .frame(maxWidth: .infinity)
        .background(AppColor.panel)
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: flow.step)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(WizardCopy.progress(flow))
    }

    private func stepItem(index: Int, title: String, state: SetupFlow.StepProgressState) -> some View {
        HStack(spacing: 6) {
            ZStack {
                switch state {
                case .completed:
                    Circle()
                        .fill(AppColor.good.opacity(0.18))
                        .frame(width: 20, height: 20)
                    Image(systemName: "checkmark")
                        .font(.system(size: 10, weight: .bold))
                        .foregroundStyle(AppColor.good)
                case .current:
                    Circle()
                        .fill(.tint)
                        .frame(width: 20, height: 20)
                    Text("\(index + 1)")
                        .font(.system(size: 11, weight: .bold).monospacedDigit())
                        .foregroundStyle(AppColor.onAccent)
                case .upcoming:
                    Circle()
                        .strokeBorder(AppColor.outline, lineWidth: 1.25)
                        .frame(width: 20, height: 20)
                    Text("\(index + 1)")
                        .font(.system(size: 11, weight: .medium).monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            .accessibilityHidden(true)

            Text(title)
                .font(.caption.weight(state == .current ? .semibold : .medium))
                .foregroundStyle(state == .current ? .primary : .secondary)
                .lineLimit(1)
        }
    }

    private func connector(completed: Bool) -> some View {
        Rectangle()
            .fill(completed ? AppColor.good.opacity(0.45) : AppColor.outline.opacity(0.5))
            .frame(height: 1.5)
            .frame(minWidth: 12, maxWidth: 28)
            .padding(.horizontal, 6)
            .accessibilityHidden(true)
    }

    private var optionalBadge: some View {
        Text(flow.step == .mainBot ? WizardCopy.mainStep : WizardCopy.optionalBadge)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(.secondary)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(Capsule().fill(Color.primary.opacity(0.07)))
    }
}

/// Calm inline banner used across onboarding steps for status guidance, privacy notes, and resume hints.
struct SetupInlineBanner: View {
    enum Tone {
        case neutral, good, caution

        var iconColor: Color {
            switch self {
            case .neutral: AppColor.secondaryText
            case .good: AppColor.good
            case .caution: AppColor.caution
            }
        }

        var fillColor: Color {
            switch self {
            case .neutral: AppColor.raised
            case .good: AppColor.good.opacity(0.10)
            case .caution: AppColor.caution.opacity(0.10)
            }
        }

        var borderColor: Color {
            switch self {
            case .neutral: Color.primary.opacity(0.07)
            case .good: AppColor.good.opacity(0.28)
            case .caution: AppColor.caution.opacity(0.28)
            }
        }
    }

    let symbol: String
    let text: String
    var tone: Tone = .neutral

    var body: some View {
        HStack(alignment: .top, spacing: 9) {
            Image(systemName: symbol)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(tone.iconColor)
                .padding(.top, 1)
                .accessibilityHidden(true)
            Text(text)
                .font(.callout)
                .foregroundStyle(tone == .neutral ? AppColor.secondaryText : .primary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(tone.fillColor, in: RoundedRectangle(cornerRadius: AppleMetrics.tileCorner, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: AppleMetrics.tileCorner, style: .continuous)
                .strokeBorder(tone.borderColor, lineWidth: 1)
        }
        .accessibilityElement(children: .combine)
    }
}
