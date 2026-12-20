import Foundation

// store.json as plain values (audit #1). Taking one on the main actor copies fields (strings and arrays are
// copy-on-write) and reuses each unchanged message's cached snapshot (`ChatMessage.saved`), so the slow part,
// encoding and writing, can run on `StoreWriter`'s queue. The classes encode through these types, so there is one
// encoding: a field that is saved is added here, and its didSet drops `ChatMessage.savedCache`.
// `@unchecked Sendable`: every field is an immutable value (no mutable class reference is captured).

private final class MessageSnapshotCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var next: UInt64 = 1
    func take() -> UInt64 {
        lock.lock()
        defer { lock.unlock() }
        let value = next
        next &+= 1
        return value
    }
}

private let messageSnapshotCounter = MessageSnapshotCounter()

extension ChatMessage {
    /// A class, so a cached snapshot is shared by reference: the copy before a save costs one retain per row.
    final class Saved: Encodable, @unchecked Sendable {
        /// Unique monotonic identity for dirty tracking (not encoded in JSON).
        let snapshotID: UInt64
        let id: UUID; let role: MessageRole; let content: String; let createdAt: Date; let presentation: MessagePresentation
        let continuedAt: Date?; let metadata: [String: String]; let reactions: [String]; let replyToID: UUID?
        let attachments: [ChatAttachment]; let authorID: UUID?; let turnState: TurnState?; let activity: ToolActivity?
        let commandReview: HerdrClient.Approval.Reviewer?; let deliveryReceipt: HerdrDeliveryReceipt?
        let publishedResults: HerdrReplyResults?; let runSummary: RunSummary?

        init(_ m: ChatMessage) {
            snapshotID = messageSnapshotCounter.take()
            id = m.id; role = m.role; createdAt = m.createdAt; presentation = m.presentation
            content = m.role == .user ? HerdrVault.historyContent(m.content) : m.content
            var fields = m.metadata
            if m.role == .user {
                for key in [ChoiceReply.quoteKey, GoalKey.request, QuickAckKey.sentence] {
                    if let text = fields[key] { fields[key] = HerdrVault.historyContent(text) }
                }
            }
            continuedAt = m.continuedAt; metadata = fields; reactions = m.reactions; replyToID = m.replyToID
            attachments = m.attachments; authorID = m.authorID; turnState = m.turnState; activity = m.activity
            commandReview = m.commandReview; deliveryReceipt = m.deliveryReceipt
            publishedResults = m.publishedResults; runSummary = m.runSummary
        }

        func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: ChatMessage.CodingKeys.self); try c.encode(id, forKey: .id); try c.encode(role, forKey: .role)
            try c.encode(content, forKey: .content); try c.encode(createdAt, forKey: .createdAt); try c.encode(presentation, forKey: .presentation)
            try c.encodeIfPresent(continuedAt, forKey: .continuedAt)
            try c.encode(metadata, forKey: .metadata)
            try c.encode(reactions, forKey: .reactions); try c.encodeIfPresent(replyToID, forKey: .replyToID)
            if !attachments.isEmpty { try c.encode(attachments, forKey: .attachments) }
            try c.encodeIfPresent(authorID, forKey: .authorID); try c.encodeIfPresent(turnState, forKey: .turnState)
            try c.encodeIfPresent(activity, forKey: .activity)
            try c.encodeIfPresent(commandReview, forKey: .commandReview)
            try c.encodeIfPresent(deliveryReceipt, forKey: .deliveryReceipt)
            try c.encodeIfPresent(publishedResults, forKey: .publishedResults)
            try c.encodeIfPresent(runSummary, forKey: .runSummary)
        }
    }
}

