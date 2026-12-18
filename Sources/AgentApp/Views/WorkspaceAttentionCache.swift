import Combine
import Foundation
import SwiftUI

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

/// The Needs Attention snapshot, rebuilt only when one of its inputs changed. It watches each bot's and group's own
/// publishers (kept across rebuilds), their newest replies and delivery states, and the store itself, whose own state (dismissals,
/// prompts, running turns, saved requests) has no finer publisher. A change of a nested model publishes on this
/// cache, never on the store: the views that show attention observe it (`AttentionObserving`).
@MainActor final class WorkspaceAttentionCache: ObservableObject {
    private unowned let store: AppStore
    private struct AttentionPresenceStamp: Equatable {
        let server: HerdrServer
        let session: HerdrClient.AgentRef?
        let isActive: Bool
        init(_ presence: HerdrAgentPresence) {
            server = presence.server
            session = presence.session
            isActive = presence.isActive
        }
    }

    private var cached: WorkspaceAttentionSnapshot?
    private var cachedStoreSignature: Int?
    private var cachedPresence: [UUID: AttentionPresenceStamp] = [:]
    private var cachedReadiness: [UUID: HerdrAgentReadiness] = [:]
    private var cachedActiveCodingBots: Set<UUID> = []
    private var cachedPrompts: [UUID: HerdrPrompt] = [:]
    private var openCardsCache: [UUID: (revision: Int, minute: Int, sleeping: Bool, indexed: [OpenCard], cards: [OpenCard])] = [:]
    private var storeDirty = true
    private var inputs: [String: WorkspaceApprovalInbox] = [:]
    private var storeChanges: AnyCancellable?
    /// By bot or group id.
    private var watches: [UUID: Watch] = [:]
    private var notify: Task<Void, Never>?
    private(set) var builds = 0
    private(set) var invalidationGeneration = 0
    /// Every subscription made so far (tests: a rebuild makes none).
    private(set) var subscribed = 0
    private var cardIndexes: [UUID: OpenCardIndex] = [:]
    private var turnIndexes: [UUID: TurnIndex] = [:]
    /// Whether each open choice has closed (`ChoiceLifecycle`), and what it was read from.
    private var closedCards: [String: (stamp: String, closed: Bool)] = [:]

    /// What one bot or group publishes that the snapshot reads.
    private struct Watch {
        weak var owner: AnyObject?
        var always: [AnyCancellable] = []
        /// Only while the chat is shown.
        var shown: [AnyCancellable]?
        /// The newest reply's, while it is the newest.
        weak var reply: ChatMessage?
        var replySinks: [AnyCancellable] = []
        var replyDeliverySinks: [AnyCancellable] = []
        var deliverySinks: [ObjectIdentifier: [AnyCancellable]] = [:]
        var deliveryRevision: Int?
    }

    private struct TurnIndex {
        weak var owner: AnyObject?
        let revision: Int
        let rows: [ChatMessage]
    }

    /// Metadata a streaming reply rewrites on every tool or status event; the snapshot never reads it
    /// (a Working row reads its line live, `LiveWorkingLine`).
    nonisolated static let liveMetadata: Set<String> = ["status", TurnKey.agent, TurnKey.reconnecting, TurnKey.acceptedAt]

    init(store: AppStore) {
        self.store = store
        storeChanges = store.objectWillChange.sink { [weak self] in self?.storeDirty = true }
    }

    func markPollingDirty() {
        storeDirty = true
    }

    private func watch<P: Publisher>(_ publisher: P) -> AnyCancellable where P.Failure == Never {
        subscribed += 1
        return publisher.dropFirst().sink { [weak self] _ in self?.invalidate() }
    }

    /// Publishes on this cache once per run of changes, after the change (the publishers above fire before it).
    func invalidate() {
        cached = nil
        openCardsCache.removeAll(keepingCapacity: true)
        invalidationGeneration &+= 1
        guard notify == nil else { return }
        notify = Task { [weak self] in
            guard let self else { return }
            self.notify = nil
            self.objectWillChange.send()
        }
    }

