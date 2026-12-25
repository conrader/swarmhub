import Foundation

// MARK: - Bot Message Board Models

/// A single entry on the fleet-wide bot message board (`GET /api/fleet/board` and `GET /api/fleet/board/{id}`).
/// Decodes identically under both default snake_case `JSONDecoder` and `.convertFromSnakeCase`,
/// and encodes canonical snake_case keys matching `HerdrWorkspace/src/bots/board.rs`.
public struct FleetBoardEntry: Codable, Sendable, Equatable, Hashable, Identifiable {
    public enum State: String, Sendable, Equatable, Hashable, CaseIterable {
        case open
        case claimed
        case closed
    }

    public enum Urgency: String, Sendable, Equatable, Hashable {
        case normal
        case urgent
    }

    /// Server escalation thresholds mirrored from `HerdrWorkspace/src/bots/board.rs`.
    public static let normalOverdueMs: Int64 = 2 * 3_600 * 1_000
    public static let urgentOverdueMs: Int64 = 15 * 60 * 1_000

    public let id: Int64
    public let createdMs: Int64
    public let updatedMs: Int64
    public let channel: String
    public let account: String
    public let messageRef: String
    public let threadID: String
    public let sender: String
    public let subject: String
    public let summary: String
    public let link: String
    public let urgency: String
    public let suggestedBots: [String]
    public let state: String
    public let postedBy: String
    public let postedByName: String
    public let claimedBy: String?
    public let claimedByName: String?
    public let claimedMs: Int64?
    public let closedBy: String?
    public let closedByName: String?
    public let closedMs: Int64?
    public let closeReason: String?
    public let escalatedMs: Int64?

    public enum CodingKeys: String, CodingKey {
        case id
        case createdMs = "created_ms"
        case updatedMs = "updated_ms"
        case channel
        case account
        case messageRef = "message_ref"
        case threadID = "thread_id"
        case sender
        case subject
        case summary
        case link
        case urgency
        case suggestedBots = "suggested_bots"
        case state
        case postedBy = "posted_by"
        case postedByName = "posted_by_name"
        case claimedBy = "claimed_by"
        case claimedByName = "claimed_by_name"
        case claimedMs = "claimed_ms"
        case closedBy = "closed_by"
        case closedByName = "closed_by_name"
        case closedMs = "closed_ms"
        case closeReason = "close_reason"
        case escalatedMs = "escalated_ms"
    }