extension Bot {
    struct Saved: Encodable, @unchecked Sendable {
        let id: UUID; let name: String; let title: String; let herdrAgentName: String; let botDescription: String
        let persona: String; let backend: BackendKind; let avatarName: BotAvatarName; let unreadCount: Int; let createdAt: Date
        let messages: [ChatMessage.Saved]; let isHidden: Bool; let notificationsEnabled: Bool; let sessionID: String?
        let isDemo: Bool; let accentColor: String?; let grokSourceID: String?; let grokHistoryCount: Int
        let archivedMembers: [String]?; let manualUnread: Bool; let avatarMark: AvatarMark?; let documentReadOnly: Bool
        let sessionCapCents: Int?; let requiresToolReview: Bool?; let pendingRoleReviews: [HerdrCreationProposal]
        let reviewedRole: HerdrClient.BotAgentSettings.ReviewedRole?
        let promotedHelper: PromotedHelper?; let goal: ChatGoal?; let retiredBackend: String?
        let offersReleaseNotesExample: Bool; let sampleRole: SampleWorkspace.Role?; let sampleModel: String?
        let sampleWalkthrough: SampleWalkthrough.Position?; let sampleDecision: String?; let canManageBots: Bool

        /// `fresh`: ignore the messages' cached snapshots (tests compare the two).
        init(_ b: Bot, fresh: Bool = false) {
            id = b.id; name = b.name; title = Bot.cleanedTitle(b.title); herdrAgentName = b.herdrAgentName; botDescription = b.botDescription
            persona = b.persona; backend = b.backend; avatarName = b.avatarName; unreadCount = b.unreadCount; createdAt = b.createdAt
            messages = fresh ? b.messages.map(ChatMessage.Saved.init) : b.messages.map(\.saved); isHidden = b.isHidden; notificationsEnabled = b.notificationsEnabled
            sessionID = b.sessionID; isDemo = b.isDemo; accentColor = b.accentColor; grokSourceID = b.grokSourceID
            grokHistoryCount = b.grokHistoryCount; archivedMembers = b.archivedMembers; manualUnread = b.manualUnread
            avatarMark = b.avatarMark; documentReadOnly = b.documentReadOnly; sessionCapCents = b.sessionCapCents
            reviewedRole = b.reviewedRole
            requiresToolReview = b.requiresToolReview; pendingRoleReviews = b.pendingRoleReviews; promotedHelper = b.promotedHelper
            goal = b.goal; retiredBackend = b.retiredBackend; offersReleaseNotesExample = b.offersReleaseNotesExample
            sampleRole = b.sampleRole; sampleModel = b.sampleModel; sampleWalkthrough = b.sampleWalkthrough
            sampleDecision = b.sampleDecision?.rawValue; canManageBots = b.canManageBots
        }

        private init(copying other: Bot.Saved, messages: [ChatMessage.Saved]) {
            id = other.id; name = other.name; title = other.title; herdrAgentName = other.herdrAgentName; botDescription = other.botDescription
            persona = other.persona; backend = other.backend; avatarName = other.avatarName; unreadCount = other.unreadCount; createdAt = other.createdAt
            self.messages = messages; isHidden = other.isHidden; notificationsEnabled = other.notificationsEnabled
            sessionID = other.sessionID; isDemo = other.isDemo; accentColor = other.accentColor; grokSourceID = other.grokSourceID
            grokHistoryCount = other.grokHistoryCount; archivedMembers = other.archivedMembers; manualUnread = other.manualUnread
            avatarMark = other.avatarMark; documentReadOnly = other.documentReadOnly; sessionCapCents = other.sessionCapCents
            reviewedRole = other.reviewedRole
            requiresToolReview = other.requiresToolReview; pendingRoleReviews = other.pendingRoleReviews; promotedHelper = other.promotedHelper
            goal = other.goal; retiredBackend = other.retiredBackend; offersReleaseNotesExample = other.offersReleaseNotesExample
            sampleRole = other.sampleRole; sampleModel = other.sampleModel; sampleWalkthrough = other.sampleWalkthrough
            sampleDecision = other.sampleDecision; canManageBots = other.canManageBots
        }

        /// Copy without inline messages, for lean `store.json` when messages live in `bots/<id>.json`.
        func withoutMessages() -> Bot.Saved {
            messages.isEmpty ? self : Bot.Saved(copying: self, messages: [])
        }

        /// Encoded JSON bytes for this bot's standalone `bots/<id>.json` message file.
        func encodedMessages() throws -> Data {
            let encoder = JSONEncoder()
            encoder.outputFormatting = .sortedKeys
            return try encoder.encode(messages)
        }

