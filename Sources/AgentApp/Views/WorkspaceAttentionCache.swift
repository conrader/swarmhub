import Combine
import Foundation

struct WorkspaceAttentionSnapshot {
    let activity: [WorkspaceActivityItem]
    let attention: [WorkspaceActivityItem]
    let count: Int

    let samples: [Bot]
    let restoreManagers: [Bot]

    @MainActor init(_ rows: [WorkspaceActivityItem], store: AppStore) {
        activity = rows
        attention = rows.filter { $0.section == .attention }
        count = attention.reduce(0) { $0 + $1.actionCount }
        samples = SampleReview.allCases.flatMap { review in store.bots.filter { !$0.isHidden && $0.sampleReview == review && !store.isDismissed(.sample(review, in: .bot($0))) } }
        let pendingIDs = Set(attention.map(\.id))
        restoreManagers = store.bots.filter { bot in
            !bot.isHidden && !pendingIDs.contains(bot.id) && store.herdrSleepRecords(for: bot).contains(where: \.fromInbox)
        }
    }
}

@MainActor final class WorkspaceAttentionCache {
    private unowned let store: AppStore
    private var cached: WorkspaceAttentionSnapshot?
    private var inputs: [String: WorkspaceApprovalInbox] = [:]
    private var storeChanges: AnyCancellable?
    private var observations: [AnyCancellable] = []
    private var notify: Task<Void, Never>?
    private(set) var builds = 0
    private var cardIndexes: [UUID: OpenCardIndex] = [:]
    /// Whether each open choice has closed (`ChoiceLifecycle`), and what it was read from.
    private var closedCards: [String: (stamp: String, closed: Bool)] = [:]

    init(store: AppStore) {
        self.store = store
        storeChanges = store.objectWillChange.sink { [weak self] in self?.cached = nil }
    }

    /// Nested models publish independently. Watch the inputs to activity, excluding
    /// token and tool-progress notifications from the conversation's general publisher.
    private func observe<P: Publisher>(_ publisher: P) where P.Failure == Never {
        observations.append(publisher.dropFirst().sink { [weak self] _ in
            self?.invalidate()
        })
    }

    private func invalidate() {
        cached = nil
        guard notify == nil else { return }
        notify = Task { [weak self] in
            guard let self else { return }
            self.notify = nil
            self.store.objectWillChange.send()
        }
    }

    private func observeMessages(_ rows: [ChatMessage]) {
        guard let last = rows.last(where: { $0.role == .assistant }) else { return }
        observe(last.$turnState)
        observe(last.$metadata)
        observe(last.$isStreaming)
        observe(last.$checkingSavedReply)
        observations.append(last.$content.dropFirst().sink { [weak self, weak last] _ in
            if last?.isStreaming == false { self?.invalidate() }
        })
    }

    /// The cards in this chat that wait for the person, newest first. Cheap when nothing changed: see `OpenCardIndex`.
    /// A choice that no longer holds (`ChoiceLifecycle`) never counts.
    func openCards(in chat: SidebarChat) -> [OpenCard] {
        let revision: Int
        switch chat {
        case .bot(let bot): revision = bot.historyRevision
        case .group(let group): revision = group.historyRevision
        }
        let minute = Int(store.now().timeIntervalSince1970 / 60)
        return indexedCards(in: chat).filter { card in
            guard card.kind.isChoice else { return true }
            // Read again only when the chat, the card's row, the bot's sleep or the minute changed.
            let stamp = store.choiceCardStamp(card, in: chat, revision: revision, minute: minute)
            if let cached = closedCards[card.id], cached.stamp == stamp { return !cached.closed }
            let closed = store.choiceCardClosed(card, in: chat)
            closedCards[card.id] = (stamp, closed)
            return !closed
        }
    }

    private func indexedCards(in chat: SidebarChat) -> [OpenCard] {
        let index = cardIndexes[chat.id] ?? OpenCardIndex()
        cardIndexes[chat.id] = index
        switch chat {
        case .bot(let bot):
            // Sample bots show their walkthrough's review instead (`SampleReview`).
            guard !bot.isReadOnlyArchive, !bot.isDemo else { return [] }
            return index.cards(in: bot.messages, revision: bot.historyRevision)
        case .group(let group):
            let members = Set(group.memberIDs)
            return index.cards(in: group.messages, revision: group.historyRevision).filter { card in
                card.authorID.map(members.contains) == true
                    && store.bots.first { $0.id == card.authorID }.map { !$0.isReadOnlyArchive && !$0.isDemo } == true
            }
        }
    }

    /// Rows parsed by every chat's index so far.
    var parsedRows: Int { cardIndexes.values.reduce(0) { $0 + $1.parsed } }

    func snapshot(_ inboxes: [String: WorkspaceApprovalInbox]) -> WorkspaceAttentionSnapshot {
        if let cached, inboxes == inputs { return cached }
        observations.removeAll(keepingCapacity: true)
        for bot in store.bots {
            observe(bot.$isHidden)
            observe(bot.$name)
            observe(bot.$canManageBots)
            observe(bot.$backend)
            guard !bot.isHidden else { continue }
            observe(bot.$messages)
            observe(bot.$goal)
            observe(bot.$sampleDecision)
            observe(bot.$sampleWalkthrough)
            observe(bot.$manualUnread)
            observe(bot.$unreadCount)
            observeMessages(bot.messages)
        }
        for group in store.groups {
            observe(group.$isHidden)
            guard !group.isHidden else { continue }
            observe(group.$name)
            observe(group.$memberIDs)
            observe(group.$messages)
            observe(group.$manualUnread)
            observe(group.$unreadCount)
            observeMessages(group.messages)
        }
        inputs = inboxes
        let live = Set(store.bots.map(\.id) + store.groups.map(\.id))
        cardIndexes = cardIndexes.filter { live.contains($0.key) }
        let result = WorkspaceAttentionSnapshot(store.workspaceActivity(inboxes: inboxes), store: store)
        cached = result
        builds += 1
        return result
    }
}

extension AppStore {
    func pendingCI(on server: HerdrServer, readings: [String: WorkspaceAttentionReading]) -> [HerdrClient.CIFailure] {
        guard let reading = readings[server.id], reading.server == server else { return [] }
        return reading.failures.filter { !isDismissed(.ci($0, on: server)) }
    }

    /// Forgets dismissals of CI failures the server no longer reports.
    func reconcileCI(_ reading: WorkspaceAttentionReading) {
        guard !reading.unavailable else { return }
        let prefix = "\(reading.server.id)|\(AttentionMark.Kind.ci.rawValue)|"
        let live = Set(reading.failures.map { AttentionMark.ci($0, on: reading.server).key })
        let gone = dismissedAttention.keys.filter { $0.hasPrefix(prefix) && !live.contains($0) }
        guard !gone.isEmpty else { return }
        for key in gone { dismissedAttention[key] = nil }
        save()
    }
}