    public init(
        id: Int64,
        createdMs: Int64 = 0,
        updatedMs: Int64 = 0,
        channel: String,
        account: String = "",
        messageRef: String = "",
        threadID: String = "",
        sender: String,
        subject: String = "",
        summary: String,
        link: String = "",
        urgency: String = "normal",
        suggestedBots: [String] = [],
        state: String = "open",
        postedBy: String = "",
        postedByName: String = "",
        claimedBy: String? = nil,
        claimedByName: String? = nil,
        claimedMs: Int64? = nil,
        closedBy: String? = nil,
        closedByName: String? = nil,
        closedMs: Int64? = nil,
        closeReason: String? = nil,
        escalatedMs: Int64? = nil
    ) {
        self.id = id
        self.createdMs = createdMs
        self.updatedMs = updatedMs
        self.channel = channel
        self.account = account
        self.messageRef = messageRef
        self.threadID = threadID
        self.sender = sender
        self.subject = subject
        self.summary = summary
        self.link = link
        self.urgency = urgency
        self.suggestedBots = suggestedBots
        self.state = state
        self.postedBy = postedBy
        self.postedByName = postedByName
        self.claimedBy = claimedBy
        self.claimedByName = claimedByName
        self.claimedMs = claimedMs
        self.closedBy = closedBy
        self.closedByName = closedByName
        self.closedMs = closedMs
        self.closeReason = closeReason
        self.escalatedMs = escalatedMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(Int64.self, "id")
        createdMs = try c.decodeWireIfPresent(Int64.self, "created_ms") ?? 0
        updatedMs = try c.decodeWireIfPresent(Int64.self, "updated_ms") ?? createdMs
        channel = try c.decodeWireIfPresent(String.self, "channel") ?? ""
        account = try c.decodeWireIfPresent(String.self, "account") ?? ""
        messageRef = try c.decodeWireIfPresent(String.self, "message_ref") ?? ""
        threadID = try c.decodeWireIfPresent(String.self, "thread_id") ?? ""
        sender = try c.decodeWireIfPresent(String.self, "sender") ?? ""
        subject = try c.decodeWireIfPresent(String.self, "subject") ?? ""
        summary = try c.decodeWireIfPresent(String.self, "summary") ?? ""
        link = try c.decodeWireIfPresent(String.self, "link") ?? ""
        urgency = try c.decodeWireIfPresent(String.self, "urgency") ?? "normal"
        suggestedBots = try c.decodeWireIfPresent([String].self, "suggested_bots") ?? []
        state = try c.decodeWireIfPresent(String.self, "state") ?? "open"
        postedBy = try c.decodeWireIfPresent(String.self, "posted_by") ?? ""
        postedByName = try c.decodeWireIfPresent(String.self, "posted_by_name") ?? postedBy
        claimedBy = try c.decodeWireIfPresent(String.self, "claimed_by")
        claimedByName = try c.decodeWireIfPresent(String.self, "claimed_by_name")
        claimedMs = try c.decodeWireIfPresent(Int64.self, "claimed_ms")
        closedBy = try c.decodeWireIfPresent(String.self, "closed_by")
        closedByName = try c.decodeWireIfPresent(String.self, "closed_by_name")
        closedMs = try c.decodeWireIfPresent(Int64.self, "closed_ms")
        closeReason = try c.decodeWireIfPresent(String.self, "close_reason")
        escalatedMs = try c.decodeWireIfPresent(Int64.self, "escalated_ms")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(createdMs, forKey: .createdMs)
        try c.encode(updatedMs, forKey: .updatedMs)
        try c.encode(channel, forKey: .channel)
        try c.encode(account, forKey: .account)
        try c.encode(messageRef, forKey: .messageRef)
        try c.encode(threadID, forKey: .threadID)
        try c.encode(sender, forKey: .sender)
        try c.encode(subject, forKey: .subject)
        try c.encode(summary, forKey: .summary)
        try c.encode(link, forKey: .link)
        try c.encode(urgency, forKey: .urgency)
        try c.encode(suggestedBots, forKey: .suggestedBots)
        try c.encode(state, forKey: .state)
        try c.encode(postedBy, forKey: .postedBy)
        try c.encode(postedByName, forKey: .postedByName)
        try c.encodeIfPresent(claimedBy, forKey: .claimedBy)
        try c.encodeIfPresent(claimedByName, forKey: .claimedByName)
        try c.encodeIfPresent(claimedMs, forKey: .claimedMs)
        try c.encodeIfPresent(closedBy, forKey: .closedBy)
        try c.encodeIfPresent(closedByName, forKey: .closedByName)
        try c.encodeIfPresent(closedMs, forKey: .closedMs)
        try c.encodeIfPresent(closeReason, forKey: .closeReason)
        try c.encodeIfPresent(escalatedMs, forKey: .escalatedMs)
    }