        func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: Bot.CodingKeys.self); try c.encode(id, forKey: .id); try c.encode(name, forKey: .name); try c.encode(title, forKey: .title)
            try c.encode(herdrAgentName, forKey: .herdrAgentName)
            try c.encode(botDescription, forKey: .botDescription); try c.encode(persona, forKey: .persona); try c.encode(backend, forKey: .backend); try c.encode(avatarName, forKey: .avatarName)
            try c.encode(unreadCount, forKey: .unreadCount); try c.encode(createdAt, forKey: .createdAt); try c.encode(messages, forKey: .messages)
            try c.encode(isHidden, forKey: .isHidden); try c.encode(notificationsEnabled, forKey: .notificationsEnabled)
            try c.encodeIfPresent(sessionID, forKey: .sessionID); try c.encode(isDemo, forKey: .isDemo)
            try c.encodeIfPresent(accentColor, forKey: .accentColor); try c.encodeIfPresent(grokSourceID, forKey: .grokSourceID)
            try c.encode(grokHistoryCount, forKey: .grokHistoryCount); try c.encodeIfPresent(archivedMembers, forKey: .archivedMembers)
            try c.encode(manualUnread, forKey: .manualUnread)
            try c.encodeIfPresent(avatarMark, forKey: .avatarMark)
            if documentReadOnly { try c.encode(true, forKey: .documentReadOnly) }
            try c.encodeIfPresent(sessionCapCents, forKey: .sessionCapCents)
            try c.encodeIfPresent(requiresToolReview, forKey: .requiresToolReview)
            try c.encodeIfPresent(reviewedRole, forKey: .reviewedRole)
            if !pendingRoleReviews.isEmpty { try c.encode(pendingRoleReviews, forKey: .pendingRoleReviews) }
            try c.encodeIfPresent(promotedHelper, forKey: .promotedHelper)
            try c.encodeIfPresent(goal, forKey: .goal)
            try c.encodeIfPresent(retiredBackend, forKey: .retiredBackend)
            if offersReleaseNotesExample { try c.encode(true, forKey: .offersReleaseNotesExample) }
            if isDemo {
                try c.encodeIfPresent(sampleRole, forKey: .sampleRole)
                try c.encodeIfPresent(sampleModel, forKey: .sampleModel)
                try c.encodeIfPresent(sampleWalkthrough, forKey: .sampleWalkthrough)
                try c.encodeIfPresent(sampleDecision, forKey: .sampleDecision)
            }
            if canManageBots { try c.encode(true, forKey: .canManageBots) }
        }
    }
}

extension GroupChat {
    struct Saved: Encodable, @unchecked Sendable {
        let id: UUID; let name: String; let memberIDs: [UUID]; let messages: [ChatMessage.Saved]; let unreadCount: Int
        let manualUnread: Bool; let isHidden: Bool; let isMuted: Bool; let sessions: [String: String]; let grokSourceID: String?
        let grokHistoryCount: Int; let workflows: [UUID: TeamWorkflow<UUID>]; let createdAt: Date; let round: GroupRound?

        init(_ g: GroupChat, fresh: Bool = false) {
            id = g.id; name = g.name; memberIDs = g.memberIDs
            messages = fresh ? g.messages.map(ChatMessage.Saved.init) : g.messages.map(\.saved); unreadCount = g.unreadCount
            manualUnread = g.manualUnread; isHidden = g.isHidden; isMuted = g.isMuted; sessions = g.sessions; grokSourceID = g.grokSourceID
            grokHistoryCount = g.grokHistoryCount; workflows = g.workflows; createdAt = g.createdAt; round = g.round
        }

        func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: GroupChat.CodingKeys.self)
            try c.encode(id, forKey: .id); try c.encode(name, forKey: .name); try c.encode(memberIDs, forKey: .memberIDs); try c.encode(messages, forKey: .messages)
            try c.encode(unreadCount, forKey: .unreadCount); try c.encode(manualUnread, forKey: .manualUnread); try c.encode(isHidden, forKey: .isHidden); try c.encode(isMuted, forKey: .isMuted)
            try c.encode(sessions, forKey: .sessions); try c.encodeIfPresent(grokSourceID, forKey: .grokSourceID); try c.encode(grokHistoryCount, forKey: .grokHistoryCount)
            if !workflows.isEmpty { try c.encode(workflows, forKey: .workflows) }
            try c.encode(createdAt, forKey: .createdAt); try c.encodeIfPresent(round, forKey: .round)
        }
    }
}

