import SwiftUI

struct GoalStatusView: View {
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let goal: ChatGoal

    private var status: String {
        if bot.sampleProfile != nil, goal.state == .waiting { return "Watching sample" }
        if goal.planApproval == "required" { return "Plan approval needed" }
        if goal.state == .running, store.herdrWaits(bot).waits { return "Waiting for you" }
        return goal.state.rawValue.capitalized
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Goal · \(status)").font(.caption.weight(.semibold))
                    if let steps = goal.stepProgress { Text(steps).font(.caption) }
                    if let spend = goal.spendProgress { Text(spend).font(.caption).help(bot.sampleProfile != nil ? "Offline sample steps cost $0." : "OpenCode reports an estimate. A step already running may exceed the limit.") }
                    Text(goal.objective).lineLimit(2).help(goal.objective)
                    if !goal.detail.isEmpty { Text(goal.detail).font(.caption).lineLimit(2).help(goal.detail) }
                    if goal.serverGoal != nil, goal.state.active {
                        Text("Runs on the server, also while SwarmHub is closed.").font(.caption).foregroundStyle(.secondary)
                    }
                }.accessibilityElement(children: .combine)
                Spacer()
                if goal.planApproval == "required" && goal.serverGoal != nil && bot.sampleProfile == nil {
                    Button("Approve & Run") { store.approveGoal(in: bot) }
                        .buttonStyle(.borderedProminent)
                        .accessibilityLabel("Approve multi-bot goal plan")
                } else if goal.state == .waiting && bot.sampleProfile == nil {
                    Button("Resume") { store.resumeGoal(in: bot) }
                        .disabled(goal.serverGoal == nil && (!store.isIdle(bot) || !store.goalDestinationMatches(bot) || store.herdrWaits(bot).waits))
                        .accessibilityLabel("Resume goal")
                }
                if goal.state.active {
                    Button("Stop goal") { store.stopGoal(in: bot) }
                } else {
                    Button("Dismiss") { store.dismissGoal(in: bot) }
                        .accessibilityLabel("Dismiss goal status")
                }
            }
            if let subtasks = goal.subtasks, !subtasks.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(subtasks) { sub in
                        HStack(spacing: 6) {
                            Text("#\(sub.id)").font(.caption2.monospacedDigit()).foregroundStyle(.secondary)
                            Text(sub.assigneeName).font(.caption.weight(.medium))
                            Text(sub.providerBadge)
                                .font(.caption2)
                                .padding(.horizontal, 5).padding(.vertical, 1)
                                .background(.quaternary, in: Capsule())
                            Text(sub.objective)
                                .font(.caption).foregroundStyle(.secondary)
                                .lineLimit(1)
                            Spacer(minLength: 4)
                            Text(sub.statusBadge)
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(sub.state == "verified" ? .green : (sub.state == "blocked" || sub.state == "failed" ? .orange : .secondary))
                        }
                    }
                }
                .padding(.top, 2)
            }
        }
        .controlSize(.small).padding(.horizontal, 32).padding(.top, 8).frame(maxWidth: 768)
    }
}
