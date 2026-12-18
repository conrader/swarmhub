import Foundation

/// Stable identity for locating a specific message across bot switches, store reloads, and older history pages.
struct ChatMessageIdentity: Equatable, Hashable, Sendable {
    let messageID: UUID
    let role: MessageRole?
    let taskID: String?
    let teamEntryID: String?
    let journalID: String?
    let linkedUserMessageID: UUID?

    init(
        messageID: UUID,
        role: MessageRole? = nil,
        taskID: String? = nil,
        teamEntryID: String? = nil,
        journalID: String? = nil,
        linkedUserMessageID: UUID? = nil
    ) {
        self.messageID = messageID
        self.role = role
        self.taskID = taskID
        self.teamEntryID = teamEntryID
        self.journalID = journalID
        self.linkedUserMessageID = linkedUserMessageID
    }

    init(_ message: ChatMessage) {
        self.messageID = message.id
        self.role = message.role
        self.taskID = message.metadata[AppStore.herdrTaskIDKey]
        self.teamEntryID = message.metadata["herdrTeamEntry"]
        self.journalID = message.metadata["herdrJournal"]
        self.linkedUserMessageID = message.metadata[TurnKey.forUser].flatMap(UUID.init(uuidString:))
    }

    /// Resolves this identity to the exact displayed message UUID present in `rows`/`order`.
    /// Prefers exact `messageID`, then stable server/client metadata keys (preferring matching `role`),
    /// and falls back to `linkedUserMessageID` only when the primary message is absent.
    func resolve(in rows: [ChatMessage], order: [UUID]) -> UUID? {
        if order.contains(messageID) { return messageID }
        guard !rows.isEmpty else { return nil }
        let orderSet = Set(order)

        func matchKey(_ predicate: (ChatMessage) -> Bool) -> UUID? {
            if let role,
               let exactRole = rows.first(where: { orderSet.contains($0.id) && $0.role == role && predicate($0) }) {
                return exactRole.id
            }
            return rows.first(where: { orderSet.contains($0.id) && predicate($0) })?.id
        }

        if let taskID, !taskID.isEmpty,
           let matched = matchKey({ $0.metadata[AppStore.herdrTaskIDKey] == taskID }) {
            return matched
        }
        if let teamEntryID, !teamEntryID.isEmpty,
           let matched = matchKey({ $0.metadata["herdrTeamEntry"] == teamEntryID }) {
            return matched
        }
        if let journalID, !journalID.isEmpty,
           let matched = matchKey({ $0.metadata["herdrJournal"] == journalID }) {
            return matched
        }
        if let linkedUserMessageID, orderSet.contains(linkedUserMessageID) {
            return linkedUserMessageID
        }
        return nil
    }
}

struct ChatMessageLocation: Equatable, Sendable {
    let conversation: UUID
    enum Row: Equatable, Sendable {
        case live(UUID)
        case walkthrough(UUID)
        case imported(String)
    }
    let row: Row
    let identity: ChatMessageIdentity?
    let highlight: Bool

    init(conversation: UUID, message: UUID, highlight: Bool = false) {
        self.conversation = conversation
        self.row = .live(message)
        self.identity = nil
        self.highlight = highlight
    }

    init(conversation: UUID, identity: ChatMessageIdentity, highlight: Bool = true) {
        self.conversation = conversation
        self.row = .live(identity.messageID)
        self.identity = identity
        self.highlight = highlight
    }

    init(conversation: UUID, walkthrough: UUID) {
        self.conversation = conversation
        self.row = .walkthrough(walkthrough)
        self.identity = nil
        self.highlight = false
    }

    init(conversation: UUID, imported: String) {
        self.conversation = conversation
        self.row = .imported(imported)
        self.identity = nil
        self.highlight = false
    }

    var id: String {
        switch row {
        case .walkthrough(let id): "walkthrough-\(conversation)-\(id)"
        case .live(let id): "message-\(conversation)-\(id)"
        case .imported(let key): "archive-\(conversation)-\(key)"
        }
    }
}

/// Manages temporary message highlighting after jumping from Needs Attention or an in-chat reference.
/// Auto-clears after `duration` (~2.5s) or immediately on the next navigation.
@MainActor final class ChatMessageHighlightModel: ObservableObject {
    struct Highlight: Equatable {
        let conversation: UUID
        let messageID: UUID
    }

    static let defaultDuration: Duration = .milliseconds(2500)