    public var parsedState: State {
        State(rawValue: state.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .open
    }

    public var parsedUrgency: Urgency {
        Urgency(rawValue: urgency.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .normal
    }

    public var isWaiting: Bool { parsedState == .open }
    public var isClaimed: Bool { parsedState == .claimed }
    public var isClosed: Bool { parsedState == .closed }
    public var isUrgent: Bool { parsedUrgency == .urgent }

    /// Ordering rank matching `HerdrWorkspace/src/bots/board.rs`: Waiting (0) -> Claimed (1) -> Closed (2).
    public var stateRank: Int {
        switch parsedState {
        case .open: 0
        case .claimed: 1
        case .closed: 2
        }
    }

    /// True when an open entry has waited past the escalation threshold (15 min urgent, 2 h normal) or was escalated by the server.
    public func isOverdue(nowMs: Int64) -> Bool {
        guard isWaiting else { return false }
        if escalatedMs != nil { return true }
        let threshold = isUrgent ? Self.urgentOverdueMs : Self.normalOverdueMs
        return nowMs - createdMs >= threshold
    }

    /// How long the entry has waited (or waited before being claimed/closed), clamped to >= 0 ms.
    public func waitingDurationMs(nowMs: Int64) -> Int64 {
        switch parsedState {
        case .open:
            return max(0, nowMs - createdMs)
        case .claimed:
            let endMs = claimedMs ?? nowMs
            return max(0, endMs - createdMs)
        case .closed:
            if let endMs = claimedMs ?? closedMs {
                return max(0, endMs - createdMs)
            }
            return 0
        }
    }

    /// Primary row title: subject when present, otherwise summary.
    public var headline: String {
        let trimmedSubject = subject.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedSubject.isEmpty { return trimmedSubject }
        return summary.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Secondary summary shown under the headline when both subject and summary are present and distinct.
    public var secondarySummary: String? {
        let trimmedSubject = subject.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSummary = summary.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedSubject.isEmpty, !trimmedSummary.isEmpty, trimmedSubject != trimmedSummary else {
            return nil
        }
        return trimmedSummary
    }

    /// Display name of the bot that currently holds (or held) the claim, if any.
    public var ownerDisplayName: String? {
        if let name = claimedByName?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        if let id = claimedBy?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty {
            return id
        }
        return nil
    }

    /// Display name of the bot that closed the entry, if any.
    public var closerDisplayName: String? {
        if let name = closedByName?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        if let id = closedBy?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty {
            return id
        }
        return nil
    }

    /// Display name of the bot that posted the entry.
    public var posterDisplayName: String {
        let name = postedByName.trimmingCharacters(in: .whitespacesAndNewlines)
        return name.isEmpty ? postedBy.trimmingCharacters(in: .whitespacesAndNewlines) : name
    }

    /// Human-readable localized channel label.
    public func channelLabel(locale: String? = nil) -> String {
        switch channel.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "email", "mail": SwarmHubL10n.tr("Email", locale: locale)
        case "whatsapp": SwarmHubL10n.tr("WhatsApp", locale: locale)
        case "telegram": SwarmHubL10n.tr("Telegram", locale: locale)
        case "wechat": SwarmHubL10n.tr("WeChat", locale: locale)
        case "line": SwarmHubL10n.tr("LINE", locale: locale)
        case "messenger": SwarmHubL10n.tr("Messenger", locale: locale)
        case "slack": SwarmHubL10n.tr("Slack", locale: locale)
        case let other where !other.isEmpty: other.capitalized
        default: ""
        }
    }

    public func stateLabel(locale: String? = nil) -> String {
        switch parsedState {
        case .open: SwarmHubL10n.tr("Waiting", locale: locale)
        case .claimed: SwarmHubL10n.tr("Claimed", locale: locale)
        case .closed: SwarmHubL10n.tr("Closed", locale: locale)
        }
    }

    /// Canonical ordering matching server order: Waiting -> Claimed -> Closed, newest first within each state.
    public static func sorted(_ entries: [FleetBoardEntry]) -> [FleetBoardEntry] {
        entries.sorted { lhs, rhs in
            if lhs.stateRank != rhs.stateRank { return lhs.stateRank < rhs.stateRank }
            if lhs.createdMs != rhs.createdMs { return lhs.createdMs > rhs.createdMs }
            return lhs.id > rhs.id
        }
    }
}

/// Counts per state returned by `GET /api/fleet/board`.
public struct FleetBoardCounts: Codable, Sendable, Equatable {
    public let open: Int
    public let claimed: Int
    public let closed: Int

    public init(open: Int = 0, claimed: Int = 0, closed: Int = 0) {
        self.open = open
        self.claimed = claimed
        self.closed = closed
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        open = try c.decodeWireIfPresent(Int.self, "open") ?? 0
        claimed = try c.decodeWireIfPresent(Int.self, "claimed") ?? 0
        closed = try c.decodeWireIfPresent(Int.self, "closed") ?? 0
    }
}

/// Snapshot decoded from `GET /api/fleet/board`.
public struct FleetBoardSnapshot: Codable, Sendable, Equatable {
    public var generatedMs: Int64
    public var counts: FleetBoardCounts
    public var entries: [FleetBoardEntry]

    public enum CodingKeys: String, CodingKey {
        case generatedMs = "generated_ms"
        case counts
        case entries
    }

    public init(
        generatedMs: Int64 = 0,
        counts: FleetBoardCounts = FleetBoardCounts(),
        entries: [FleetBoardEntry] = []
    ) {
        self.generatedMs = generatedMs
        self.counts = counts
        self.entries = entries
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        generatedMs = try c.decodeWireIfPresent(Int64.self, "generated_ms") ?? 0
        counts = try c.decodeWireIfPresent(FleetBoardCounts.self, "counts") ?? FleetBoardCounts()
        entries = try c.decodeWireIfPresent([FleetBoardEntry].self, "entries") ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(generatedMs, forKey: .generatedMs)
        try c.encode(counts, forKey: .counts)
        try c.encode(entries, forKey: .entries)
    }

    public var isEmpty: Bool { entries.isEmpty }
    public var waitingCount: Int { counts.open }

    public func groupedSections() -> [FleetBoardGroup<FleetBoardEntry>] {
        FleetBoardGrouping.group(FleetBoardEntry.sorted(entries), entry: { $0 })
    }

    /// Structural equality ignoring `generatedMs` so repeat polls with unchanged board entries avoid redraw churn.
    public func contentEquals(_ other: FleetBoardSnapshot) -> Bool {
        counts == other.counts && entries == other.entries
    }
}

/// A single change-history event for a board entry (`GET /api/fleet/board/{id}`).
public struct FleetBoardHistoryItem: Codable, Sendable, Equatable, Hashable, Identifiable {
    public enum Action: Equatable, Hashable, Sendable {
        case posted
        case claimed
        case released
        case closed
        case escalated
        case imported
        case other(String)
    }

    public let id: Int64
    public let entryID: Int64
    public let action: String
    public let actor: String
    public let actorName: String
    public let detail: String
    public let atMs: Int64

    public enum CodingKeys: String, CodingKey {
        case id
        case entryID = "entry_id"
        case action
        case actor
        case actorName = "actor_name"
        case detail
        case atMs = "at_ms"
    }

    public init(
        id: Int64,
        entryID: Int64,
        action: String,
        actor: String,
        actorName: String,
        detail: String = "",
        atMs: Int64
    ) {
        self.id = id
        self.entryID = entryID
        self.action = action
        self.actor = actor
        self.actorName = actorName
        self.detail = detail
        self.atMs = atMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(Int64.self, "id")
        entryID = try c.decodeWireIfPresent(Int64.self, "entry_id") ?? 0
        action = try c.decodeWireIfPresent(String.self, "action") ?? ""
        actor = try c.decodeWireIfPresent(String.self, "actor") ?? ""
        actorName = try c.decodeWireIfPresent(String.self, "actor_name") ?? actor
        detail = try c.decodeWireIfPresent(String.self, "detail") ?? ""
        atMs = try c.decodeWireIfPresent(Int64.self, "at_ms") ?? 0
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(entryID, forKey: .entryID)
        try c.encode(action, forKey: .action)
        try c.encode(actor, forKey: .actor)
        try c.encode(actorName, forKey: .actorName)
        try c.encode(detail, forKey: .detail)
        try c.encode(atMs, forKey: .atMs)
    }

    public var parsedAction: Action {
        switch action.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "posted": .posted
        case "claimed": .claimed
        case "released": .released
        case "closed": .closed
        case "escalated": .escalated
        case "imported": .imported
        case let other: .other(other)
        }
    }

    public func actionLabel(locale: String? = nil) -> String {
        switch parsedAction {
        case .posted: SwarmHubL10n.tr("Posted", locale: locale)
        case .claimed: SwarmHubL10n.tr("Claimed", locale: locale)
        case .released: SwarmHubL10n.tr("Released", locale: locale)
        case .closed: SwarmHubL10n.tr("Closed", locale: locale)
        case .escalated: SwarmHubL10n.tr("Escalated", locale: locale)
        case .imported: SwarmHubL10n.tr("Imported", locale: locale)
        case .other(let raw): raw.isEmpty ? "" : raw.capitalized
        }
    }

    public var symbolName: String {
        switch parsedAction {
        case .posted: "tray.and.arrow.down"
        case .claimed: "person.crop.circle.badge.checkmark"
        case .released: "arrow.uturn.backward.circle"
        case .closed: "checkmark.circle.fill"
        case .escalated: "clock.badge.exclamationmark"
        case .imported: "square.and.arrow.down"
        case .other: "circle.fill"
        }
    }

    public var displayActorName: String {
        let name = actorName.trimmingCharacters(in: .whitespacesAndNewlines)
        return name.isEmpty ? actor.trimmingCharacters(in: .whitespacesAndNewlines) : name
    }
}

/// Response decoded from `GET /api/fleet/board/{id}`.
public struct FleetBoardEntryDetail: Codable, Sendable, Equatable {
    public let entry: FleetBoardEntry
    public let history: [FleetBoardHistoryItem]

