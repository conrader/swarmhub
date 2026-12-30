import Foundation

// MARK: - Live Checklist Steps

/// Status of a single step in an agent's live turn checklist.
public enum TodoStepStatus: String, Codable, Sendable, Equatable, Hashable {
    case pending
    case inProgress = "in_progress"
    case done
    case skipped
    case failed
    /// The work ended before this step was done; only in lists that are over (`TurnPlan`).
    case unfinished

    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = Self.parse(raw)
    }

    public static func parse(_ raw: String) -> TodoStepStatus {
        TodoStepStatus(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .pending
    }

    public var symbolName: String {
        switch self {
        case .pending: "circle"
        case .inProgress: "circle.inset.filled"
        case .done: "checkmark.circle.fill"
        case .skipped: "minus.circle"
        case .failed: "xmark.circle.fill"
        case .unfinished: "circle"
        }
    }

    public var label: String { label(locale: nil) }

    public func label(locale: String?) -> String {
        switch self {
        case .pending: SwarmHubL10n.tr("Pending", locale: locale)
        case .inProgress: SwarmHubL10n.tr("In progress", locale: locale)
        case .done: SwarmHubL10n.tr("Done", locale: locale)
        case .skipped: SwarmHubL10n.tr("Skipped", locale: locale)
        case .failed: SwarmHubL10n.tr("Failed", locale: locale)
        case .unfinished: SwarmHubL10n.tr("Not finished", locale: locale)
        }
    }

    public var isDone: Bool { self == .done }
    public var isInProgress: Bool { self == .inProgress }
    public var isSkipped: Bool { self == .skipped }
    public var isFailed: Bool { self == .failed }
    public var isTerminal: Bool { self == .done || self == .skipped || self == .failed }
}

/// Typed live-turn checklist step decoded from `/api/history/.../draft`.
public struct TodoStep: Codable, Sendable, Equatable, Hashable {
    public typealias Status = TodoStepStatus

    public let title: String
    public let status: Status

    public init(title: String, status: Status) {
        self.title = title
        self.status = status
    }
}

public extension Array where Element == TodoStep {
    var completedCount: Int { reduce(0) { $0 + ($1.status == .done ? 1 : 0) } }
    var activeStep: TodoStep? { first { $0.status == .inProgress } ?? first { $0.status == .pending } }
    var hasInProgress: Bool { contains { $0.status == .inProgress } }
    var hasFailed: Bool { contains { $0.status == .failed } }
    var allFinished: Bool { !isEmpty && allSatisfy { $0.status.isTerminal } }

    /// Compact single-line summary for the collapsed checklist banner, e.g. `"2/4 · Build release"`.
    var summaryLine: String {
        let progress = "\(completedCount)/\(count)"
        if let current = first(where: { $0.status == .inProgress }) {
            return "\(progress) · \(current.title)"
        }
        if let failed = first(where: { $0.status == .failed }) {
            return "\(progress) · \(failed.title)"
        }
        if let next = first(where: { $0.status == .pending }) {
            return "\(progress) · \(next.title)"
        }
        if !isEmpty {
            return "\(progress) · \(SwarmHubL10n.tr("All done"))"
        }
        return progress
    }
}

/// Wire-string live checklist step preserving the raw status string returned by HerdrWorkspace.
public struct HerdrTodoStep: Codable, Sendable, Equatable, Hashable {
    public typealias Status = TodoStepStatus

    public let title: String
    public let status: String

    public init(title: String, status: String) {
        self.title = title
        self.status = status
    }

    public var parsedStatus: Status {
        Status.parse(status)
    }

    public var isDone: Bool { parsedStatus == .done }
    public var isInProgress: Bool { parsedStatus == .inProgress }
    public var isSkipped: Bool { parsedStatus == .skipped }
    public var isFailed: Bool { parsedStatus == .failed }
}

public extension Collection where Element == HerdrTodoStep {
    var doneCount: Int { filter(\.isDone).count }
    var totalCount: Int { count }
    var activeTitle: String? { first(where: \.isInProgress)?.title }
}

/// Response from `GET /api/history/{core}/{address}/{created_ms}/draft`.
public struct DraftPreview: Codable, Sendable, Equatable {
    public struct Draft: Codable, Sendable, Equatable {
        public let text: String

        public init(text: String) {
            self.text = text
        }
    }

