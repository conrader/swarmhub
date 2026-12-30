import Combine
import Foundation

/// What runs a bot's agent. Every real bot is a Herdr agent; `mock` answers locally for the sample agents and tests.
enum BackendKind: String, Codable, CaseIterable, Identifiable {
    case mock = "Mock", herdr = "Herdr"
    var id: String { rawValue }
    var shortName: String { rawValue }
}

enum MessageRole: String, Codable { case user, assistant, system }
/// How a message is drawn. A stored message that names a presentation this build no longer has (the cards of older
/// builds) reads as text.
enum MessagePresentation: String, Codable {
    case text
    init(from decoder: Decoder) throws { self = Self(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .text }
}

struct RunSummary: Codable, Equatable, Sendable {
    enum ModelSource: String, Codable, Sendable {
        case launch, confirmation, configured, rerouted, combined
        var describesReply: Bool { self == .configured || self == .rerouted || self == .combined }
    }
    let model: String?
    var modelSource: ModelSource? = nil
    let seconds: Int?
    let tools: Int

    var line: String {
        let elapsed = seconds.map { $0 < 1 ? "<1 s" : "\($0) s" }
        let session = model.map { name in
            switch modelSource {
            case .launch: "Started on \(name)"
            case .confirmation: "Last confirmed · \(name)"
            case .configured: "Session setting · \(name)"
            case .rerouted: "Routed to \(name)"
            case .combined: "Models in replies · \(name)"
            case nil: "Session model · \(name)"
            }
        }
        let calls: String? = switch tools {
        case 0: nil
        case 1: "1 tool call"
        default: "\(tools) tool calls"
        }
        return [session, elapsed, calls].compactMap { $0 }.joined(separator: " · ")
    }
}

/// Thread-safe, O(1) bounded LRU cache keyed by `ObjectIdentifier`, used so parsed Markdown /
/// transcript layouts never accumulate unboundedly across tens of thousands of historical messages.
final class MessageRenderLRU<Value>: @unchecked Sendable {
    private final class Node {
        let key: ObjectIdentifier
        var value: Value
        weak var prev: Node?
        var next: Node?

        init(key: ObjectIdentifier, value: Value) {
            self.key = key
            self.value = value
        }
    }

    let capacity: Int
    private let lock = NSLock()
    private var nodes: [ObjectIdentifier: Node] = [:]
    private var head: Node? // most recently used
    private var tail: Node? // least recently used

    init(capacity: Int) {
        precondition(capacity > 0)
        self.capacity = capacity
        self.nodes.reserveCapacity(capacity)
    }

    var count: Int {
        lock.lock()
        defer { lock.unlock() }
        return nodes.count
    }

    func contains(_ key: ObjectIdentifier) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return nodes[key] != nil
    }

    func get(for key: ObjectIdentifier) -> Value? {
        lock.lock()
        defer { lock.unlock() }
        guard let node = nodes[key] else { return nil }
        moveToHead(node)
        return node.value
    }

    func set(_ value: Value, for key: ObjectIdentifier) {
        lock.lock()
        defer { lock.unlock() }
        if let existing = nodes[key] {
            existing.value = value
            moveToHead(existing)
            return
        }
        let node = Node(key: key, value: value)
        nodes[key] = node
        insertAtHead(node)
        if nodes.count > capacity, let evicted = tail {
            removeNode(evicted)
            nodes.removeValue(forKey: evicted.key)
        }
    }

    func remove(for key: ObjectIdentifier) {
        lock.lock()
        defer { lock.unlock() }
        guard let node = nodes.removeValue(forKey: key) else { return }
        removeNode(node)
    }

    deinit {
        unlinkAll()
    }

    func removeAll() {
        lock.lock()
        defer { lock.unlock() }
        unlinkAll()
    }

    private func unlinkAll() {
        var cursor = head
        while let node = cursor {
            cursor = node.next
            node.prev = nil
            node.next = nil
        }
        nodes.removeAll(keepingCapacity: false)
        head = nil
        tail = nil
    }

    private func insertAtHead(_ node: Node) {
        node.prev = nil
        node.next = head
        head?.prev = node
        head = node
        if tail == nil { tail = node }
    }

    private func moveToHead(_ node: Node) {
        guard head !== node else { return }
        removeNode(node)
        insertAtHead(node)
    }

