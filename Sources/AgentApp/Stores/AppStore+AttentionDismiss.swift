import Foundation

/// One item in Needs Attention that the person can dismiss or hide. Its key is `"<scope>|<kind>|<item>"`: the
/// scope is the chat's id, or the server's id for CI failures and job results. A dismissed item shows again only
/// when a newer event happens: a different item id (a new message, failure or request), or an `eventDate` after
/// the dismissal.
struct AttentionMark: Hashable {
    enum Kind: String { case turn, prompt, goal, sample, approval, botRequest, model, sleep, card, ci, job, emailDraft }

    let scope: String
    let kind: Kind
    let item: String
    var eventDate: Date? = nil

    var key: String { "\(scope)|\(kind.rawValue)|\(item)" }

    /// Failed sends, CI failures and job results only report something and are dismissed. The rest wait for an
    /// answer, so Dismiss and Clear All hide them until they change.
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

    static func emailDraft(_ draft: HerdrEmailDraft.Pending, on server: HerdrServer) -> Self {
        Self(scope: server.id, kind: .emailDraft, item: "\(draft.session.keyComponent)#\(draft.message)#\(draft.revision)")
    }
}

struct AttentionClearResult: Equatable {
    let cleared: Int
    let remaining: Int
    /// CI failures whose review the server refused: they stay listed.
    var unreviewed = 0

    var summary: String {
        var parts = ["Cleared \(cleared)"]
        if unreviewed > 0 { parts.append("\(unreviewed) couldn’t be marked reviewed") }
        if remaining > 0 { parts.append("\(remaining) still " + (remaining == 1 ? "needs" : "need") + " an answer") }
        return parts.joined(separator: " · ")
    }
}

/// What one Clear All hid, so Undo can bring exactly that back.
struct AttentionClear: Identifiable {
    let id: UUID
    let marks: [AttentionMark]
    /// Each mark's dismissal before Clear All, if an older one was kept.
    let previous: [String: Date]
    let failures: [(server: HerdrServer, failure: HerdrClient.CIFailure)]
    let result: AttentionClearResult