    public init(entry: FleetBoardEntry, history: [FleetBoardHistoryItem] = []) {
        self.entry = entry
        self.history = history
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        entry = try c.decodeWire(FleetBoardEntry.self, "entry")
        history = try c.decodeWireIfPresent([FleetBoardHistoryItem].self, "history") ?? []
    }
}

// MARK: - Message Board Grouping & Presentation Helpers

/// Canonical board sections: Waiting -> Claimed -> Closed (collapsed by default).
public enum FleetBoardSection: Int, CaseIterable, Sendable, Equatable, Hashable, Identifiable {
    case waiting = 0
    case claimed = 1
    case closed = 2

    public var id: Int { rawValue }

    public var collapsedByDefault: Bool { self == .closed }

    public var symbolName: String {
        switch self {
        case .waiting: "clock"
        case .claimed: "person.crop.circle.badge.checkmark"
        case .closed: "checkmark.circle"
        }
    }

    public func title(locale: String? = nil) -> String {
        switch self {
        case .waiting: SwarmHubL10n.tr("Waiting", locale: locale)
        case .claimed: SwarmHubL10n.tr("Claimed", locale: locale)
        case .closed: SwarmHubL10n.tr("Closed", locale: locale)
        }
    }

    public static func from(state: FleetBoardEntry.State) -> FleetBoardSection {
        switch state {
        case .open: .waiting
        case .claimed: .claimed
        case .closed: .closed
        }
    }
}

/// A grouped section of board entries (`Waiting`, `Claimed`, or `Closed`).
public struct FleetBoardGroup<Item: Sendable>: Identifiable, Sendable {
    public let section: FleetBoardSection
    public let items: [Item]