    private func removeNode(_ node: Node) {
        let prev = node.prev
        let next = node.next
        if let prev { prev.next = next } else { head = next }
        if let next { next.prev = prev } else { tail = prev }
        node.prev = nil
        node.next = nil
    }
}

final class ChatMessage: ObservableObject, Identifiable, Codable {
    static let renderCacheCapacity = 180
    static let renderedReplyCache = MessageRenderLRU<RenderedReply>(capacity: renderCacheCapacity)
    static let userTextCache = MessageRenderLRU<TranscriptText>(capacity: renderCacheCapacity)

    /// The last value snapshot for saving (`StoreSnapshot.swift`); every saved field drops it when it changes.
    private var savedCache: Saved?
    /// This message as saved values, reused while none of its saved fields changes.
    var saved: Saved {
        if let savedCache { return savedCache }
        let fresh = Saved(self); savedCache = fresh; return fresh
    }
    /// Monotonically incremented whenever content, metadata, attachments, turnState, or continuedAt changes in place.
    private(set) var contentRevision: Int = 0
    // Transient receipt state never enters the transcript, model context or journal.
    @Published var workspaceLine: String?
    var workspaceStatus: HerdrClient.TaskStatus? {
        didSet {
            guard oldValue?.state != workspaceStatus?.state
                || oldValue?.isUndelivered != workspaceStatus?.isUndelivered
                || (oldValue == nil) != (workspaceStatus == nil) else { return }
            contentRevision &+= 1
            objectWillChange.send()
            if role == .user { structureDidChange.send() }
        }
    }
    var workspaceConfirmedAt: ContinuousClock.Instant? {
        didSet {
            guard (oldValue == nil) != (workspaceConfirmedAt == nil) else { return }
            contentRevision &+= 1
            objectWillChange.send()
            if role == .user { structureDidChange.send() }
        }
    }
    var workspaceRead: ContinuousClock.Instant?
    /// When this app first read that the workspace could not confirm this message (memory only).
    var workspaceUnconfirmedSince: Date?
    var workspaceTimerArmed = false
    var workspaceRetired = false
    weak var workspaceQuestion: ChatMessage?

    func retireWorkspaceStatus() {
        let changed = !workspaceRetired
        workspaceRetired = true
        workspaceStatus = nil
        if workspaceLine != nil { workspaceLine = nil }
        if changed {
            contentRevision &+= 1
            objectWillChange.send()
        }
    }