    public var draft: Draft?
    public var steps: [TodoStep]
    public var plan: TurnPlan?

    public enum CodingKeys: String, CodingKey {
        case draft
        case steps
        case plan
    }

    public init(draft: Draft? = nil, steps: [TodoStep] = [], plan: TurnPlan? = nil) {
        self.draft = draft
        self.steps = steps
        self.plan = plan
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        draft = try container.decodeIfPresent(Draft.self, forKey: .draft)
        steps = try container.decodeIfPresent([TodoStep].self, forKey: .steps) ?? []
        plan = try container.decodeIfPresent(TurnPlan.self, forKey: .plan)
    }
}

// MARK: - Tracked Per-Bot Todos

/// What a waiting todo waits for and when its bot looks at it again (`waiting` in the server's todo).
public struct FleetTodoWait: Codable, Sendable, Equatable {
    /// A person, a date, another todo or an event, in the bot's words.
    public let what: String
    /// The next check as `yyyy-MM-dd` or `yyyy-MM-dd HH:mm`, in the person's time zone.
    public let next: String
    public let nextMs: Int64
    /// The todo it waits for, if it waits for one.
    public let todoID: Int?
    public let sinceMs: Int64

    public enum CodingKeys: String, CodingKey {
        case what = "for"
        case next
        case nextMs = "next_ms"
        case todoID = "todo_id"
        case sinceMs = "since_ms"
    }

    public init(what: String, next: String, nextMs: Int64 = 0, todoID: Int? = nil, sinceMs: Int64 = 0) {
        self.what = what
        self.next = next
        self.nextMs = nextMs
        self.todoID = todoID
        self.sinceMs = sinceMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        what = try c.decodeWireIfPresent(String.self, "for") ?? ""
        next = try c.decodeWireIfPresent(String.self, "next") ?? ""
        nextMs = try c.decodeWireIfPresent(Int64.self, "next_ms") ?? 0
        todoID = try c.decodeWireIfPresent(Int.self, "todo_id")
        sinceMs = try c.decodeWireIfPresent(Int64.self, "since_ms") ?? 0
    }

    /// The next check as the person writes dates. It is read as the wall-clock time the server sent, so a device in
    /// another time zone never shows the day before.
    public func nextCheckText(locale: Locale = .autoupdatingCurrent) -> String? {
        let text = next.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return nil }
        let numbers = text.split(whereSeparator: { "-: T".contains($0) }).map { Int($0) }
        guard numbers.count == 3 || numbers.count == 5, let zone = TimeZone(secondsFromGMT: 0),
              let year = numbers[0], let month = numbers[1], let day = numbers[2] else { return text }
        let hasTime = numbers.count == 5
        let hour: Int
        let minute: Int
        if hasTime {
            guard let parsedHour = numbers[3], let parsedMinute = numbers[4] else { return text }
            hour = parsedHour
            minute = parsedMinute
        } else {
            hour = 0
            minute = 0
        }
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = zone
        let parts = DateComponents(year: year, month: month, day: day, hour: hour, minute: minute)
        guard parts.isValidDate(in: calendar), let date = calendar.date(from: parts) else { return text }
        return date.formatted(Date.FormatStyle(
            date: .abbreviated, time: hasTime ? .shortened : .omitted,
            locale: locale, calendar: calendar, timeZone: zone
        ))
    }
}

/// A tracked per-bot task queue item (`bot_todos`), shared across macOS and iOS.
/// Decodes identically under default snake_case `JSONDecoder` and `.convertFromSnakeCase`,
/// and encodes canonical snake_case keys expected by HerdrWorkspace.
public struct FleetBotTodo: Codable, Sendable, Equatable, Identifiable {
    public enum Status: String, Sendable, Equatable {
        case queued
        case inProgress = "in_progress"
        case inReview = "in_review"
        /// Parked by its bot until a person, a date, another todo or an event (`waiting`). Not open work.
        case waiting
        case done
        case failed
        case dismissed
        /// A status only a newer server knows. It stays visible, but never as `queued`.
        case unknown
    }

    public enum Source: String, Sendable, Equatable {
        case helper
        case bot
        case user
    }