    public var id: FleetBoardSection { section }
    public var collapsedByDefault: Bool { section.collapsedByDefault }
    public var symbolName: String { section.symbolName }
    public var title: String { section.title() }

    public init(section: FleetBoardSection, items: [Item]) {
        self.section = section
        self.items = items
    }
}

extension FleetBoardGroup: Equatable where Item: Equatable {}

/// Shared pure-Swift grouping helper for Message Board lists across macOS and iOS.
public enum FleetBoardGrouping {
    /// Groups arbitrary board-entry-bearing items in canonical `Waiting` -> `Claimed` -> `Closed` order,
    /// omitting empty sections and preserving item ordering within each group.
    public static func group<Item: Sendable>(
        _ items: [Item],
        entry extract: (Item) -> FleetBoardEntry
    ) -> [FleetBoardGroup<Item>] {
        var buckets: [FleetBoardSection: [Item]] = [:]
        for item in items {
            let section = FleetBoardSection.from(state: extract(item).parsedState)
            buckets[section, default: []].append(item)
        }
        return FleetBoardSection.allCases.compactMap { section in
            guard let rows = buckets[section], !rows.isEmpty else { return nil }
            return FleetBoardGroup(section: section, items: rows)
        }
    }
}

/// Pure, unit-testable presentation helpers for Message Board rows and details.
public enum FleetBoardPresentation {
    /// Formats a wait duration in milliseconds into concise localized text (`< 1 min`, `14 min`, `2 h 15 min`, `3 d 4 h`).
    public static func formatDuration(ms: Int64, locale: String? = nil) -> String {
        let clampedSeconds = max(0, ms) / 1_000
        if clampedSeconds < 60 {
            return SwarmHubL10n.tr("< 1 min", locale: locale)
        }
        let totalMinutes = clampedSeconds / 60
        if totalMinutes < 60 {
            return SwarmHubL10n.tr("%lld min", totalMinutes, locale: locale)
        }
        let totalHours = totalMinutes / 60
        let remMinutes = totalMinutes % 60
        if totalHours < 24 {
            if remMinutes == 0 {
                return SwarmHubL10n.tr("%lld h", totalHours, locale: locale)
            }
            return SwarmHubL10n.tr("%lld h %lld min", totalHours, remMinutes, locale: locale)
        }
        let days = totalHours / 24
        let remHours = totalHours % 24
        if remHours == 0 {
            return SwarmHubL10n.tr("%lld d", days, locale: locale)
        }
        return SwarmHubL10n.tr("%lld d %lld h", days, remHours, locale: locale)
    }

