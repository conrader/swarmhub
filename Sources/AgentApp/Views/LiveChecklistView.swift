import SwarmHubUI
import SwiftUI

/// The bot's plan above the chat composer while the work goes on or waits for a helper.
struct LiveChecklistView: View {
    let plan: TurnPlan

    var body: some View {
        TurnPlanCard(plan: plan, style: .chat)
            .padding(.vertical, 4)
            .modifier(ReadingInset())
    }
}

/// The finished plan under its answer, folded to one line.
struct MessagePlanView: View {
    let plan: TurnPlan

    var body: some View { TurnPlanSummary(plan: plan, style: .chat) }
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