    public let id: Int
    public let botID: String
    public let botName: String
    public let title: String
    public let status: String
    public let source: String
    public let helperLaunch: Int?
    public let helperName: String?
    public let eta: String?
    public let detail: String?
    public let createdMs: Int64
    public let updatedMs: Int64
    public let completedMs: Int64?
    public let parentID: Int?
    public let sortOrder: Int
    public let dependsOn: [Int]
    public let blockedBy: [Int]
    /// Set while the status is `waiting`. Servers before 0.2.170 never send it.
    public let waiting: FleetTodoWait?
    public let dismissReason: String?
    /// When the server closed the todo by itself, such as an answered short question. Reopening it is the undo.
    public let autoClosedMs: Int64?
    /// Where the todo comes from, such as `journal:812` for a person's message.
    public let externalRef: String?

    public var parsedStatus: Status {
        Status(rawValue: status.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .unknown
    }

    public var parsedSource: Source {
        Source(rawValue: source.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .user
    }

    public var isFailed: Bool { parsedStatus == .failed }
    public var isInReview: Bool { parsedStatus == .inReview }
    public var isInProgress: Bool { parsedStatus == .inProgress }
    public var isQueued: Bool { parsedStatus == .queued }
    public var isWaiting: Bool { parsedStatus == .waiting }
    /// Done by a rule of the server and not by its bot, so the apps offer to open it again.
    public var closedByItself: Bool { parsedStatus == .done && autoClosedMs != nil }
    public var isUnknown: Bool { parsedStatus == .unknown }
    public var isDone: Bool { parsedStatus == .done }
    public var isDismissed: Bool { parsedStatus == .dismissed }
    /// Not closed. A waiting todo is open too, but it is no work for now: see `isActionable`.
    public var isOpen: Bool { !isDone && !isDismissed }
    /// Open work, which the badge counts: everything open except what waits.
    public var isActionable: Bool { isOpen && !isWaiting }
    /// Open, but nobody works on it now.
    public var isNotStarted: Bool { isQueued || isWaiting || isUnknown }

    public var isBlocked: Bool { isOpen && !blockedBy.isEmpty }
    public var isReady: Bool { isQueued && blockedBy.isEmpty }
    public var isApprovalGate: Bool { isInReview && parsedSource != .helper }

    /// The time of the next check, for sorting; without one a waiting todo comes last.
    public var nextCheckMs: Int64 {
        guard let next = waiting?.nextMs, next > 0 else { return .max }
        return next
    }

    public var priorityRank: Int {
        switch parsedStatus {
        case .failed: 0
        case .inReview: 1
        case .inProgress: 2
        case .queued: 3
        case .unknown: 4
        case .waiting: 5
        case .done: 6
        case .dismissed: 7
        }
    }

    public var statusLabel: String {
        switch parsedStatus {
        case .failed: SwarmHubL10n.tr("Failed")
        case .inReview: SwarmHubL10n.tr("In review")
        case .inProgress: SwarmHubL10n.tr("In progress")
        case .queued: SwarmHubL10n.tr("Queued")
        case .unknown: SwarmHubL10n.tr("Unknown")
        case .waiting: SwarmHubL10n.tr("Waiting")
        case .done: SwarmHubL10n.tr("Done")
        case .dismissed: SwarmHubL10n.tr("Dismissed")
        }
    }

    public var symbolName: String {
        switch parsedStatus {
        case .failed: "exclamationmark.triangle.fill"
        case .inReview: "checkmark.shield"
        case .inProgress: parsedSource == .helper ? "bolt.circle.fill" : "circle.dotted"
        case .queued: "tray"
        case .unknown: "questionmark.circle"
        case .waiting: "hourglass"
        case .done: "checkmark.circle.fill"
        case .dismissed: "minus.circle"
        }
    }

    public var mentionToken: String {
        if let helperName = helperName?.trimmingCharacters(in: .whitespacesAndNewlines), !helperName.isEmpty {
            return "#helper-\(helperName)"
        }
        return "#todo-\(id)"
    }

    public enum CodingKeys: String, CodingKey {
        case id
        case botID = "bot_id"
        case botName = "bot_name"
        case title
        case status
        case source
        case helperLaunch = "helper_launch"
        case helperName = "helper_name"
        case eta
        case detail
        case createdMs = "created_ms"
        case updatedMs = "updated_ms"
        case completedMs = "completed_ms"
        case parentID = "parent_id"
        case sortOrder = "sort_order"
        case dependsOn = "depends_on"
        case blockedBy = "blocked_by"
        case waiting
        case dismissReason = "dismiss_reason"
        case autoClosedMs = "auto_closed_ms"
        case externalRef = "external_ref"
    }

    public init(
        id: Int,
        botID: String,
        botName: String,
        title: String,
        status: String,
        source: String,
        helperLaunch: Int? = nil,
        helperName: String? = nil,
        eta: String? = nil,
        detail: String? = nil,
        createdMs: Int64 = 0,
        updatedMs: Int64 = 0,
        completedMs: Int64? = nil,
        parentID: Int? = nil,
        sortOrder: Int = 0,
        dependsOn: [Int] = [],
        blockedBy: [Int] = [],
        waiting: FleetTodoWait? = nil,
        dismissReason: String? = nil,
        externalRef: String? = nil,
        autoClosedMs: Int64? = nil
    ) {
        self.id = id
        self.botID = botID
        self.botName = botName
        self.title = title
        self.status = status
        self.source = source
        self.helperLaunch = helperLaunch
        self.helperName = helperName
        self.eta = eta
        self.detail = detail
        self.createdMs = createdMs
        self.updatedMs = updatedMs
        self.completedMs = completedMs
        self.parentID = parentID
        self.sortOrder = sortOrder
        self.dependsOn = dependsOn
        self.blockedBy = blockedBy
        self.waiting = waiting
        self.dismissReason = dismissReason
        self.autoClosedMs = autoClosedMs
        self.externalRef = externalRef
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        id = try c.decodeWire(Int.self, "id")
        botID = try c.decodeWire(String.self, "bot_id")
        botName = try c.decodeWire(String.self, "bot_name")
        title = try c.decodeWire(String.self, "title")
        status = try c.decodeWireIfPresent(String.self, "status") ?? "queued"
        source = try c.decodeWireIfPresent(String.self, "source") ?? "user"
        helperLaunch = try c.decodeWireIfPresent(Int.self, "helper_launch")
        helperName = try c.decodeWireIfPresent(String.self, "helper_name")
        eta = try c.decodeWireIfPresent(String.self, "eta")
        detail = try c.decodeWireIfPresent(String.self, "detail")
        createdMs = try c.decodeWireIfPresent(Int64.self, "created_ms") ?? 0
        updatedMs = try c.decodeWireIfPresent(Int64.self, "updated_ms") ?? 0
        completedMs = try c.decodeWireIfPresent(Int64.self, "completed_ms")
        parentID = try c.decodeWireIfPresent(Int.self, "parent_id")
        sortOrder = try c.decodeWireIfPresent(Int.self, "sort_order") ?? 0
        dependsOn = try c.decodeWireIfPresent([Int].self, "depends_on") ?? []
        blockedBy = try c.decodeWireIfPresent([Int].self, "blocked_by") ?? []
        // One todo with a wait of another shape must not empty the whole list.
        waiting = try? c.decodeWireIfPresent(FleetTodoWait.self, "waiting")
        dismissReason = try? c.decodeWireIfPresent(String.self, "dismiss_reason")
        autoClosedMs = try? c.decodeWireIfPresent(Int64.self, "auto_closed_ms")
        externalRef = try? c.decodeWireIfPresent(String.self, "external_ref")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(botID, forKey: .botID)
        try c.encode(botName, forKey: .botName)
        try c.encode(title, forKey: .title)
        try c.encode(status, forKey: .status)
        try c.encode(source, forKey: .source)
        try c.encodeIfPresent(helperLaunch, forKey: .helperLaunch)
        try c.encodeIfPresent(helperName, forKey: .helperName)
        try c.encodeIfPresent(eta, forKey: .eta)
        try c.encodeIfPresent(detail, forKey: .detail)
        try c.encode(createdMs, forKey: .createdMs)
        try c.encode(updatedMs, forKey: .updatedMs)
        try c.encodeIfPresent(completedMs, forKey: .completedMs)
        try c.encodeIfPresent(parentID, forKey: .parentID)
        try c.encode(sortOrder, forKey: .sortOrder)
        try c.encode(dependsOn, forKey: .dependsOn)
        try c.encode(blockedBy, forKey: .blockedBy)
        try c.encodeIfPresent(waiting, forKey: .waiting)
        try c.encodeIfPresent(dismissReason, forKey: .dismissReason)
        try c.encodeIfPresent(autoClosedMs, forKey: .autoClosedMs)
        try c.encodeIfPresent(externalRef, forKey: .externalRef)
    }

    /// Canonical priority ordering shared across macOS and iOS:
    /// `failed` → `in_review` → `in_progress` → `queued` → `unknown` → `waiting` → `done` → `dismissed`.
    /// Waiting todos come in the order of their next check.
    public static func sorted(_ todos: [FleetBotTodo]) -> [FleetBotTodo] {
        todos.sorted { lhs, rhs in
            if lhs.priorityRank != rhs.priorityRank {
                return lhs.priorityRank < rhs.priorityRank
            }
            if lhs.isQueued {
                if lhs.createdMs != rhs.createdMs { return lhs.createdMs < rhs.createdMs }
                return lhs.id < rhs.id
            }
            if lhs.isWaiting {
                if lhs.nextCheckMs != rhs.nextCheckMs { return lhs.nextCheckMs < rhs.nextCheckMs }
                return lhs.id < rhs.id
            }
            if lhs.updatedMs != rhs.updatedMs { return lhs.updatedMs > rhs.updatedMs }
            return lhs.id > rhs.id
        }
    }
}

/// Response from `POST /api/bots/{id}/todos` and `PATCH /api/bots/{id}/todos/{todo_id}`.
public struct BotTodoEnvelope: Codable, Sendable, Equatable {
    public let todo: FleetBotTodo
    public let unblocked: [FleetBotTodo]?

    public init(todo: FleetBotTodo, unblocked: [FleetBotTodo]? = nil) {
        self.todo = todo
        self.unblocked = unblocked
    }
}

/// Tracked-todos-only snapshot decoded from `GET /api/fleet/todos`.
/// Ignores legacy `promises`/`handoffs` sections so obsolete concepts never leak into Todos UI.
public struct FleetTodosSnapshot: Codable, Sendable, Equatable {
    public var generatedMs: Int64
    public var todos: [FleetBotTodo]

    public enum CodingKeys: String, CodingKey {
        case generatedMs = "generated_ms"
        case todos
    }

    public init(generatedMs: Int64 = 0, todos: [FleetBotTodo] = []) {
        self.generatedMs = generatedMs
        self.todos = todos
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        generatedMs = try c.decodeWireIfPresent(Int64.self, "generated_ms") ?? 0
        todos = try c.decodeWireIfPresent([FleetBotTodo].self, "todos") ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(generatedMs, forKey: .generatedMs)
        try c.encode(todos, forKey: .todos)
    }

    public mutating func applyTodoUpdate(_ todo: FleetBotTodo, unblocked: [FleetBotTodo]) {
        let changes = Dictionary((unblocked + [todo]).map { ($0.id, $0) }, uniquingKeysWith: { _, latest in latest })
        todos = todos.compactMap { current in
            guard let updated = changes[current.id], updated.updatedMs >= current.updatedMs else { return current }
            return updated.isDismissed ? nil : updated
        }
    }

    /// Older workspace servers also return internal helper lifecycle records; exclude them from user-facing Todos.
    public var trackedTodos: [FleetBotTodo] { todos.filter { $0.parsedSource != .helper } }

    /// Open tracked todos sorted by priority (`failed` → `in_review` → `in_progress` → `queued` → `waiting`).
    public var openTrackedTodos: [FleetBotTodo] { FleetBotTodo.sorted(trackedTodos.filter(\.isOpen)) }

    /// Tracked todos that wait, the next check first. They have a section of their own.
    public var waitingTodos: [FleetBotTodo] { FleetBotTodo.sorted(trackedTodos.filter(\.isWaiting)) }

    /// Badge count for the Todos tab: open work only, so todos that wait do not count.
    public var openBadgeCount: Int { trackedTodos.filter(\.isActionable).count }

    public var isEmpty: Bool { todos.isEmpty }

    /// Structural equality ignoring `generatedMs` so repeat polls with unchanged items do not trigger view invalidation.
    public func contentEquals(_ other: FleetTodosSnapshot) -> Bool {
        todos == other.todos
    }
}

/// A bot's visible todo forest. Missing parents and cycles are recovered as roots so steps stay visible.
public struct BotTodoTree: Sendable {
    public struct Node: Identifiable, Sendable {
        public let todo: FleetBotTodo
        public let children: [Node]
        public var id: Int { todo.id }

        public init(todo: FleetBotTodo, children: [Node]) {
            self.todo = todo
            self.children = children
        }

        public var descendants: [FleetBotTodo] { children.flatMap { [$0.todo] + $0.descendants } }
        public var leaves: [FleetBotTodo] { children.isEmpty ? [todo] : children.flatMap(\.leaves) }

        public var doneLeafCount: Int { leaves.filter(\.isDone).count }
        public var totalLeafCount: Int { leaves.count }
        public var readyCount: Int { descendants.filter(\.isReady).count }
        public var blockedCount: Int { descendants.filter(\.isBlocked).count }
        public var awaitingApprovalCount: Int { descendants.filter(\.isApprovalGate).count }
        public var failedCount: Int { descendants.filter(\.isFailed).count }

        public var hasActiveSteps: Bool {
            descendants.contains { $0.isFailed || $0.isInReview || $0.isInProgress || $0.isReady }
        }
        public var hasOpenTodos: Bool { todo.isOpen || descendants.contains(where: \.isOpen) }
    }

    public let groups: [Node]
    public let standalone: [FleetBotTodo]
    public let byID: [Int: FleetBotTodo]
    private let parentByID: [Int: Int]

    public init(_ todos: [FleetBotTodo]) {
        let lookup = Dictionary(todos.filter { $0.isOpen || $0.isDone }.map { ($0.id, $0) },
                                uniquingKeysWith: { first, _ in first })
        byID = lookup
        let ordered = lookup.values.sorted {
            ($0.sortOrder, $0.createdMs, $0.id) < ($1.sortOrder, $1.createdMs, $1.id)
        }
        let children = Dictionary(grouping: ordered, by: \.parentID)
        var visited: Set<Int> = []
        var parents: [Int: Int] = [:]
        func build(_ todo: FleetBotTodo) -> Node? {
            guard visited.insert(todo.id).inserted else { return nil }
            let nodes = (children[todo.id] ?? []).compactMap(build)
            for node in nodes { parents[node.id] = todo.id }
            return Node(todo: todo, children: nodes)
        }

        // Traverse real roots first, then recover any components consisting of a cycle.
        let roots = ordered.filter { todo in
            todo.parentID.flatMap { lookup[$0] } == nil
        }
        var forest = roots.compactMap(build)
        for todo in ordered where !visited.contains(todo.id) {
            var ancestor = todo
            var path: Set<Int> = []
            while path.insert(ancestor.id).inserted, let parentID = ancestor.parentID, let parent = lookup[parentID] {
                ancestor = parent
            }
            if let root = build(ancestor) {
                forest.append(root)
            }
        }
        let sortedRoots = forest.sorted {
            ($0.todo.sortOrder, $0.todo.createdMs, $0.id) < ($1.todo.sortOrder, $1.todo.createdMs, $1.id)
        }
        groups = sortedRoots.filter { !$0.children.isEmpty }
        standalone = sortedRoots.filter { $0.children.isEmpty }.map(\.todo)
        parentByID = parents
    }

    public func breadcrumb(for todo: FleetBotTodo) -> String? {
        var titles: [String] = []
        var parent = parentByID[todo.id]
        while let id = parent, let ancestor = byID[id] {
            titles.append(ancestor.title)
            parent = parentByID[id]
        }
        return titles.isEmpty ? nil : titles.reversed().joined(separator: " · ")
    }

    public func blockerTitles(for todo: FleetBotTodo) -> [String] {
        todo.blockedBy.map { byID[$0]?.title ?? "#todo-\($0)" }
    }
}

// MARK: - Automated Todo Nudge & Daily Cleanup Prompts

/// Classifies automated Todo continuation nudges and Daily Todo cleanup prompts generated by
/// `HerdrWorkspace/src/bots/todos.rs` (both new `[From SwarmHub]`-tagged prompts and legacy
/// untagged historical rows) without false-matching real user messages mentioning `#todo-`.
public enum TodoNudgePrompt {
    public static let serverLead = "[From SwarmHub]"
    public static let cleanupLead = "Daily Todo cleanup:"
    public static let legacyCleanupPrefix = "Daily Todo cleanup: audit todo_list"
    private static let continuePrefix = "Continue #todo-"
    private static let validStatuses: Set<String> = [
        "queued", "in_progress", "in_review", "waiting", "done", "failed", "dismissed"
    ]

    public struct ParsedContinue: Equatable, Sendable {
        public let id: String
        public let status: String
        public let title: String
    }

    /// Parses a single line starting with `Continue #todo-<digits> [<valid_status>] <title>`.
    public static func parseContinueLine(_ line: String) -> ParsedContinue? {
        let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.hasPrefix(continuePrefix) else { return nil }
        let afterPrefix = trimmed.dropFirst(continuePrefix.count)
        let digits = afterPrefix.prefix(while: { $0.isASCII && $0.isNumber })
        guard !digits.isEmpty else { return nil }
        let afterDigits = afterPrefix.dropFirst(digits.count)
        guard afterDigits.hasPrefix(" [") else { return nil }
        let afterOpenBracket = afterDigits.dropFirst(2)
        guard let closeBracket = afterOpenBracket.firstIndex(of: "]") else { return nil }
        let status = String(afterOpenBracket[..<closeBracket])
        guard validStatuses.contains(status) else { return nil }
        let afterCloseBracket = afterOpenBracket[afterOpenBracket.index(after: closeBracket)...]
        guard afterCloseBracket.first == " " else { return nil }
        let title = afterCloseBracket.dropFirst().trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty else { return nil }
        return ParsedContinue(id: String(digits), status: status, title: title)
    }

    private static func normalizeNewlines(_ text: String) -> String {
        guard text.utf8.contains(UInt8(ascii: "\r")) else { return text }
        return text
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
    }

    /// Returns true when `text` is a standalone Daily Todo cleanup paragraph (tagged or legacy)
    /// without any subsequent paragraph (such as an already-attached `Continue #todo-...` block).
    public static func isDailyCleanupParagraph(_ text: String) -> Bool {
        let trimmed = normalizeNewlines(text).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.contains("\n\n") else { return false }
        if trimmed.hasPrefix(serverLead) {
            let rest = trimmed.dropFirst(serverLead.count).trimmingCharacters(in: .whitespacesAndNewlines)
            return rest.hasPrefix(cleanupLead)
        }
        return trimmed.hasPrefix(legacyCleanupPrefix)
    }

    /// Returns true when `text` starts with an untagged `Continue #todo-<id> [<status>] <title>` line.
    public static func isContinuationParagraph(_ text: String) -> Bool {
        let firstLine = text
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false)
            .first
            .map(String.init) ?? ""
        return parseContinueLine(firstLine) != nil
    }

    /// Returns a concise system notice label for an automated Todo nudge or Daily Todo cleanup prompt,
    /// or `nil` if `text` is not an automated Todo prompt (preserving real user messages).
    public static func systemLabel(for raw: String, limit: Int = 140) -> String? {
        let trimmed = normalizeNewlines(raw).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }

        let tagged: Bool
        let body: String
        if trimmed.hasPrefix(serverLead) {
            tagged = true
            body = trimmed.dropFirst(serverLead.count).trimmingCharacters(in: .whitespacesAndNewlines)
        } else {
            tagged = false
            body = trimmed
        }

        let isCleanup = tagged ? body.hasPrefix(cleanupLead) : body.hasPrefix(legacyCleanupPrefix)
        if isCleanup {
            if let continued = findCombinedContinue(in: body) {
                return String("Daily Todo cleanup · #todo-\(continued.id) \(continued.title)".prefix(limit))
            }
            return "Daily Todo cleanup"
        }

        let firstLine = body
            .split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false)
            .first
            .map(String.init) ?? ""
        if let continued = parseContinueLine(firstLine) {
            return String("Todo nudge · #todo-\(continued.id) \(continued.title)".prefix(limit))
        }

        return nil
    }

    /// Returns true if `raw` is an automated Todo nudge or Daily Todo cleanup prompt.
    public static func isAutomated(_ raw: String) -> Bool {
        systemLabel(for: raw) != nil
    }

    private static func findCombinedContinue(in body: String) -> ParsedContinue? {
        let paragraphs = body.components(separatedBy: "\n\n")
        for paragraph in paragraphs.dropFirst() {
            let firstLine = paragraph
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false)
                .first
                .map(String.init) ?? ""
            if let parsed = parseContinueLine(firstLine) {
                return parsed
            }
        }
        return nil
    }
}