/// A `StoreFile` as values, ready to encode on any thread.
struct StoreSnapshot: Encodable, @unchecked Sendable {
    let version: Int; let bots: [Bot.Saved]; let groups: [GroupChat.Saved]
    let scrollPositions: [String: String]?; let sidebar: SidebarOrganisation?; let removedBots: [String: Set<String>]?
    let deletedGroupIDs: [UUID]?; let recentInboxDecisions: [InboxDecisionReceipt]?; let pendingHerdrEndings: [HerdrAgentEnding]?
    let dismissedAttention: [String: Date]?

    /// Unchanged messages reuse their cached snapshot, so this costs the rows that changed plus one retain per row.
    init(_ file: StoreFile, fresh: Bool = false) {
        version = file.version; bots = file.bots.map { Bot.Saved($0, fresh: fresh) }; groups = file.groups.map { GroupChat.Saved($0, fresh: fresh) }
        scrollPositions = file.scrollPositions; sidebar = file.sidebar; removedBots = file.removedBots
        deletedGroupIDs = file.deletedGroupIDs; recentInboxDecisions = file.recentInboxDecisions
        pendingHerdrEndings = file.pendingHerdrEndings; dismissedAttention = file.dismissedAttention
    }

    private init(
        version: Int,
        bots: [Bot.Saved],
        groups: [GroupChat.Saved],
        scrollPositions: [String: String]?,
        sidebar: SidebarOrganisation?,
        removedBots: [String: Set<String>]?,
        deletedGroupIDs: [UUID]?,
        recentInboxDecisions: [InboxDecisionReceipt]?,
        pendingHerdrEndings: [HerdrAgentEnding]?,
        dismissedAttention: [String: Date]?
    ) {
        self.version = version; self.bots = bots; self.groups = groups
        self.scrollPositions = scrollPositions; self.sidebar = sidebar; self.removedBots = removedBots
        self.deletedGroupIDs = deletedGroupIDs; self.recentInboxDecisions = recentInboxDecisions
        self.pendingHerdrEndings = pendingHerdrEndings; self.dismissedAttention = dismissedAttention
    }

    /// Lean `store.json` bytes with bot messages externalized to `bots/<id>.json`.
    func encodedLean() throws -> Data {
        let lean = StoreSnapshot(
            version: version,
            bots: bots.map { $0.withoutMessages() },
            groups: groups,
            scrollPositions: scrollPositions,
            sidebar: sidebar,
            removedBots: removedBots,
            deletedGroupIDs: deletedGroupIDs,
            recentInboxDecisions: recentInboxDecisions,
            pendingHerdrEndings: pendingHerdrEndings,
            dismissedAttention: dismissedAttention
        )
        return try lean.encoded()
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: StoreFile.CodingKeys.self)
        try c.encode(version, forKey: .version); try c.encode(bots, forKey: .bots); try c.encode(groups, forKey: .groups)
        try c.encodeIfPresent(scrollPositions, forKey: .scrollPositions); try c.encodeIfPresent(sidebar, forKey: .sidebar)
        try c.encodeIfPresent(removedBots, forKey: .removedBots); try c.encodeIfPresent(deletedGroupIDs, forKey: .deletedGroupIDs)
        try c.encodeIfPresent(pendingHerdrEndings, forKey: .pendingHerdrEndings)
        try c.encodeIfPresent(recentInboxDecisions, forKey: .recentInboxDecisions)
        try c.encodeIfPresent(dismissedAttention, forKey: .dismissedAttention)
    }

    /// store.json's bytes: sorted keys, as SwarmHub has always written them.
    func encoded() throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        return try encoder.encode(self)
    }
}

extension StoreFile {
    /// Built without any cached message snapshot.
    func freshSnapshot() -> StoreSnapshot { StoreSnapshot(self, fresh: true) }
}