    /// The newest reply's turn state; its text once it no longer streams. Token and tool progress are not watched.
    private func watchReply(_ rows: [ChatMessage], in watch: inout Watch) {
        let last = rows.last(where: { $0.role == .assistant })
        guard last !== watch.reply || (last != nil && watch.replySinks.isEmpty) else { return }
        if let previous = watch.reply, !watch.replyDeliverySinks.isEmpty {
            watch.deliverySinks[ObjectIdentifier(previous)] = watch.replyDeliverySinks
        }
        watch.reply = last
        watch.replySinks = []
        watch.replyDeliverySinks = []
        guard let last else { return }
        subscribed += 1
        let shared: [AnyCancellable]
        if let existing = watch.deliverySinks.removeValue(forKey: ObjectIdentifier(last)) {
            shared = existing
        } else {
            shared = [
                self.watch(last.$turnState),
                self.watch(last.$metadata.map { $0.filter { !Self.liveMetadata.contains($0.key) } }.removeDuplicates()),
                self.watch(last.$isStreaming)
            ]
        }
        watch.replyDeliverySinks = shared
        watch.replySinks = shared + [
            self.watch(last.$checkingSavedReply),
            last.$content.dropFirst().sink { [weak self, weak last] _ in
                if last?.isStreaming == false { self?.invalidate() }
            }
        ]
    }

    /// Keep confirmed failures discoverable after other replies arrive. Index on
    /// history changes, and observe only rows whose delivery can still change.
    private func deliveryRows(in chat: SidebarChat) -> TurnIndex {
        let owner: AnyObject, revision: Int, messages: [ChatMessage]
        switch chat {
        case .bot(let bot): (owner, revision, messages) = (bot, bot.historyRevision, bot.messages)
        case .group(let group): (owner, revision, messages) = (group, group.historyRevision, group.messages)
        }
        if let index = turnIndexes[chat.id], index.owner === owner, index.revision == revision { return index }
        let newest = messages.last { $0.role == .assistant }
        let rows = messages.reversed().filter {
            if $0.role == .assistant { return $0 === newest || $0.isStreaming || $0.turnState == .notSent }
            return $0.role == .user && ($0.metadata[SteerKey.steer] == "sent" || $0.failedSteerRecipient != nil)
        }
        let index = TurnIndex(owner: owner, revision: revision, rows: rows)
        turnIndexes[chat.id] = index
        return index
    }

    func turnAttentionRows(in chat: SidebarChat) -> [ChatMessage] {
        let rows = deliveryRows(in: chat).rows
        let newest = rows.first { $0.role == .assistant }
        return rows.filter { $0.isConfirmedSendFailure || ($0 === newest && $0.needsTurnAttention) }
    }

    private func watchDelivery(in chat: SidebarChat, watch: inout Watch) {
        let index = deliveryRows(in: chat)
        guard watch.deliveryRevision != index.revision else { return }
        watch.deliveryRevision = index.revision
        var sinks: [ObjectIdentifier: [AnyCancellable]] = [:]
        for row in index.rows where row !== watch.reply {
            let identity = ObjectIdentifier(row)
            sinks[identity] = watch.deliverySinks[identity] ?? [
                self.watch(row.$turnState), self.watch(row.$isStreaming),
                self.watch(row.$metadata.map { [$0[TurnKey.ambiguous], $0[TurnKey.why], $0[SteerKey.steer], $0[SteerKey.failedRecipient]] }
                    .removeDuplicates())
            ]
        }
        watch.deliverySinks = sinks
    }

