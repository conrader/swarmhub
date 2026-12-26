import SwarmHubUI
import SwiftUI

/// The bot's plan above the chat composer while the work goes on or waits for a helper.
/// The standing bot says the plan's sentence; the card shows only the steps.
struct LiveChecklistView: View {
    /// Below this height of the chat (a window of about 700 points) the card keeps to three rows.
    static let lowChat: CGFloat = 650
    static let rowsWhenLow = 3
    let plan: TurnPlan
    let tint: BotTint
    @Environment(\.chatIsLow) private var low

    static func style(tint: BotTint, low: Bool) -> TurnPlanStyle {
        var style = TurnPlanStyle.chat
        style.saysOnlySteps = true; style.turns = false; style.progress = AnyShapeStyle(tint.send)
        if low { style.rows = rowsWhenLow; style.limit = 180 }
        return style
    }

    var body: some View {
        TurnPlanCard(plan: plan, style: Self.style(tint: tint, low: low))
            .padding(.vertical, 4)
            .modifier(ReadingInset())
    }
}

/// The finished plan under its answer, folded to one line.
struct MessagePlanView: View {
    let plan: TurnPlan

    var body: some View { TurnPlanSummary(plan: plan, style: .chat) }
}

extension EnvironmentValues {
    /// The chat has little height, so what stands over the message box must leave it to the messages.
    @Entry var chatIsLow = false
    /// The bot on the message box says what it does now, so the chat does not say it again.
    @Entry var botSaysItsWork = false
}

private extension TurnPlanStyle {
    static var chat: TurnPlanStyle {
        TurnPlanStyle(
            quiet: AnyShapeStyle(AppColor.secondaryText),
            card: AnyShapeStyle(AppColor.raised),
            line: AnyShapeStyle(AppColor.separator),
            failure: AnyShapeStyle(AppColor.failure),
            font: .system(size: ReadingMetrics.typeSize),
            noteFont: .caption,
            target: 24,
            limit: 320
        )
    }
}
