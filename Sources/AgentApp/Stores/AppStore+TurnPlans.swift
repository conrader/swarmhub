import Foundation

/// The bots' plans: the one going on is shown above the message field, a finished one stays with its answer.
/// The workspace decides which it is; the Mac only shows it.
extension AppStore {
    nonisolated static let turnPlanKey = "turnPlan"
    private static let planReadPause: ClosedRange<Double> = 1...10
    private static let planReadAttempts = 6

    /// The plan of each bot's current work, keyed by `bot.id`. At most one per chat.
    /// Stored in `herdrPolling`, so a step invalidates only the views of its bot.
    var livePlans: [UUID: TurnPlan] {
        get { herdrPolling.livePlans }
        set { herdrPolling.setLivePlans(newValue) }
    }

    /// One finished step of the plan is one hop. Without a plan a finished tool call is (`toolFinished`).
    private func hop(_ botID: UUID, times: Int) { for _ in 0..<times { AvatarReactions.shared.stepFinished(botID) } }

    func toolFinished(botID: UUID) { if livePlans[botID] == nil, liveSteps[botID] == nil { hop(botID, times: 1) } }

    /// The steps of a workspace that does not know plans yet.
    func showLiveSteps(_ steps: [HerdrTodoStep], botID: UUID) {
        if livePlans[botID] == nil, let plan = TurnPlan(steps) { hop(botID, times: plan.finished(since: liveSteps[botID].flatMap { TurnPlan($0) })) }
        liveSteps[botID] = steps
    }

    /// What the stream of a turn says about the plan. `over`: the plan ended just now, so it belongs to the answer
    /// being shown; without it the workspace only has no plan, as at the start of another turn.
    func showLivePlan(_ plan: TurnPlan?, over: Bool, botID: UUID) {
        if let plan, plan.isShownLive {
            if livePlans[botID] != plan {
                hop(botID, times: plan.finished(since: livePlans[botID]))
                livePlans[botID] = plan
            }
            return
        }
        guard let last = livePlans[botID] else { return }
        if over, !last.isWaiting, let bot = bots.first(where: { $0.id == botID }),
           let answer = bot.messages.last(where: { $0.role == .assistant }) {
            // Shown at once; the saved history says the same a moment later (`keepPlans`).
            answer.metadata[Self.turnPlanKey] = last.ended().stored
        }
        livePlans.removeValue(forKey: botID)
        if liveSteps[botID] != nil { liveSteps.removeValue(forKey: botID) }
    }

    /// After a turn: a plan that is over moves to its answer, one that waits for a helper stays until the workspace
    /// says otherwise. No stream follows the bot between turns, so this reads the workspace now and then.
    func settleLivePlan(of bot: Bot) {
        guard livePlans[bot.id] != nil, livePlanTasks[bot.id] == nil else { return }
        let botID = bot.id
        livePlanTasks[botID] = Task { [weak self, weak bot] in
            defer { self?.livePlanTasks.removeValue(forKey: botID) }
            var pause = Self.planReadPause.lowerBound
            var missed = 0
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(pause))
                pause = min(pause * 2, Self.planReadPause.upperBound)
                // A new turn brings its own stream, and its end comes back here.
                guard let self, let bot, self.bots.contains(where: { $0 === bot }),
                      self.livePlans[botID] != nil, self.isIdle(bot) else { return }
                if self.botLatestSessions[botID] == nil { await self.reconcileBotJournal(for: bot, force: true) }
                switch await self.readLivePlan(of: bot) {
                case .plan(let plan):
                    missed = 0
                    if self.isIdle(bot) { self.showLivePlan(plan, over: false, botID: botID) }
                case .over:
                    await self.reconcileBotJournal(for: bot, force: true)
                    if self.isIdle(bot) { self.showLivePlan(nil, over: false, botID: botID) }
                    return
                case .unreached:
                    // A ring must not turn for work nobody can confirm.
                    missed += 1
                    if missed >= Self.planReadAttempts {
                        self.showLivePlan(nil, over: false, botID: botID)
                        return
                    }
                }
            }
        }
    }

    private enum LivePlanRead { case plan(TurnPlan), over, unreached }

    private func readLivePlan(of bot: Bot) async -> LivePlanRead {
        guard let session = botLatestSessions[bot.id],
              let client = try? herdrClient(for: herdrServer(for: bot)),
              let seen = try? await client.preview(core: session.core, address: session.address, createdMs: session.createdMs) else {
            return .unreached
        }
        guard let plan = seen.plan, plan.isShownLive else { return .over }
        return .plan(plan)
    }

    /// Gives every message of this part of the history the plan the workspace keeps with it, and no other.
    static func keepPlans(from items: [HerdrClient.Item], in messages: [ChatMessage], serverID: String) -> Bool {
        var answers: [String: String?] = [:]
        var tasks: [String: String?] = [:]
        for item in items {
            let plan = item.plan.flatMap { $0.isEnded && !$0.isEmpty ? $0.stored : nil }
            switch item.kind {
            case "reply": answers["\(serverID):\(item.id)"] = .some(plan)
            case "task": tasks[herdrTaskIDValue(serverID: serverID, taskID: item.id)] = .some(plan)
            default: break
            }
        }
        var changed = false
        for message in messages {
            let kept: String?? = if message.role == .assistant {
                message.metadata["herdrJournal"].flatMap { answers[$0] }
            } else {
                message.metadata[herdrTaskIDKey].flatMap { tasks[$0] }
            }
            guard let plan = kept, message.metadata[turnPlanKey] != plan else { continue }
            message.metadata[turnPlanKey] = plan
            changed = true
        }
        return changed
    }
}

extension ChatMessage {
    /// The finished plan of the work this message answers, or of a task that ended without an answer.
    var turnPlan: TurnPlan? { TurnPlan(stored: metadata[AppStore.turnPlanKey]) }
}