    @Published private(set) var current: Highlight?
    var duration: Duration = ChatMessageHighlightModel.defaultDuration
    private var clearTask: Task<Void, Never>?
    private var generation: UInt64 = 0

    func isHighlighted(_ messageID: UUID, in conversation: UUID) -> Bool {
        current?.conversation == conversation && current?.messageID == messageID
    }

    func highlight(_ messageID: UUID, in conversation: UUID) {
        clearTask?.cancel()
        generation &+= 1
        let token = generation
        current = Highlight(conversation: conversation, messageID: messageID)
        let delay = duration
        clearTask = Task { @MainActor [weak self] in
            do {
                try await Task.sleep(for: delay)
            } catch {
                return
            }
            guard let self, self.generation == token else { return }
            self.current = nil
            self.clearTask = nil
        }
    }

    func clear(in conversation: UUID? = nil) {
        if let conversation, current?.conversation != conversation { return }
        clearTask?.cancel()
        clearTask = nil
        generation &+= 1
        if current != nil { current = nil }
    }
}

/// P50: where each chat (bot chat, group or thread, keyed by its id) was left, and whether it is away from the newest
/// message. The saved position is the top visible message; at the bottom nothing is saved, so the chat opens at the
/// newest. Views report what they show; this model decides where a chat opens, what follows and what the button says.
@MainActor final class ChatScrollModel: ObservableObject {
    enum Opening: Equatable { case newest, message(UUID) }

    /// Conversation id → its top visible message, written with the next store save (quit flushes it).
    private(set) var positions: [UUID: UUID] = [:]
    private(set) var archivePositions: [UUID: String] = [:]
    /// Conversations scrolled up from the bottom → messages that arrived below since.
    @Published private(set) var away: [UUID: Int] = [:]
    /// Conversations whose transcript the person scrolled up since it was last at the bottom (ChatPin).
    private var pins: [UUID: ChatPin] = [:]
    /// Conversations whose opening scroll is still settling; what the view shows meanwhile is not the user's position.
    private var opening: Set<UUID> = []
    /// Conversations opening with an explicit jump target → monotonic generation token,
    /// suppressing bottom auto-scroll until that specific jump lands or is cancelled.
    private var pendingJumps: [UUID: UInt64] = [:]
    private var nextJumpToken: UInt64 = 0
    /// Conversations the person sent into whose view has yet to go to the newest (personSent).
    private var sent: Set<UUID> = []
    /// Conversation id → its earliest unread message, noted as the chat is selected (before its count is cleared)
    /// and taken by the chat's first page: a chat with unread replies opens at the first of them.
    private var unreadOpenings: [UUID: UnreadOpening] = [:]
    /// The earliest unread message, and its place in time for when it is not shown (the nearest earlier row opens).
    struct UnreadOpening: Equatable {
        let id: UUID, date: Date
        init(_ message: ChatMessage) { id = message.id; date = message.transcriptDate }
    }
    struct CachedBuffer: Equatable {
        let anchorFirstID: UUID
        let count: Int
    }
    static let maxCachedBuffers = 32
    /// LRU cache of each conversation's expanded mounted buffer so switching chats preserves loaded history.
    private(set) var cachedBuffers: [UUID: CachedBuffer] = [:]
    private var cachedBufferOrder: [UUID] = []
    /// The transcript's height as last measured: what an opening page has to fill.
    var viewportHeight: CGFloat = 900
    /// Conversations whose post-switch opening expansion (mounting + text-view upgrade) is still in progress.
    private var expandingConversations: Set<UUID> = []

    func setOpeningExpansion(_ active: Bool, for id: UUID) {
        if active { expandingConversations.insert(id) } else { expandingConversations.remove(id) }
    }

    func isExpanding(_ id: UUID) -> Bool { expandingConversations.contains(id) }

    /// Remembers a conversation's mounted buffer (`anchorFirstID` + `count`, bounded by `ChatViewport.maxWindowSize`)
    /// across chat switches in an LRU cache capped at `maxCachedBuffers`.
    func rememberBuffer(_ id: UUID, firstID: UUID?, count: Int) {
        guard let firstID, count > 0 else { return }
        cachedBuffers[id] = CachedBuffer(anchorFirstID: firstID, count: min(count, ChatViewport.maxWindowSize))
        if let existing = cachedBufferOrder.firstIndex(of: id) {
            cachedBufferOrder.remove(at: existing)
        }
        cachedBufferOrder.append(id)
        while cachedBufferOrder.count > Self.maxCachedBuffers {
            let evicted = cachedBufferOrder.removeFirst()
            cachedBuffers.removeValue(forKey: evicted)
        }
    }