    /// Waiting-time label for a board entry: `"Waiting 18 min"` while open, `"Waited 18 min"` once claimed or closed.
    public static func waitingLabel(for entry: FleetBoardEntry, nowMs: Int64, locale: String? = nil) -> String {
        let duration = formatDuration(ms: entry.waitingDurationMs(nowMs: nowMs), locale: locale)
        if entry.isWaiting {
            return SwarmHubL10n.tr("Waiting %@", duration, locale: locale)
        }
        return SwarmHubL10n.tr("Waited %@", duration, locale: locale)
    }

    /// Text describing which bot currently holds or closed the entry, or `"Unclaimed"` for open entries.
    public static func ownerLabel(for entry: FleetBoardEntry, locale: String? = nil) -> String {
        if let owner = entry.ownerDisplayName {
            return SwarmHubL10n.tr("Claimed by %@", owner, locale: locale)
        }
        if entry.isClosed, let closer = entry.closerDisplayName {
            return SwarmHubL10n.tr("Closed by %@", closer, locale: locale)
        }
        return SwarmHubL10n.tr("Unclaimed", locale: locale)
    }

    /// History timeline row headline, e.g. `"Claimed · Logistics"` or `"Posted · Comms"`.
    public static func historyHeadline(for item: FleetBoardHistoryItem, locale: String? = nil) -> String {
        let action = item.actionLabel(locale: locale)
        let actor = item.displayActorName
        if actor.isEmpty { return action }
        if action.isEmpty { return actor }
        return "\(action) · \(actor)"
    }

    /// Optional cleaned detail line for a history timeline item (suppresses redundant `"normal"` on `"posted"`).
    public static func historyDetailText(for item: FleetBoardHistoryItem, locale: String? = nil) -> String? {
        let trimmed = item.detail.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        if item.parsedAction == .posted {
            if trimmed.caseInsensitiveCompare("normal") == .orderedSame { return nil }
            if trimmed.caseInsensitiveCompare("urgent") == .orderedSame {
                return SwarmHubL10n.tr("Urgent", locale: locale)
            }
        }
        return trimmed
    }

    /// Count summary for section headers and VoiceOver (`"1 entry"` / `"3 entries"`).
    public static func entryCountLabel(_ count: Int, locale: String? = nil) -> String {
        count == 1
            ? SwarmHubL10n.tr("1 entry", locale: locale)
            : SwarmHubL10n.tr("%lld entries", Int64(count), locale: locale)
    }

    /// Complete VoiceOver description for a board list row, naming urgent/overdue status in text.
    public static func rowAccessibilityLabel(for entry: FleetBoardEntry, nowMs: Int64, locale: String? = nil) -> String {
        var parts: [String] = []
        if entry.isUrgent {
            parts.append(SwarmHubL10n.tr("Urgent", locale: locale))
        }
        if entry.isOverdue(nowMs: nowMs) {
            parts.append(SwarmHubL10n.tr("Overdue", locale: locale))
        }
        let sender = entry.sender.trimmingCharacters(in: .whitespacesAndNewlines)
        if !sender.isEmpty {
            parts.append(sender)
        }
        let headline = entry.headline
        if !headline.isEmpty {
            parts.append(headline)
        }
        let channel = entry.channelLabel(locale: locale)
        if !channel.isEmpty {
            parts.append(channel)
        }
        parts.append(waitingLabel(for: entry, nowMs: nowMs, locale: locale))
        if entry.isWaiting {
            parts.append(SwarmHubL10n.tr("Unclaimed", locale: locale))
        } else {
            parts.append(ownerLabel(for: entry, locale: locale))
        }
        return parts.joined(separator: ", ")
    }
}
