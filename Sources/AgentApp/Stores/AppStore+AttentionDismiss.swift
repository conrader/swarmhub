import Foundation

/// One item in Needs Attention that the person can dismiss or hide. Its key is `"<scope>|<kind>|<item>"`: the
/// scope is the chat's id, or the server's id for CI failures and job results. A dismissed item shows again only
/// when a newer event happens: a different item id (a new message, failure or request), or an `eventDate` after
/// the dismissal.
struct AttentionMark: Hashable {
    enum Kind: String { case turn, prompt, goal, sample, approval, botRequest, model, sleep, card, ci, job }

    let scope: String
    let kind: Kind
    let item: String
    var eventDate: Date? = nil

    var key: String { "\(scope)|\(kind.rawValue)|\(item)" }

    /// Failed sends, CI failures and job results only report something. The rest wait for an answer, so
    /// Clear all leaves them and only "Hide until it changes" hides them.
    var clearable: Bool { kind == .turn || kind == .ci || kind == .job }

    static func turn(_ message: ChatMessage, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .turn, item: message.id.uuidString)
    }

    static func prompt(_ prompt: HerdrPrompt, of bot: Bot, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .prompt, item: bot.id.uuidString, eventDate: prompt.since)
    }

    static func goal(_ goal: ChatGoal, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .goal, item: goal.id.uuidString, eventDate: goal.waitingSince)
    }

    static func sample(_ review: SampleReview, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .sample, item: review.rawValue)
    }

    static func approval(_ review: WorkspaceReview, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .approval, item: review.id)
    }

    static func botRequest(_ proposal: HerdrCreationProposal, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .botRequest, item: proposal.id)
    }

    static func model(_ pending: AppStore.PendingHerdrModel, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .model, item: pending.id)
    }

    static func sleep(_ pending: AppStore.PendingHerdrSleep, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .sleep, item: pending.id)
    }

    static func card(_ card: OpenCard, in chat: SidebarChat) -> Self {
        Self(scope: chat.id.uuidString, kind: .card, item: "\(card.messageID.uuidString)#\(card.key)")
    }

    static func ci(_ failure: HerdrClient.CIFailure, on server: HerdrServer) -> Self {
        Self(scope: server.id, kind: .ci, item: String(failure.id))
    }

    static func job(_ job: HerdrClient.JobCompletion, on server: HerdrServer) -> Self {
        Self(scope: server.id, kind: .job, item: job.id)
    }
}

struct AttentionClearResult: Equatable {
    let cleared: Int
    let remaining: Int

    var summary: String {
        let head = "Cleared \(cleared)"
        guard remaining > 0 else { return head }
        return head + " · \(remaining) still " + (remaining == 1 ? "needs" : "need") + " an answer"
    }
}

extension AppStore {
    static let attentionDismissalLifetime: TimeInterval = 30 * 86_400

    /// True while the item was dismissed and nothing newer happened since: no event, or one at or before the dismissal.
    func isDismissed(key: String, eventDate: Date?) -> Bool {
        guard let dismissedAt = dismissedAttention[key] else { return false }
        guard let eventDate else { return true }
        return eventDate <= dismissedAt
    }

    func isDismissed(_ mark: AttentionMark) -> Bool { isDismissed(key: mark.key, eventDate: mark.eventDate) }

    func dismiss(_ mark: AttentionMark) { dismiss([mark]) }

    func dismiss(_ marks: [AttentionMark]) {
        guard !marks.isEmpty else { return }
        let date = now()
        for mark in marks { dismissedAttention[mark.key] = date }
        save()
    }

    /// Dismissals older than 30 days: their item has long changed or gone.
    func prunedAttentionDismissals(_ entries: [String: Date]) -> [String: Date] {
        let cutoff = now().addingTimeInterval(-Self.attentionDismissalLifetime)
        return entries.filter { $0.value > cutoff }
    }

    /// Clears the unread dot and count, as opening the chat does, without opening it.
    func markRead(_ chat: SidebarChat) {
        switch chat {
        case .bot(let bot):
            guard bot.isUnread else { return }
            bot.unreadCount = 0; bot.manualUnread = false
        case .group(let group):
            guard group.isUnread else { return }
            group.unreadCount = 0; group.manualUnread = false
        }
        objectWillChange.send()
        save()
    }

    /// The sidebar's Needs Attention count: every action in the visible rows, plus the CI failures not dismissed.
    func attentionBadgeCount(inboxes: [String: WorkspaceApprovalInbox], readings: [String: WorkspaceAttentionReading]) -> Int {
        attentionCache.snapshot(inboxes).count + herdrServers.reduce(0) { $0 + pendingCI(on: $1, readings: readings).count }
    }

    /// The chat's items that Dismiss or Clear all may hide: a failed or incomplete send.
    func clearableMarks(in chat: SidebarChat, inboxes: [String: WorkspaceApprovalInbox]) -> [AttentionMark] {
        attentionCache.snapshot(inboxes).attention.first { $0.chat.id == chat.id }?.chatAction.map { $0.clearable ? [$0] : [] } ?? []
    }

    /// Persists the dismissal, then marks the failure reviewed on its server so it clears on every device.
    func dismissCI(_ failure: HerdrClient.CIFailure, on server: HerdrServer) async throws {
        dismiss(.ci(failure, on: server))
        try await markCIReviewed(failure, on: server)
    }

    private func markCIReviewed(_ failure: HerdrClient.CIFailure, on server: HerdrServer) async throws {
        struct Receipt: Decodable { let reviewed: Bool }
        let receipt: Receipt = try await herdrClient(for: server).post("/api/attention/ci/\(failure.id)/review", [:])
        if !receipt.reviewed { throw BackendError.unavailable("The workspace could not confirm this review.") }
    }

    func visibleCompletions(on server: HerdrServer, readings: [String: WorkspaceAttentionReading]) -> [HerdrClient.JobCompletion] {
        guard let reading = readings[server.id], reading.server == server else { return [] }
        return reading.completions.filter { !isDismissed(.job($0, on: server)) }
    }

    /// Clears every failed send and CI failure. Requests that wait for an answer stay.
    func clearAttention(inboxes: [String: WorkspaceApprovalInbox], readings: [String: WorkspaceAttentionReading]) async -> AttentionClearResult {
        let marks = attentionCache.snapshot(inboxes).attention.compactMap(\.chatAction).filter(\.clearable)
        let failures = herdrServers.flatMap { server in pendingCI(on: server, readings: readings).map { (server, $0) } }
        dismiss(marks + failures.map { AttentionMark.ci($0.1, on: $0.0) })
        for (server, failure) in failures { try? await markCIReviewed(failure, on: server) }
        return AttentionClearResult(cleared: marks.count + failures.count, remaining: attentionBadgeCount(inboxes: inboxes, readings: readings))
    }
}