    let id: UUID; let role: MessageRole; @Published var content: String {
        didSet {
            if role == .user && oldValue != content { retireWorkspaceStatus() }
            if role == .assistant && !content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                workspaceQuestion?.retireWorkspaceStatus()
                workspaceQuestion?.markReceiptRead()
            }
            savedCache = nil
            renderedReply = nil
            cachedUserText = nil
            contentRevision &+= 1
            mediaDidChange.send()
            updateQueuedPlaceholderVisibility()
            if role != .user, attachments.isEmpty,
               SilentReply.isSilent(oldValue) != isSilent
                || metadata[TurnWaitCopy.key] == "line"
                || (role == .assistant && oldValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty != content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty) {
                structureDidChange.send()
            }
        }
    }
    let mediaDidChange = PassthroughSubject<Void, Never>()
    let structureDidChange = PassthroughSubject<Void, Never>()
    var renderedReply: RenderedReply? {
        get { Self.renderedReplyCache.get(for: ObjectIdentifier(self)) }
        set {
            let key = ObjectIdentifier(self)
            if let newValue {
                Self.renderedReplyCache.set(newValue, for: key)
            } else {
                Self.renderedReplyCache.remove(for: key)
            }
        }
    }
    /// What the renders of this reply share while it streams (`RenderedReply`); memory only, gone once it ends.
    var renderCache: ReplyRenderCache?
    var cachedUserText: TranscriptText? {
        get { Self.userTextCache.get(for: ObjectIdentifier(self)) }
        set {
            let key = ObjectIdentifier(self)
            if let newValue {
                Self.userTextCache.set(newValue, for: key)
            } else {
                Self.userTextCache.remove(for: key)
            }
        }
    }
    let createdAt: Date
    /// First output after a delivered steer when this row reused an empty placeholder.
    var continuedAt: Date? { didSet { savedCache = nil; contentRevision &+= 1 } }
    private(set) var historyPlacement: Date?
    var transcriptDate: Date { continuedAt ?? historyPlacement ?? createdAt }
    /// The end of streaming renders the reply in full once more (its choices are inferred then).
    @Published var isStreaming: Bool { didSet { if oldValue, !isStreaming { renderedReply = nil; renderCache = nil } } }
    var presentation: MessagePresentation { didSet { savedCache = nil; mediaDidChange.send() } }
    @Published var metadata: [String: String] {
        didSet {
            savedCache = nil
            contentRevision &+= 1
            historyPlacement = TranscriptHistory.placement(in: metadata)
            updateQueuedPlaceholderVisibility()
            if oldValue[TurnWaitCopy.key] != metadata[TurnWaitCopy.key]
                || oldValue[OutgoingMessageReceipt.deliveredKey] != metadata[OutgoingMessageReceipt.deliveredKey]
                || oldValue[OutgoingMessageReceipt.readKey] != metadata[OutgoingMessageReceipt.readKey]
                || oldValue[QuickAckKey.held] != metadata[QuickAckKey.held]
                || oldValue[SteerKey.steer] != metadata[SteerKey.steer]
                || oldValue[AppStore.herdrTaskIDKey] != metadata[AppStore.herdrTaskIDKey]
                || oldValue[HerdrMessageDelivery.key] != metadata[HerdrMessageDelivery.key]
                || oldValue[AppStore.Submission.problem] != metadata[AppStore.Submission.problem]
                || oldValue["herdrJournal"] != metadata["herdrJournal"]
                || oldValue[TurnKey.agent] != metadata[TurnKey.agent]
                || oldValue["sharedWorkspaceQuestionIDs"] != metadata["sharedWorkspaceQuestionIDs"] {
                structureDidChange.send()
            }
        }
    }
    @Published var reactions: [String] { didSet { savedCache = nil } }
    var replyToID: UUID? { didSet { savedCache = nil } }
    var attachments: [ChatAttachment] {
        didSet {
            savedCache = nil
            contentRevision &+= 1
            mediaDidChange.send()
            updateQueuedPlaceholderVisibility(structureChanged: oldValue.isEmpty != attachments.isEmpty)
        }
    }
    /// Group chats: the bot that wrote an assistant message (nil = the user, or a one-bot chat).
    var authorID: UUID? { didSet { savedCache = nil; contentRevision &+= 1 } }
    /// P16: the state of the turn whose reply this row holds (nil = written before P16); encoded only when set.
    @Published var turnState: TurnState? {
        didSet {
            savedCache = nil
            contentRevision &+= 1
            updateQueuedPlaceholderVisibility()
            if oldValue != turnState { structureDidChange.send() }
        }
    }
    @Published var runSummary: RunSummary? { didSet { savedCache = nil } }
    @Published var checkingSavedReply = false {
        didSet { updateQueuedPlaceholderVisibility() }
    }
    var commandReview: HerdrClient.Approval.Reviewer? { didSet { savedCache = nil } }
    var deliveryReceipt: HerdrDeliveryReceipt? {
        didSet {
            savedCache = nil
            updateQueuedPlaceholderVisibility()
        }
    }

    private(set) var hidesQueuedReplyPlaceholder = false

    private func updateQueuedPlaceholderVisibility(structureChanged: Bool = false) {
        let hidden = role == .assistant && deliveryReceipt?.personQueued == true && turnState == .incomplete
            && checkingSavedReply && !stopUnconfirmed
            && metadata[TurnKey.why] != "error" && metadata[HerdrMessageDelivery.runtimeWarningKey] == nil
            && metadata[HerdrMessageDelivery.workspaceWarningKey] != "1"
            && attachments.isEmpty && content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        guard structureChanged || hidden != hidesQueuedReplyPlaceholder else { return }
        hidesQueuedReplyPlaceholder = hidden
        structureDidChange.send()
    }
    @Published var publishedResults: HerdrReplyResults? { didSet { savedCache = nil; mediaDidChange.send() } }
    /// P27: the tools this reply ran (bounded); encoded only when set. `lastTextAt` (memory only): when text last arrived.
    @Published var activity: ToolActivity? { didSet { savedCache = nil; renderedReply = nil } }
    private var isBatchingStreamUpdate = false
    /// Transient quick-ack placeholder shown inside an empty streaming assistant bubble until the first real token arrives.
    var streamingPlaceholder: String? = nil {
        willSet {
            guard newValue != streamingPlaceholder, !isBatchingStreamUpdate else { return }
            objectWillChange.send()
        }
        didSet {
            guard oldValue != streamingPlaceholder else { return }
            contentRevision &+= 1
        }
    }
    var lastTextAt: Date? {
        willSet {
            guard newValue != lastTextAt, !isBatchingStreamUpdate else { return }
            objectWillChange.send()
        }
    }

    /// Quick-ack placeholder shown only while this assistant reply is actively streaming with no real tokens yet.
    var liveQuickAckPlaceholder: String? {
        guard role == .assistant, isStreaming, content.isEmpty else { return nil }
        let raw = streamingPlaceholder ?? metadata[QuickAckKey.sentence]
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else { return nil }
        return trimmed
    }

    /// Applies a coalesced streaming text update in a single `objectWillChange` broadcast,
    /// atomically replacing any transient quick-ack/status placeholder once real text arrives.
    @discardableResult
    func applyStreamedText(_ value: String, replacing: Bool, at date: Date?) -> Bool {
        let nextContent = replacing ? value : content + value
        let contentChanged = nextContent != content
        let clearingPlaceholder = !nextContent.isEmpty && streamingPlaceholder != nil
        let clearingStatus = !nextContent.isEmpty && metadata["status"] != nil
        let clearingQuickAckMeta = !nextContent.isEmpty && metadata[QuickAckKey.sentence] != nil
        let dateChanged = lastTextAt != date
        guard contentChanged || clearingPlaceholder || clearingStatus || clearingQuickAckMeta || dateChanged else {
            return false
        }
        isBatchingStreamUpdate = true
        defer { isBatchingStreamUpdate = false }
        if clearingPlaceholder { streamingPlaceholder = nil }
        if dateChanged { lastTextAt = date }
        if clearingStatus || clearingQuickAckMeta {
            var updated = metadata
            if clearingStatus { updated["status"] = nil }
            if clearingQuickAckMeta { updated[QuickAckKey.sentence] = nil }
            metadata = updated
        }
        if contentChanged {
            content = nextContent
        } else {
            objectWillChange.send()
        }
        return contentChanged
    }
    init(id: UUID = UUID(), role: MessageRole, content: String, createdAt: Date = .now, isStreaming: Bool = false, presentation: MessagePresentation = .text, metadata: [String: String] = [:], reactions: [String] = [], replyToID: UUID? = nil, attachments: [ChatAttachment] = [], authorID: UUID? = nil, turnState: TurnState? = nil) {
        self.id = id; self.role = role; self.content = content; self.createdAt = createdAt; self.isStreaming = isStreaming
        self.presentation = presentation; self.metadata = metadata; self.reactions = reactions; self.replyToID = replyToID; self.attachments = attachments; self.authorID = authorID
        historyPlacement = TranscriptHistory.placement(in: metadata)
        self.turnState = turnState
    }
    enum CodingKeys: CodingKey, CaseIterable { case id, role, content, createdAt, continuedAt, presentation, metadata, reactions, replyToID, attachments, authorID, turnState, activity, runSummary, publishedResults, deliveryReceipt, commandReview }
    required init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(UUID.self, forKey: .id); role = try c.decode(MessageRole.self, forKey: .role)
        content = try c.decode(String.self, forKey: .content); createdAt = try c.decode(Date.self, forKey: .createdAt)
        continuedAt = try c.decodeIfPresent(Date.self, forKey: .continuedAt)
        presentation = try c.decodeIfPresent(MessagePresentation.self, forKey: .presentation) ?? .text
        let savedMetadata = try c.decodeIfPresent([String: String].self, forKey: .metadata) ?? [:]
        metadata = savedMetadata
        historyPlacement = TranscriptHistory.placement(in: savedMetadata)
        reactions = try c.decodeIfPresent([String].self, forKey: .reactions) ?? []
        replyToID = try c.decodeIfPresent(UUID.self, forKey: .replyToID)
        attachments = try c.decodeIfPresent([ChatAttachment].self, forKey: .attachments) ?? []
        authorID = try c.decodeIfPresent(UUID.self, forKey: .authorID)
        // An unknown value (a newer build's state) must not make the whole store undecodable.
        turnState = (try? c.decodeIfPresent(TurnState.self, forKey: .turnState)) ?? nil
        activity = (try? c.decodeIfPresent(ToolActivity.self, forKey: .activity)) ?? nil
        commandReview = try? c.decodeIfPresent(HerdrClient.Approval.Reviewer.self, forKey: .commandReview)
        deliveryReceipt = try? c.decodeIfPresent(HerdrDeliveryReceipt.self, forKey: .deliveryReceipt)
        publishedResults = try? c.decodeIfPresent(HerdrReplyResults.self, forKey: .publishedResults)
        runSummary = try? c.decodeIfPresent(RunSummary.self, forKey: .runSummary)
        isStreaming = false
    }
    /// Encoded through `Saved` (StoreSnapshot.swift), the same values a background save writes.
    func encode(to encoder: Encoder) throws { try saved.encode(to: encoder) }

    deinit {
        let key = ObjectIdentifier(self)
        Self.renderedReplyCache.remove(for: key)
        Self.userTextCache.remove(for: key)
    }
}