    /// Subscribes to the chats new since the last build; keeps the rest.
    private func watchInputs() {
        var live: [UUID: Watch] = [:]
        for bot in store.bots {
            var watch = watches[bot.id].flatMap { $0.owner === bot ? $0 : nil } ?? Watch(owner: bot)
            if watch.always.isEmpty {
                watch.always = [self.watch(bot.$isHidden), self.watch(bot.$name), self.watch(bot.$canManageBots), self.watch(bot.$backend)]
            }
            if bot.isHidden {
                watch.shown = nil; watch.reply = nil; watch.replySinks = []; watch.replyDeliverySinks = []
                watch.deliverySinks = [:]; watch.deliveryRevision = nil
            } else {
                if watch.shown == nil {
                    watch.shown = [self.watch(bot.$messages), self.watch(bot.$goal), self.watch(bot.$sampleDecision),
                                   self.watch(bot.$sampleWalkthrough), self.watch(bot.$manualUnread), self.watch(bot.$unreadCount)]
                }
                watchReply(bot.messages, in: &watch)
                watchDelivery(in: .bot(bot), watch: &watch)
            }
            live[bot.id] = watch
        }
        for group in store.groups {
            var watch = watches[group.id].flatMap { $0.owner === group ? $0 : nil } ?? Watch(owner: group)
            if watch.always.isEmpty { watch.always = [self.watch(group.$isHidden)] }
            if group.isHidden {
                watch.shown = nil; watch.reply = nil; watch.replySinks = []; watch.replyDeliverySinks = []
                watch.deliverySinks = [:]; watch.deliveryRevision = nil
            } else {
                if watch.shown == nil {
                    watch.shown = [self.watch(group.$name), self.watch(group.$memberIDs), self.watch(group.$messages),
                                   self.watch(group.$manualUnread), self.watch(group.$unreadCount)]
                }
                watchReply(group.messages, in: &watch)
                watchDelivery(in: .group(group), watch: &watch)
            }
            live[group.id] = watch
        }
        watches = live
    }

    /// The cards in this chat that wait for the person, newest first. Cheap when nothing changed: see `OpenCardIndex`.
    /// A choice that no longer holds (`ChoiceLifecycle`) never counts.
    func openCards(in chat: SidebarChat) -> [OpenCard] {
        let revision: Int
        let sleeping: Bool
        switch chat {
        case .bot(let bot):
            revision = bot.historyRevision
            sleeping = store.isSleeping(bot)
        case .group(let group):
            revision = group.historyRevision
            sleeping = false
        }
        let minute = Int(store.now().timeIntervalSince1970 / 60)
        let index = cardIndexes[chat.id] ?? OpenCardIndex()
        cardIndexes[chat.id] = index
        let cards = indexedCards(in: chat, using: index)
        if let cached = openCardsCache[chat.id],
           cached.revision == revision,
           cached.minute == minute,
           cached.sleeping == sleeping,
           cached.indexed == cards,
           cards.allSatisfy({ !$0.kind.hasLifecycle || closedCards[$0.id]?.stamp == store.choiceCardStamp($0, in: chat, revision: revision, minute: minute, indexedMessage: index.message(for: $0.messageID)) }) {
            return cached.cards
        }
        let open = cards.filter { card in
            guard card.kind.hasLifecycle else { return true }
            // Read again only when the chat, the card's row, the bot's sleep or the minute changed.
            let stamp = store.choiceCardStamp(card, in: chat, revision: revision, minute: minute, indexedMessage: index.message(for: card.messageID))
            if let cached = closedCards[card.id], cached.stamp == stamp { return !cached.closed }
            let closed = store.choiceCardClosed(card, in: chat)
            closedCards[card.id] = (stamp, closed)
            return !closed
        }
        openCardsCache[chat.id] = (revision, minute, sleeping, cards, open)
        return open
    }

