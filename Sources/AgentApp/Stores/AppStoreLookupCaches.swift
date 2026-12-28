import AppKit
import Combine
import Foundation
import SwiftUI

/// Answers the store would otherwise recompute on every view body: each is kept with the facts it was read from and
/// thrown away when one of them changes. Any change to the app's settings (`UserDefaults`) in this process, and the
/// app becoming active again, start a new `settingsGeneration`, so a value read from the settings is never stale.
final class AppStoreLookupCaches: @unchecked Sendable {
    private let lock = NSLock()
    private var generation = 0
    private var observers: [NSObjectProtocol] = []

    init() {
        let names = [UserDefaults.didChangeNotification, NSApplication.didBecomeActiveNotification]
        observers = names.map { name in
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: nil) { [weak self] _ in self?.settingsChanged() }
        }
    }

    deinit { for observer in observers { NotificationCenter.default.removeObserver(observer) } }

    /// Bumped whenever any setting changes; values read from the settings are kept with the generation they saw.
    var settingsGeneration: Int { lock.withLock { generation } }

    func settingsChanged() { lock.withLock { generation &+= 1 } }

    // MARK: Requests waiting for the person (`pendingHerdrBots`)

    /// `reviews`: the bot's roles kept for review, compared whole (their `taken` and fields can change in place).
    struct PendingBots { let key: Int; let generation: Int; let reviews: [HerdrCreationProposal]; let value: [AppStore.PendingHerdrBot] }
    var pendingBots: [UUID: PendingBots] = [:]
    /// How often the requests were worked out rather than reused (tests read it).
    var pendingBotBuilds = 0

    // MARK: Servers (`herdrServers`, `herdrServer(for:)`)

    var serverList: (generation: Int, servers: [HerdrServer])?
    /// Each bot's saved server id (nil: none saved), with the generation it was read at.
    var botServers: [UUID: String?] = [:]
    var botServersGeneration = -1
    /// How often the list was parsed and a bot's server read from the settings (tests read them).
    var serverListBuilds = 0, botServerReads = 0

    func forgetServers() { serverList = nil; botServers = [:] }

    // MARK: Rows (`recentBot(holding:)`, `rowPosition(of:in:)`)

    /// Each recent row (the newest 40 of every bot's chat) and the first bot in `bots` holding it, kept with a hash of
    /// the bots in order and their history revisions. Holding the rows keeps their identities from being reused.
    var recentRows: (key: Int, bots: [ObjectIdentifier: Bot], rows: [ChatMessage])?
    /// Where each row of a chat last sits, kept with the chat and its history revision.
    var rowPositions: [ObjectIdentifier: (chat: any Conversation, revision: Int, positions: [ObjectIdentifier: Int])] = [:]
    /// How often the recent-row index and a chat's row positions were built (tests read them).
    var recentRowBuilds = 0, rowPositionBuilds = 0

    // MARK: Sidebar layout & menu bar summary

    var sidebarLayoutCache: (key: Int, organisation: SidebarOrganisation, layout: SidebarLayout)?
    var menuBarSummaryCache: (key: Int, helpers: [HerdrHelperParent: HerdrClient.Helpers], inboxes: [String: WorkspaceApprovalInbox], summary: MenuBarSummary)?

    // MARK: Retired servers & active coding agent bots

    var retiredServersCache: (generation: Int, value: HerdrRetiredServers)?
    var activeCodingBotsCache: (revision: Int, helpersWorking: Set<UUID>, unansweredDirect: Set<UUID>)?
    var retiredServersBuilds = 0
    var activeCodingBotsBuilds = 0

    // MARK: Server cards (`applyServerCards`)

    struct ServerCardSeenKey: Hashable {
        let messageID: UUID
        let key: String
    }

    struct ServerCardsSnapshot {
        let cards: [HerdrServerCard]
        let botRevisions: [UUID: Int]
        let groupRevisions: [UUID: Int]
        let seenKeys: [ServerCardSeenKey]
        var lastSeenUpdatedAt: TimeInterval
        let generation: Int
    }

    struct BotJournalIndex {
        let botRevision: Int
        let groupRevisions: [UUID: Int]
        let generation: Int
        let rows: [Int: (row: ChatMessage, journals: [Int])]
    }

    var serverCardsCache: [String: ServerCardsSnapshot] = [:]
    var serverBotJournalCache: [String: [UUID: BotJournalIndex]] = [:]
    /// In-memory freshness timestamps for server-reported choice cards so `applyServerCards` does not rewrite
    /// `row.metadata` (or trigger disk saves) hourly when no meaningful card state changed.
    var serverCardSeenAt: [ServerCardSeenKey: Date] = [:]
    var serverCardsGeneration = 0
    /// How often `applyServerCards` scanned bots/cards instead of returning early (tests read it).
    var serverCardsEvaluations = 0

    func invalidateServerCards() {
        serverCardsGeneration &+= 1
        serverCardsCache.removeAll(keepingCapacity: true)
        serverBotJournalCache.removeAll(keepingCapacity: true)
    }
}

/// Non-observable wrapper so leaf views (like transcript message rows) can call store helpers and actions
/// without subscribing to every `AppStore.objectWillChange` broadcast across the workspace.
@MainActor final class AppStoreRef: Equatable {
    unowned let store: AppStore
    init(_ store: AppStore) { self.store = store }
    nonisolated static func == (lhs: AppStoreRef, rhs: AppStoreRef) -> Bool { lhs === rhs }
}

/// Per-bot observable session usage so token/cost poll ticks only update the tiny usage badge
/// instead of broadcasting `AppStore.objectWillChange` across the entire workspace.
@MainActor final class BotUsageEntry: ObservableObject {
    @Published var usage: HerdrClient.SessionUsage?
    init(_ usage: HerdrClient.SessionUsage? = nil) { self.usage = usage }
}

@MainActor final class BotUsageBook {
    private var entries: [UUID: BotUsageEntry] = [:]

    func entry(for botID: UUID, current: HerdrClient.SessionUsage?) -> BotUsageEntry {
        if let existing = entries[botID] { return existing }
        let created = BotUsageEntry(current)
        entries[botID] = created
        return created
    }

    func sync(old: [UUID: HerdrAgentPresence], new: [UUID: HerdrAgentPresence]) {
        for (id, entry) in entries {
            let next = new[id]?.usage
            if old[id]?.usage != next || entry.usage != next {
                entry.usage = next
            }
        }
    }
}

/// Isolated focus trigger for chat composers so clearing `composerFocus = nil` after focus transfer
/// does not broadcast `AppStore.objectWillChange` across the entire workspace.
@MainActor final class ComposerFocusSignal: ObservableObject {
    @Published var target: UUID?
    private(set) var revision: UInt64 = 0
    let requests = PassthroughSubject<UUID, Never>()

    func request(_ id: UUID) {
        target = id
        revision &+= 1
        requests.send(id)
    }
}

extension EnvironmentValues {
    @Entry var appStoreRef: AppStoreRef? = nil
}