    init(id: UUID = UUID(), marks: [AttentionMark], previous: [String: Date],
         failures: [(server: HerdrServer, failure: HerdrClient.CIFailure)], result: AttentionClearResult) {
        self.id = id; self.marks = marks; self.previous = previous; self.failures = failures; self.result = result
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
        for mark in marks {
            dismissedAttention[mark.key] = date
            dismissedAttentionOwners[mark.key] = UUID()
            pendingClearCIKeys.remove(mark.key)
        }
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

    /// The sidebar's Needs Attention count: every action in the visible rows, plus the CI failures and pending email drafts not dismissed.
    func attentionBadgeCount(inboxes: [String: WorkspaceApprovalInbox], readings: [String: WorkspaceAttentionReading]) -> Int {
        attentionCache.snapshot(inboxes).count
            + herdrServers.reduce(0) { $0 + pendingCI(on: $1, readings: readings).count + pendingEmailDrafts(on: $1, readings: readings).count }
    }

    /// The chat's items that Dismiss or Clear all may hide: a failed or incomplete send, even behind a prompt.
    func clearableMarks(in chat: SidebarChat, inboxes: [String: WorkspaceApprovalInbox]) -> [AttentionMark] {
        attentionCache.snapshot(inboxes).attention.first { $0.chat.id == chat.id }?.clearable ?? []
    }

    /// Hides the failure at once and marks it reviewed on its server, so it clears on every device. When the server
    /// refuses, the failure shows again with the reason (`ciReviewProblems`).
    func dismissCI(_ failure: HerdrClient.CIFailure, on server: HerdrServer) async throws {
        let mark = AttentionMark.ci(failure, on: server)
        let owner = UUID()
        ciReviewProblems[mark.key] = nil
        dismissedAttention[mark.key] = now()
        dismissedAttentionOwners[mark.key] = owner
        pendingClearCIKeys.remove(mark.key)
        inFlightCIReviewKeys.insert(mark.key)
        defer { inFlightCIReviewKeys.remove(mark.key) }
        save()
        do { try await markCIReviewed(failure, on: server) } catch {
            if dismissedAttentionOwners[mark.key] == owner {
                dismissedAttention[mark.key] = nil
                dismissedAttentionOwners[mark.key] = nil
                ciReviewProblems[mark.key] = error.localizedDescription
                save()
            }
            throw error
        }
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

    /// Clear All: dismisses failed sends, CI failures and job results, and hides until it changes everything else
    /// that waits for an answer. Approvals that a server waits on stay. CI failures are marked reviewed on their
    /// server only in `finishClearing`, once Undo is no longer offered.
    func clearAttention(inboxes: [String: WorkspaceApprovalInbox], readings: [String: WorkspaceAttentionReading]) -> AttentionClear {
        let clearID = UUID()
        let date = now()
        var marks: [AttentionMark] = []
        var previous: [String: Date] = [:]
        func hide(_ batch: [AttentionMark], pendingCI: Bool = false) {
            var fresh: [AttentionMark] = []
            for mark in batch where !marks.contains(mark) && !fresh.contains(mark) && !isDismissed(mark) {
                previous[mark.key] = dismissedAttention[mark.key]
                fresh.append(mark)
            }
            guard !fresh.isEmpty else { return }
            marks += fresh
            for mark in fresh {
                dismissedAttention[mark.key] = date
                dismissedAttentionOwners[mark.key] = clearID
                if pendingCI { pendingClearCIKeys.insert(mark.key) }
                else { pendingClearCIKeys.remove(mark.key) }
            }
        }
        let failures = herdrServers.flatMap { server in pendingCI(on: server, readings: readings).map { (server, $0) } }
        hide(failures.map { AttentionMark.ci($0.1, on: $0.0) }, pendingCI: true)
        // Hiding a row's first item can show the next one it held back (a goal behind a question).
        while true {
            let before = marks.count
            hide(attentionCache.snapshot(inboxes).attention.flatMap(hideableMarks))
            if marks.count == before { break }
        }
        if !marks.isEmpty { save() }
        let result = AttentionClearResult(cleared: marks.count, remaining: attentionBadgeCount(inboxes: inboxes, readings: readings))
        return AttentionClear(id: clearID, marks: marks, previous: previous, failures: failures, result: result)
    }

    /// Everything in the row but its approvals.
    private func hideableMarks(_ row: WorkspaceActivityItem) -> [AttentionMark] {
        var marks = row.clearable
        if let action = row.chatAction { marks.append(action) }
        marks += row.cards.map { AttentionMark.card($0, in: row.chat) }
        marks += row.creations.map { AttentionMark.botRequest($0, in: row.chat) }
        marks += row.sleeps.map { AttentionMark.sleep($0, in: row.chat) }
        marks += row.models.map { AttentionMark.model($0, in: row.chat) }
        return marks
    }

    /// Brings back exactly what `clear` still owns; dismissals from before it or superseded after it stay.
    func undoClear(_ clear: AttentionClear) {
        var changed = false
        for mark in clear.marks where dismissedAttentionOwners[mark.key] == clear.id {
            dismissedAttention[mark.key] = clear.previous[mark.key]
            dismissedAttentionOwners[mark.key] = nil
            pendingClearCIKeys.remove(mark.key)
            changed = true
        }
        if changed { save() }
    }

    /// Marks the cleared CI failures reviewed on their servers only while still owned by `clear` (checking ownership
    /// before and after each suspension). Returns how many the server refused: they show again with the reason.
    func finishClearing(_ clear: AttentionClear) async -> Int {
        var unreviewed = 0
        for (server, failure) in clear.failures {
            let mark = AttentionMark.ci(failure, on: server)
            guard dismissedAttentionOwners[mark.key] == clear.id, isDismissed(mark) else { continue }
            ciReviewProblems[mark.key] = nil
            inFlightCIReviewKeys.insert(mark.key)
            defer { inFlightCIReviewKeys.remove(mark.key) }
            do {
                try await markCIReviewed(failure, on: server)
                if dismissedAttentionOwners[mark.key] == clear.id {
                    pendingClearCIKeys.remove(mark.key)
                    save()
                }
            } catch {
                if dismissedAttentionOwners[mark.key] == clear.id {
                    unreviewed += 1
                    dismissedAttention[mark.key] = nil
                    dismissedAttentionOwners[mark.key] = nil
                    pendingClearCIKeys.remove(mark.key)
                    ciReviewProblems[mark.key] = error.localizedDescription
                    save()
                }
            }
        }
        return unreviewed
    }
}
