import SwiftUI

struct GoalStatusView: View {
    let bot: Bot
    let goal: ChatGoal

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            GoalStatusViewBody(store: relay.store, bot: bot, goal: goal)
        }
    }
}

private struct GoalStatusViewBody: View {
    let store: AppStore
    let bot: Bot
    let goal: ChatGoal

    private var status: String {
        if bot.sampleProfile != nil, goal.state == .waiting { return "Watching sample" }
        if goal.planApproval == "required" { return "Plan approval needed" }
        if goal.state == .running, store.herdrWaits(bot).waits { return "Waiting for you" }
        return goal.state.rawValue.capitalized
    }

    private var metadataLine: String? {
        let parts = [goal.stepProgress, goal.spendProgress].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    private func badgeColor(for state: String) -> Color {
        switch state {
        case "verified": AppColor.good
        case "blocked": AppColor.caution
        case "failed": AppColor.failure
        default: AppColor.secondaryText
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Goal · \(status)").font(.caption.weight(.semibold))
                    LongGoalWaitWarning(bot: bot, goal: goal, showsActions: false)
                    if let meta = metadataLine {
                        Text(meta).font(.caption).foregroundStyle(AppColor.secondaryText)
                            .help(goal.spendProgress == nil ? meta : (bot.sampleProfile != nil ? "Offline sample steps cost $0." : "OpenCode reports an estimate. A step already running may exceed the limit."))
                    }
                    Text(goal.objective)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                        .help(goal.objective)
                    if !goal.detail.isEmpty {
                        Text(goal.detail).font(.caption).lineLimit(2)
                            .fixedSize(horizontal: false, vertical: true)
                            .help(goal.detail)
                    }
                    if goal.serverGoal != nil, goal.state.active {
                        Text("Runs on the server, also while SwarmHub is closed.").font(.caption).foregroundStyle(AppColor.secondaryText)
                    }
                }.accessibilityElement(children: .combine)
                Spacer(minLength: 8)
                GoalActions(bot: bot, goal: goal)
            }
            if let subtasks = goal.subtasks, !subtasks.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(subtasks) { sub in
                        let summary = sub.reportSummary.trimmingCharacters(in: .whitespacesAndNewlines)
                        let tip = summary.isEmpty ? sub.objective : "\(sub.objective)\nResult: \(summary)"
                        VStack(alignment: .leading, spacing: 1) {
                            HStack(spacing: 6) {
                                Text("#\(sub.id)").font(.caption2.monospacedDigit()).foregroundStyle(AppColor.secondaryText)
                                Text(sub.assigneeName).font(.caption.weight(.medium))
                                Text(sub.providerBadge)
                                    .font(.caption2)
                                    .padding(.horizontal, 5).padding(.vertical, 1)
                                    .background(.quaternary, in: Capsule())
                                Text(sub.objective)
                                    .font(.caption).foregroundStyle(AppColor.secondaryText)
                                    .lineLimit(1)
                                Spacer(minLength: 4)
                                Text(sub.statusBadge)
                                    .font(.caption.weight(.medium)).fixedSize(horizontal: true, vertical: false)
                                    .foregroundStyle(badgeColor(for: sub.state))
                            }
                            if !summary.isEmpty {
                                Text("↳ \(summary)")
                                    .font(.caption2).foregroundStyle(AppColor.secondaryText)
                                    .lineLimit(1)
                                    .padding(.leading, 22)
                            }
                        }
                        .accessibilityElement(children: .combine)
                        .help(tip)
                    }
                }
                .padding(.top, 2)
            }
        }
        .controlSize(.small).padding(.horizontal, 32).padding(.top, 8).frame(maxWidth: 768)
    }
}

private struct GoalActions: View {
    let bot: Bot
    let goal: ChatGoal

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            GoalActionsBody(store: relay.store, bot: bot, goal: goal)
        }
    }
}

private struct GoalActionsBody: View {
    let store: AppStore
    let bot: Bot
    let goal: ChatGoal

    var body: some View {
        if goal.planApproval == "required" && goal.serverGoal != nil && bot.sampleProfile == nil {
            let approving = store.isApprovingGoal(goal.id)
            Button(approving ? "Approving…" : "Approve & Run") { store.approveGoal(in: bot) }
                .buttonStyle(.borderedProminent)
                .disabled(approving)
                .accessibilityLabel("Approve multi-bot goal plan")
        } else if goal.state == .waiting && bot.sampleProfile == nil {
            Button("Resume") {
                if goal.serverGoal == nil, store.openConversation !== bot { store.open(bot) }
                store.resumeGoal(in: bot)
            }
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
}

struct LongGoalWaitWarning: View {
    let bot: Bot
    let goal: ChatGoal
    let showsActions: Bool

    var body: some View {
        if bot.sampleProfile == nil, goal.state == .waiting, let since = goal.waitingSince {
            let now = Date.now
            if goal.hasLongWait(at: now) {
                warning
            } else {
                // Refresh once when the threshold passes, even if the workspace stays quiet.
                let warningDate = since.addingTimeInterval(ChatGoal.waitWarningInterval + 1)
                TimelineView(.explicit([now, warningDate])) { tick in
                    if goal.hasLongWait(at: tick.date) { warning }
                }.id(warningDate)
            }
        }
    }

    private var warning: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label("Goal has been waiting for over 2 hours.", systemImage: "clock")
                .font(.callout).foregroundStyle(AppColor.caution)
            if showsActions {
                HStack { GoalActions(bot: bot, goal: goal) }.controlSize(.small)
            }
        }
    }
}
