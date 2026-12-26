import SwarmHubUI
import SwiftUI

/// The bot's plan above the chat composer while the work goes on or waits for a helper.
struct LiveChecklistView: View {
    let plan: TurnPlan

    var body: some View {
        TurnPlanCard(plan: plan, style: TurnPlanStyle())
            .padding(.horizontal, 12)
            .padding(.top, 6)
            .padding(.bottom, 2)
    }
}

/// The finished plan under its answer, folded to one line.
struct MessagePlanView: View {
    let plan: TurnPlan

    var body: some View {
        TurnPlanSummary(plan: plan, style: TurnPlanStyle())
            .padding(.horizontal, 4)
    }
}