final class Bot: ObservableObject, Identifiable, Codable, Hashable {
    /// The direct session keeps its creation-time identity across display renames.
    let herdrAgentName: String
    let id: UUID; @Published var name: String; @Published var title: String; @Published var botDescription: String
    @Published var persona: String; @Published var backend: BackendKind; @Published var unreadCount: Int
    @Published var avatarName: BotAvatarName
    /// P15: Grok's shape/colour words (nil = the classic `avatarName`); additive, so a rollback still opens the store.
    @Published var avatarMark: AvatarMark? = nil
    /// Transient: the mark was recovered by `AvatarMigration` at decode and is not saved yet.
    var avatarMarkMigrated = false
    @Published var isHidden: Bool; @Published var notificationsEnabled: Bool
    /// The session a backend that keeps sessions answers in; a Herdr agent keeps its own conversation, so it stays nil.
    @Published var sessionID: String?
    @Published var isDemo: Bool
    @Published var sampleWalkthrough: SampleWalkthrough.Position?
    @Published var sampleDecision: SampleReview.Decision?
    @Published var sampleModel: String?
    var sampleRole: SampleWorkspace.Role?
    /// This bot is the main bot of its Herdr server: the one that creates bots there (`AppStore+HerdrBots.swift`).
    @Published var canManageBots = false
    /// The sidebar's manual "Mark as Unread" flag.
    @Published var manualUnread: Bool
    /// Grok import: accent colour (hex), source id, archive size, and — for an archived read-only group
    /// conversation — its member names.
    @Published var accentColor: String?; @Published var grokSourceID: String?
    @Published var grokHistoryCount: Int; @Published var archivedMembers: [String]?
    private(set) var retiredBackend: String?
    private(set) var needsRetiredBackendMigration = false
    var isReadOnlyArchive: Bool { archivedMembers != nil || retiredBackend != nil }
    var promotedHelper: PromotedHelper?
    var documentReadOnly = false
    var sessionCapCents: Int?
    var requiresToolReview: Bool?
    var reviewedRole: HerdrClient.BotAgentSettings.ReviewedRole?
    var pendingRoleReviews: [HerdrCreationProposal] = []
    @Published var goal: ChatGoal?
    var offersReleaseNotesExample = false
    var showsReleaseNotesExample: Bool { (isDemo || offersReleaseNotesExample) && messages.isEmpty && grokSourceID == nil && !isReadOnlyArchive }
    let createdAt: Date; @Published var messages: [ChatMessage] { didSet { historyRevision &+= 1 } }
    private(set) var historyRevision = 0
    let transcriptCache = ChatTranscriptCache()
    let mediaIndex = ChatMediaIndex()
    init(id: UUID = UUID(), name: String, title: String = "", description: String = "", persona: String = Bot.defaultPersona, backend: BackendKind = .mock, avatarName: BotAvatarName? = nil, unreadCount: Int = 0, isHidden: Bool = false, notificationsEnabled: Bool = true, messages: [ChatMessage] = [], sessionID: String? = nil, isDemo: Bool = false, herdrAgentName: String? = nil) {
        let explicitAgent = herdrAgentName?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.herdrAgentName = (explicitAgent?.isEmpty == false ? explicitAgent! : HerdrBackend.agentName(botName: name, botID: id))
        self.id = id; self.name = name; self.title = title; botDescription = description; self.persona = persona; self.backend = backend
        self.avatarName = avatarName ?? .faceCoral; self.unreadCount = unreadCount; self.isHidden = isHidden; self.notificationsEnabled = notificationsEnabled
        self.sessionID = sessionID; self.isDemo = isDemo; accentColor = nil; grokSourceID = nil; grokHistoryCount = 0; archivedMembers = nil
        manualUnread = false; createdAt = .now; self.messages = messages
        // No explicit classic choice: the bot gets its derived mark (avatarName keeps the legacy default for older builds).
        avatarMark = avatarName == nil ? GrokDefaultLook.mark(for: id.uuidString.lowercased()) : nil
    }
    static let defaultPersona = "You are a thoughtful, capable assistant."
    /// What older versions put under a new bot's name; it says nothing, so it is not shown.
    static let placeholderTitle = "Personal agent"
    /// Legacy subtitle stamped by older Grok Bot imports; scrubbed on load and never shown.
    private static let legacyImportedGrokTitle = "Imported from Grok Bot"
    /// Returns `""` for empty or legacy placeholder titles ("Personal agent", "Imported from Grok Bot"); otherwise returns the trimmed title.
    static func cleanedTitle(_ title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        let lowered = trimmed.lowercased()
        if lowered == placeholderTitle.lowercased() || lowered == legacyImportedGrokTitle.lowercased() { return "" }
        return trimmed
    }
    static func isHiddenTitle(_ title: String) -> Bool { cleanedTitle(title).isEmpty }
    /// The persona as it leaves for the agent. An imported bot's persona came from Grok Bot data and may predate the
    /// current filter, so it goes through `SecretFilter` once more; a persona typed here is sent as written (a
    /// deliberate `token: …` line in it stays).
    var outboundPersona: String { grokSourceID == nil ? persona : SecretFilter.redacted(persona, replacement: GrokRedactor.marker) }
    static func ==(lhs: Bot, rhs: Bot) -> Bool { lhs.id == rhs.id }
    func hash(into hasher: inout Hasher) { hasher.combine(id) }
    enum CodingKeys: CodingKey { case id, name, herdrAgentName, title, botDescription, persona, backend, avatarName, unreadCount, isHidden, notificationsEnabled, sessionID, isDemo, sampleRole, sampleModel, sampleDecision, sampleWalkthrough, accentColor, grokSourceID, grokHistoryCount, archivedMembers, manualUnread, createdAt, messages, avatarMark, canManageBots, retiredBackend, offersReleaseNotesExample, goal, promotedHelper, pendingRoleReviews, requiresToolReview, reviewedRole, sessionCapCents, documentReadOnly }
    required init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let botID = try c.decode(UUID.self, forKey: .id)
        id = botID
        let savedBackend = try c.decodeIfPresent(String.self, forKey: .backend)
        let fallbackName = savedBackend == "Hermes Agent" || savedBackend == "OpenClaw" ? savedBackend : nil
        let decodedName = try c.decodeIfPresent(String.self, forKey: .name) ?? fallbackName ?? "Bot"
        herdrAgentName = try c.decodeIfPresent(String.self, forKey: .herdrAgentName) ?? HerdrBackend.agentName(botName: decodedName, botID: botID)
        name = decodedName
        title = Bot.cleanedTitle(try c.decodeIfPresent(String.self, forKey: .title) ?? ""); botDescription = try c.decodeIfPresent(String.self, forKey: .botDescription) ?? ""
        persona = try c.decodeIfPresent(String.self, forKey: .persona) ?? Bot.defaultPersona
        if savedBackend == "Hermes Agent" || savedBackend == "OpenClaw" {
            needsRetiredBackendMigration = true
            retiredBackend = savedBackend
        }
        else { retiredBackend = try c.decodeIfPresent(String.self, forKey: .retiredBackend) }
        let decodedBackend = retiredBackend == nil ? try c.decode(BackendKind.self, forKey: .backend) : .mock
        backend = decodedBackend
        let legacyAvatar: BotAvatarName = ["Atlas": .robot, "Mira": .blob, "Patch": .headphones, "Scout": .fox, "Nova": .planet][decodedName] ?? .robot
        avatarName = try c.decodeIfPresent(BotAvatarName.self, forKey: .avatarName) ?? legacyAvatar; unreadCount = try c.decodeIfPresent(Int.self, forKey: .unreadCount) ?? 0
        isHidden = try c.decodeIfPresent(Bool.self, forKey: .isHidden) ?? false; notificationsEnabled = try c.decodeIfPresent(Bool.self, forKey: .notificationsEnabled) ?? true
        sessionID = try c.decodeIfPresent(String.self, forKey: .sessionID)
        isDemo = try c.decodeIfPresent(Bool.self, forKey: .isDemo) ?? (retiredBackend == nil && Bot.looksLikeLegacyDemo(name: decodedName, backend: decodedBackend))
        accentColor = try c.decodeIfPresent(String.self, forKey: .accentColor)
        grokSourceID = try c.decodeIfPresent(String.self, forKey: .grokSourceID); grokHistoryCount = try c.decodeIfPresent(Int.self, forKey: .grokHistoryCount) ?? 0
        archivedMembers = try c.decodeIfPresent([String].self, forKey: .archivedMembers)
        manualUnread = try c.decodeIfPresent(Bool.self, forKey: .manualUnread) ?? false
        documentReadOnly = try c.decodeIfPresent(Bool.self, forKey: .documentReadOnly) ?? false
        sessionCapCents = try c.decodeIfPresent(Int.self, forKey: .sessionCapCents)
        requiresToolReview = try c.decodeIfPresent(Bool.self, forKey: .requiresToolReview)
        reviewedRole = try c.decodeIfPresent(HerdrClient.BotAgentSettings.ReviewedRole.self, forKey: .reviewedRole)
        pendingRoleReviews = try c.decodeIfPresent([HerdrCreationProposal].self, forKey: .pendingRoleReviews) ?? []
        promotedHelper = try c.decodeIfPresent(PromotedHelper.self, forKey: .promotedHelper)
        goal = try? c.decodeIfPresent(ChatGoal.self, forKey: .goal)
        offersReleaseNotesExample = try c.decodeIfPresent(Bool.self, forKey: .offersReleaseNotesExample) ?? false
        canManageBots = try c.decodeIfPresent(Bool.self, forKey: .canManageBots) ?? false
        createdAt = try c.decodeIfPresent(Date.self, forKey: .createdAt) ?? .distantPast
        messages = TranscriptHistory.restoring(try c.decodeIfPresent([ChatMessage].self, forKey: .messages) ?? [])
        if isDemo && backend == .mock {
            sampleRole = try c.decodeIfPresent(String.self, forKey: .sampleRole).flatMap(SampleWorkspace.Role.init(rawValue:))
            sampleModel = try c.decodeIfPresent(String.self, forKey: .sampleModel)
            sampleWalkthrough = try? c.decodeIfPresent(SampleWalkthrough.Position.self, forKey: .sampleWalkthrough)
            sampleDecision = try c.decodeIfPresent(String.self, forKey: .sampleDecision).flatMap(SampleReview.Decision.init(rawValue:))
        }
        // A malformed mark must not cost the store; a missing one may be recovered from what the P6 importer wrote.
        avatarMark = (try? c.decodeIfPresent(AvatarMark.self, forKey: .avatarMark)) ?? nil
        if avatarMark == nil, let migrated = AvatarMigration.mark(avatarName: avatarName, accentColor: accentColor, grokSourceID: grokSourceID) {
            avatarMark = migrated; avatarMarkMigrated = true
        }
    }
    private static func looksLikeLegacyDemo(name: String, backend: BackendKind) -> Bool {
        backend == .mock && ["Atlas", "Mira", "Patch", "Scout", "Nova"].contains(name)
    }
    /// Encoded through `Saved` (StoreSnapshot.swift), the same values a background save writes.
    func encode(to encoder: Encoder) throws { try Saved(self).encode(to: encoder) }
}

enum StopTarget: Sendable, Equatable { case serverRun(String), noRunControl, noActiveRun }
enum StopOutcome: Sendable, Equatable { case requested, stillWorking, unconfirmed, noRunControl, noActiveRun }
/// What a backend's stream says about a turn. `replace`: the whole reply text so far, when a snapshot no longer
/// extends what was streamed. `tool`: a tool started, progressed or finished; the reply keeps these as its activity steps.
enum AgentEvent: Sendable { case accepted(HerdrDeliveryReceipt), token(String), replace(String), status(String), tool(ToolEvent), steps([HerdrTodoStep]), sessionModel(String, RunSummary.ModelSource), journal(String, [Int]), published(String, HerdrPublishedResult), runActivity(seconds: Int, tools: Int), completed, failed(String) }