    private func indexedCards(in chat: SidebarChat, using index: OpenCardIndex? = nil) -> [OpenCard] {
        let index = index ?? cardIndexes[chat.id] ?? OpenCardIndex()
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

    private func storeSignature() -> Int {
        var hasher = Hasher()
        hasher.combine(store.lookupCaches.settingsGeneration)
        hasher.combine(store.bots.count)
        for bot in store.bots {
            hasher.combine(bot.id)
            hasher.combine(bot.isHidden)
            hasher.combine(bot.isReadOnlyArchive)
            hasher.combine(bot.isDemo)
            hasher.combine(bot.historyRevision)
            hasher.combine(bot.goal?.state.rawValue)
            hasher.combine(bot.goal?.objective)
            hasher.combine(bot.goal?.detail)
            hasher.combine(bot.sampleReview?.rawValue)
            hasher.combine(bot.unreadCount)
            hasher.combine(bot.manualUnread)
            hasher.combine(store.grokHistory.newestVisible(for: bot.id)?.dedupeKey)
        }
        hasher.combine(store.groups.count)
        for group in store.groups {
            hasher.combine(group.id)
            hasher.combine(group.isHidden)
            hasher.combine(group.historyRevision)
            hasher.combine(group.memberIDs)
            hasher.combine(group.unreadCount)
            hasher.combine(group.manualUnread)
            hasher.combine(store.grokHistory.newestVisible(for: group.id)?.dedupeKey)
        }
        hasher.combine(store.completedWorkspaceReviews.count)
        for review in store.completedWorkspaceReviews { hasher.combine(review.id) }
        hasher.combine(store.dismissedAttention.count)
        for key in store.dismissedAttention.keys.sorted() {
            hasher.combine(key)
            hasher.combine(store.dismissedAttention[key])
        }
        hasher.combine(store.runningTurns.count)
        for id in store.runningTurns.keys.sorted() {
            hasher.combine(id)
            hasher.combine(store.runningTurns[id]?.stopping == true)
        }
        hasher.combine(store.herdrStoppingBots.count)
        for id in store.herdrStoppingBots.sorted() { hasher.combine(id) }
        hasher.combine(store.turns.nextMessages.count)
        hasher.combine(store.applyingSleepOffers.count)
        for key in store.applyingSleepOffers.keys.sorted() { hasher.combine(key) }
        hasher.combine(store.herdrSettling.count)
        hasher.combine(store.resolvedEmailDraftKeys.count)
        for key in store.resolvedEmailDraftKeys.sorted() { hasher.combine(key) }
        return hasher.finalize()
    }

    func snapshot(_ inboxes: [String: WorkspaceApprovalInbox]) -> WorkspaceAttentionSnapshot {
        if let cached, inboxes == inputs, !storeDirty {
            return cached
        }
        let sig = storeSignature()
        let presenceStamps = store.herdrAgentPresence.mapValues(AttentionPresenceStamp.init)
        let activeCodingBots = store.activeCodingBotIDs()
        if let cached, inboxes == inputs,
           cachedStoreSignature == sig,
           cachedPresence == presenceStamps,
           cachedReadiness == store.herdrReadiness,
           cachedActiveCodingBots == activeCodingBots,
           cachedPrompts == store.herdrPrompts {
            storeDirty = false
            return cached
        }
        watchInputs()
        inputs = inboxes
        let live = Set(store.bots.map(\.id) + store.groups.map(\.id))
        cardIndexes = cardIndexes.filter { live.contains($0.key) }
        turnIndexes = turnIndexes.filter { live.contains($0.key) }
        openCardsCache = openCardsCache.filter { live.contains($0.key) }
        let result = WorkspaceAttentionSnapshot(store.workspaceActivity(inboxes: inboxes), store: store)
        cached = result
        cachedStoreSignature = sig
        cachedPresence = presenceStamps
        cachedReadiness = store.herdrReadiness
        cachedActiveCodingBots = activeCodingBots
        cachedPrompts = store.herdrPrompts
        storeDirty = false
        builds += 1
        return result
    }
}

/// Redraws `content` when the attention snapshot's inputs change. Those changes publish on the cache, not the store,
/// so a view that shows attention (a badge, a count, Needs Attention) reads it inside this.
struct AttentionObserving<Content: View>: View {
    @ObservedObject var cache: WorkspaceAttentionCache
    @ViewBuilder let content: () -> Content
    var body: some View { content() }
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