    /// Returns the cached buffer for `id` (refreshing its LRU recency), if any.
    func cachedBuffer(for id: UUID) -> CachedBuffer? {
        guard let buffer = cachedBuffers[id] else { return nil }
        if let existing = cachedBufferOrder.firstIndex(of: id) {
            cachedBufferOrder.remove(at: existing)
            cachedBufferOrder.append(id)
        }
        return buffer
    }

    /// The chat is being selected with unread replies: it opens at `message`, the earliest of them.
    func opensUnread(_ id: UUID, at message: UnreadOpening?) { unreadOpenings[id] = message }

    /// The earliest unread message `id` opens at, once.
    func takeUnreadOpening(_ id: UUID) -> UnreadOpening? { unreadOpenings.removeValue(forKey: id) }

    /// True while the person recently sent into `id` from outside its composer and the viewport has not yet jumped.
    func hasPendingSend(_ id: UUID) -> Bool { sent.contains(id) }

    /// Marks `id` as opening toward a specific target message, suppressing bottom auto-scroll until the jump lands.
    @discardableResult
    func prepareForJump(_ id: UUID) -> UInt64 {
        nextJumpToken &+= 1
        let token = nextJumpToken
        pendingJumps[id] = token
        opening.remove(id)
        sent.remove(id)
        return token
    }

    func hasPendingJump(_ id: UUID) -> Bool { pendingJumps[id] != nil }

    func pendingJumpToken(for id: UUID) -> UInt64? { pendingJumps[id] }

    func clearPendingJump(_ id: UUID, matchingToken: UInt64? = nil) {
        if let matchingToken, pendingJumps[id] != matchingToken { return }
        pendingJumps.removeValue(forKey: id)
    }

    /// Records that `id` explicitly jumped to `message` so incoming turns/layout stay off bottom auto-scroll.
    func focusedMessage(_ id: UUID, message: UUID) {
        pendingJumps.removeValue(forKey: id)
        opening.remove(id)
        sent.remove(id)
        archivePositions[id] = nil
        positions[id] = message
        if away[id] == nil { setAway(id, 0) }
    }

    /// Chats always open at the newest message: clear any stale mid-chat position, archive anchor, unread anchor, or away count.
    func open(_ id: UUID, shown: [UUID], unread: UUID? = nil) -> Opening {
        if pendingJumps[id] != nil { return .newest }
        opening.insert(id)
        sent.remove(id)
        toBottom(id)
        return .newest
    }

    /// The opening scroll settled; what the view shows now is the user's position.
    func opened(_ id: UUID, top: UUID?, atBottom: Bool) {
        opening.remove(id)
        saw(id, top: top, atBottom: atBottom)
    }

    /// The view's top visible message and whether its bottom is in view.
    func saw(_ id: UUID, top: UUID?, atBottom: Bool) {
        guard !opening.contains(id), pendingJumps[id] == nil else { return }
        if atBottom { toBottom(id); return }
        guard let top else { return }
        archivePositions[id] = nil
        positions[id] = top
        if away[id] == nil { setAway(id, 0) }
    }

    /// `count` messages arrived in `id`; true = follow them (the view was at the bottom). Otherwise they count as new.
    @discardableResult func arrived(_ id: UUID, count: Int) -> Bool {
        if pendingJumps[id] != nil {
            if let existing = away[id], count > 0 { setAway(id, existing + count) }
            return false
        }
        // The person is scrolling up as they arrive: they count as new, and the view is left where the person takes it.
        guard let new = away[id] ?? (scrolledUp(id) ? 0 : nil) else { return true }
        if count > 0 { setAway(id, new + count) }
        return false
    }

    /// Streaming text follows only at the bottom, and not while the person scrolls up or jumps to a target.
    func follows(_ id: UUID) -> Bool { pendingJumps[id] == nil && away[id] == nil && !scrolledUp(id) }

    /// The person scrolled `id`'s transcript; `delta` > 0 is towards older messages.
    func personScrolled(_ id: UUID, delta: CGFloat) { pins[id, default: ChatPin()].scrolled(delta: delta) }
    func scrolledUp(_ id: UUID) -> Bool { pins[id]?.personScrolledUp == true }
    /// A scroller drag that did not move the view up: it does not count as scrolling up.
    func scrollerLetGo(_ id: UUID) { pins[id] = nil }

