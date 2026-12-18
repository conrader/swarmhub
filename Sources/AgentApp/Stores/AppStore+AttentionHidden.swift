import Foundation

/// An item that is still there but that the person dismissed or hid in Needs Attention.
struct HiddenAttentionItem: Identifiable, Equatable {
    let mark: AttentionMark
    /// The chat's name, or the server's for a CI failure.
    let place: String
    let label: String
    var id: String { mark.key }
}

extension AppStore {
    /// Every hidden item that still exists, so the person can show it again.
    func hiddenAttention(inboxes: [String: WorkspaceApprovalInbox], readings: [String: WorkspaceAttentionReading]) -> [HiddenAttentionItem] {
        var found: [HiddenAttentionItem] = []
        let chats = bots.filter { !$0.isHidden }.map(SidebarChat.bot) + groups.filter { !$0.isHidden }.map(SidebarChat.group)
        for chat in chats {
            func add(_ mark: AttentionMark, _ label: String) {
                if isDismissed(mark) { found.append(HiddenAttentionItem(mark: mark, place: chat.displayName, label: label)) }
            }
            switch chat {
            case .bot(let bot):
                if let sample = bot.pendingSampleReview { add(.sample(sample, in: chat), sample.title) }
                if let prompt = herdrPrompts[bot.id] { add(.prompt(prompt, of: bot, in: chat), prompt.title) }
                if let goal = bot.goal, goal.state == .waiting { add(.goal(goal, in: chat), "Goal waiting · " + goal.objective) }
                for proposal in pendingHerdrBots(for: bot) { add(.botRequest(proposal, in: chat), "Bot request") }
                for pending in pendingHerdrModels(for: bot) { add(.model(pending, in: chat), "Model change") }
                for pending in pendingHerdrSleepRequests(for: bot) {
                    add(.sleep(pending, in: chat), pending.request.sleeping ? "Sleep suggestion" : "Wake suggestion")
                }
            case .group(let group):
                for member in members(of: group) {
                    if let prompt = herdrPrompt(for: member, in: group) { add(.prompt(prompt, of: member, in: chat), "\(member.name) · \(prompt.title)") }
                }
            }
            for row in attentionCache.turnAttentionRows(in: chat) {
                add(.turn(row, in: chat), row.turnAttentionDetail)
            }
            for review in workspaceReviews(in: chat, inboxes: inboxes) where !completedWorkspaceReviews.contains(where: { $0.refers(to: review) }) {
                add(.approval(review, in: chat), "Review " + HerdrClient.Approval.visible(review.request.tool))
            }
            for card in attentionCache.openCards(in: chat) { add(.card(card, in: chat), card.label + " · " + card.title) }
        }
        for server in herdrServers {
            guard let reading = readings[server.id], reading.server == server else { continue }
            for failure in reading.failures where isDismissed(.ci(failure, on: server)) {
                found.append(HiddenAttentionItem(mark: .ci(failure, on: server), place: server.name,
                                                 label: "Failed check · " + failure.pullRequest.replacingOccurrences(of: "https://github.com/", with: "")))
            }
            for draft in reading.emailDrafts where draft.state.isActionable && isDismissed(.emailDraft(draft, on: server)) {
                let subject = draft.subject.isEmpty ? "Untitled email draft" : draft.subject
                found.append(HiddenAttentionItem(mark: .emailDraft(draft, on: server), place: draft.botName,
                                                 label: "Email draft · " + subject))
            }
        }
        return found
    }

    /// Lists a hidden item in Needs Attention again.
    func showAgain(_ mark: AttentionMark) {
        guard !inFlightCIReviewKeys.contains(mark.key) else { return }
        dismissedAttentionOwners[mark.key] = nil
        pendingClearCIKeys.remove(mark.key)
        guard dismissedAttention.removeValue(forKey: mark.key) != nil else { return }
        save()
    }
}