    /// What `id`'s transcript does with what it shows now (ChatPin.observed).
    func observed(_ id: UUID, atBottom: Bool, following: Bool, holds: Bool, hasLater: Bool) -> ChatPin.Step {
        var pin = pins[id] ?? ChatPin()
        let step = pin.observed(atBottom: atBottom, following: following, holds: holds, hasLater: hasLater)
        pins[id] = pin.personScrolledUp ? pin : nil
        return step
    }

    func readingArchive(_ id: UUID, key: String) {
        positions[id] = nil
        archivePositions[id] = key
        setAway(id, away[id] ?? 0)
    }

    /// Sending a message, opening a chat, or Jump to latest: back at the newest.
    func toBottom(_ id: UUID) {
        pendingJumps.removeValue(forKey: id)
        positions[id] = nil
        archivePositions[id] = nil
        unreadOpenings[id] = nil
        pins[id] = nil
        setAway(id, nil)
    }

    /// The person sent into `id` from anywhere (composer, choice card, Retry, steering, an approval): the chat is back at
    /// its newest and follows, and its view goes there at its next arrival or layout, as the composer's `latest()` does.
    func personSent(_ id: UUID) { toBottom(id); sent.insert(id) }
    /// `id` was sent into by the person and its view has not gone to the newest yet.
    func returnsToNewest(_ id: UUID) -> Bool { sent.contains(id) }
    /// Taken once by the chat's view.
    func takeSent(_ id: UUID) -> Bool { sent.remove(id) != nil }

    /// "Jump to latest", plus " · N new"; nil at the bottom.
    func jumpLabel(_ id: UUID) -> String? {
        away[id].map { $0 > 0 ? "Jump to latest · \($0) new" : "Jump to latest" }
    }

    /// store.json form; absent while empty.
    var stored: [String: String]? {
        var result = Dictionary(uniqueKeysWithValues: positions.map { ($0.key.uuidString, $0.value.uuidString) })
        for (id, key) in archivePositions { result[id.uuidString] = "archive:" + key }
        return result.isEmpty ? nil : result
    }
    func restore(_ stored: [String: String]?) {
        positions.removeAll()
        archivePositions.removeAll()
        for (key, value) in stored ?? [:] {
            guard let conversation = UUID(uuidString: key) else { continue }
            if let message = UUID(uuidString: value) { positions[conversation] = message }
            else if value.hasPrefix("archive:") { archivePositions[conversation] = String(value.dropFirst("archive:".count)) }
        }
    }

    private func setAway(_ id: UUID, _ value: Int?) { if away[id] != value { away[id] = value } }
}

/// Whether a chat that follows its newest message stays at the bottom. Being away from the bottom is the person's
/// choice, never the layout's: rows measured after the scroll, a bubble swapped or merged, a page laid out a frame
/// later all move the bottom out of view, and the view goes back to it. Only scrolling up (wheel, trackpad, scroller,
/// keys) leaves the bottom; sending, Jump to latest or scrolling back down pins it again.
struct ChatPin: Equatable {
    enum Step: Equatable {
        /// Record what the view shows as the person's position (at the bottom, or where they scrolled to).
        case record
        /// The chat follows its newest message: scroll back to the bottom.
        case scrollToBottom
        /// As scrollToBottom, but the newest rows are not on the page: lay out the newest page first.
        case newestPage
        /// A text selection holds the view: neither move it nor count it as scrolled up.
        case hold
    }

    /// The person scrolled up since the chat was last at its bottom.
    private(set) var personScrolledUp = false

    /// A wheel, trackpad, scroller or key scroll by the person; `delta` > 0 moves towards older messages.
    mutating func scrolled(delta: CGFloat) { if delta > 0 { personScrolledUp = true } }

    /// Sending, Jump to latest, following an arrival, or another chat: at the newest.
    mutating func pinned() { personScrolledUp = false }

    /// What to do with a measured view. `following`: the chat is at its newest (not away, destination the newest).
    mutating func observed(atBottom: Bool, following: Bool, holds: Bool, hasLater: Bool) -> Step {
        if atBottom { personScrolledUp = false; return .record }
        guard following, !personScrolledUp else { return .record }
        if holds { return .hold }
        return hasLater ? .newestPage : .scrollToBottom
    }
}
