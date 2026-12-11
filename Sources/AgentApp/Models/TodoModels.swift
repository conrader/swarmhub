import Foundation

/// One step in a bot's live checklist, as returned by `/api/history/.../draft` and `/api/fleet/todos`.
struct HerdrTodoStep: Codable, Sendable, Equatable, Hashable {
    let title: String
    let status: String

    enum Status: String, Sendable, Equatable {
        case pending
        case inProgress = "in_progress"
        case done
        case skipped
        case failed
    }

    var parsedStatus: Status {
        Status(rawValue: status.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .pending
    }

    var isDone: Bool { parsedStatus == .done }
    var isInProgress: Bool { parsedStatus == .inProgress }
    var isSkipped: Bool { parsedStatus == .skipped }
    var isFailed: Bool { parsedStatus == .failed }
}

extension Collection where Element == HerdrTodoStep {
    var doneCount: Int { filter(\.isDone).count }
    var totalCount: Int { count }
    var activeTitle: String? { first(where: \.isInProgress)?.title }
}

/// Global fleet todo payload returned by `GET /api/fleet/todos`.
struct FleetTodosResponse: Codable, Sendable, Equatable {
    let generatedMs: Int64
    let promises: [FleetPromiseTodo]
    let handoffs: [FleetHandoffTodo]
    let goals: [FleetGoalTodo]
    let checkins: [FleetCheckinTodo]
    let liveChecklists: [FleetLiveChecklist]
    private(set) var todos: [FleetBotTodo]

    enum CodingKeys: String, CodingKey {
        case generatedMs = "generated_ms"
        case promises
        case handoffs
        case goals
        case checkins
        case liveChecklists = "live_checklists"
        case todos
    }

    init(
        generatedMs: Int64 = 0,
        promises: [FleetPromiseTodo] = [],
        handoffs: [FleetHandoffTodo] = [],
        goals: [FleetGoalTodo] = [],
        checkins: [FleetCheckinTodo] = [],
        liveChecklists: [FleetLiveChecklist] = [],
        todos: [FleetBotTodo] = []
    ) {
        self.generatedMs = generatedMs
        self.promises = promises
        self.handoffs = handoffs
        self.goals = goals
        self.checkins = checkins
        self.liveChecklists = liveChecklists
        self.todos = todos
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        generatedMs = try c.decodeIfPresent(Int64.self, forKey: .generatedMs) ?? 0
        promises = try c.decodeIfPresent([FleetPromiseTodo].self, forKey: .promises) ?? []
        handoffs = try c.decodeIfPresent([FleetHandoffTodo].self, forKey: .handoffs) ?? []
        goals = try c.decodeIfPresent([FleetGoalTodo].self, forKey: .goals) ?? []
        checkins = try c.decodeIfPresent([FleetCheckinTodo].self, forKey: .checkins) ?? []
        liveChecklists = try c.decodeIfPresent([FleetLiveChecklist].self, forKey: .liveChecklists) ?? []
        todos = try c.decodeIfPresent([FleetBotTodo].self, forKey: .todos) ?? []
    }

    mutating func applyTodoUpdate(_ todo: FleetBotTodo, unblocked: [FleetBotTodo]) {
        let changes = Dictionary((unblocked + [todo]).map { ($0.id, $0) }, uniquingKeysWith: { _, latest in latest })
        todos = todos.compactMap { current in
            guard let updated = changes[current.id], updated.updatedMs >= current.updatedMs else { return current }
            return updated.isDismissed ? nil : updated
        }
    }

    /// Older workspace servers also return internal helper lifecycle records.
    var trackedTodos: [FleetBotTodo] { todos.filter { $0.parsedSource != .helper } }

    /// Open-count badge: open bot todos (failed + in_progress + queued) + open promises + active handoffs + active goals + non-empty live checklists.
    var openBadgeCount: Int {
        trackedTodos.filter(\.isOpen).count
            + promises.count
            + handoffs.count
            + goals.count
            + liveChecklists.filter { !$0.steps.isEmpty }.count
    }

    var isEmpty: Bool {
        todos.isEmpty
            && promises.isEmpty
            && handoffs.isEmpty
            && goals.isEmpty
            && checkins.isEmpty
            && liveChecklists.allSatisfy { $0.steps.isEmpty }
    }

    /// Structural equality ignoring `generatedMs` so 15s repeat polls with unchanged items do not trigger view invalidation.
    func contentEquals(_ other: FleetTodosResponse) -> Bool {
        promises == other.promises
            && handoffs == other.handoffs
            && goals == other.goals
            && checkins == other.checkins
            && liveChecklists == other.liveChecklists
            && todos == other.todos
    }
}

/// A moderated per-bot task queue item (`bot_todos`), including zero-token auto-tracked helpers.
struct FleetBotTodo: Codable, Sendable, Equatable, Identifiable {
    enum Status: String, Sendable, Equatable {
        case queued
        case inProgress = "in_progress"
        case inReview = "in_review"
        case done
        case failed
        case dismissed
    }

    enum Source: String, Sendable, Equatable {
        case helper
        case bot
        case user
    }

    let id: Int
    let botID: String
    let botName: String
    let title: String
    let status: String
    let source: String
    let helperLaunch: Int?
    let helperName: String?
    let eta: String?
    let detail: String?
    let createdMs: Int64
    let updatedMs: Int64
    let completedMs: Int64?
    let parentID: Int?
    let sortOrder: Int
    let dependsOn: [Int]
    let blockedBy: [Int]

    var parsedStatus: Status {
        Status(rawValue: status.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .queued
    }

    var parsedSource: Source {
        Source(rawValue: source.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .user
    }

    var isFailed: Bool { parsedStatus == .failed }
    var isInReview: Bool { parsedStatus == .inReview }
    var isInProgress: Bool { parsedStatus == .inProgress }
    var isQueued: Bool { parsedStatus == .queued }
    var isDone: Bool { parsedStatus == .done }
    var isDismissed: Bool { parsedStatus == .dismissed }
    var isOpen: Bool { isFailed || isInReview || isInProgress || isQueued }

    var isBlocked: Bool { isOpen && !blockedBy.isEmpty }
    var isReady: Bool { isQueued && blockedBy.isEmpty }
    var isApprovalGate: Bool { isInReview && parsedSource != .helper }

    var priorityRank: Int {
        switch parsedStatus {
        case .failed: 0
        case .inReview: 1
        case .inProgress: 2
        case .queued: 3
        case .done: 4
        case .dismissed: 5
        }
    }

    var mentionToken: String {
        if let helperName = helperName?.trimmingCharacters(in: .whitespacesAndNewlines), !helperName.isEmpty {
            return "#helper-\(helperName)"
        }
        return "#todo-\(id)"
    }

    enum CodingKeys: String, CodingKey {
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
    }

    init(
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
        blockedBy: [Int] = []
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
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        botID = try c.decode(String.self, forKey: .botID)
        botName = try c.decode(String.self, forKey: .botName)
        title = try c.decode(String.self, forKey: .title)
        status = try c.decodeIfPresent(String.self, forKey: .status) ?? "queued"
        source = try c.decodeIfPresent(String.self, forKey: .source) ?? "user"
        helperLaunch = try c.decodeIfPresent(Int.self, forKey: .helperLaunch)
        helperName = try c.decodeIfPresent(String.self, forKey: .helperName)
        eta = try c.decodeIfPresent(String.self, forKey: .eta)
        detail = try c.decodeIfPresent(String.self, forKey: .detail)
        createdMs = try c.decodeIfPresent(Int64.self, forKey: .createdMs) ?? 0
        updatedMs = try c.decodeIfPresent(Int64.self, forKey: .updatedMs) ?? 0
        completedMs = try c.decodeIfPresent(Int64.self, forKey: .completedMs)
        parentID = try c.decodeIfPresent(Int.self, forKey: .parentID)
        sortOrder = try c.decodeIfPresent(Int.self, forKey: .sortOrder) ?? 0
        dependsOn = try c.decodeIfPresent([Int].self, forKey: .dependsOn) ?? []
        blockedBy = try c.decodeIfPresent([Int].self, forKey: .blockedBy) ?? []
    }
}

/// A bot's visible todo forest. Missing parents and cycles are recovered as roots so steps stay visible.
struct BotTodoTree {
    struct Node: Identifiable {
        let todo: FleetBotTodo
        let children: [Node]
        var id: Int { todo.id }

        var descendants: [FleetBotTodo] { children.flatMap { [$0.todo] + $0.descendants } }
        var leaves: [FleetBotTodo] { children.isEmpty ? [todo] : children.flatMap(\.leaves) }

        var doneLeafCount: Int { leaves.filter(\.isDone).count }
        var totalLeafCount: Int { leaves.count }
        var readyCount: Int { descendants.filter(\.isReady).count }
        var blockedCount: Int { descendants.filter(\.isBlocked).count }
        var awaitingApprovalCount: Int { descendants.filter(\.isApprovalGate).count }
        var failedCount: Int { descendants.filter(\.isFailed).count }

        var hasActiveSteps: Bool {
            descendants.contains { $0.isFailed || $0.isInReview || $0.isInProgress || $0.isReady }
        }
        var hasOpenTodos: Bool { todo.isOpen || descendants.contains(where: \.isOpen) }
    }

    let groups: [Node]
    let standalone: [FleetBotTodo]
    let byID: [Int: FleetBotTodo]
    private let parentByID: [Int: Int]

    init(_ todos: [FleetBotTodo]) {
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

    func breadcrumb(for todo: FleetBotTodo) -> String? {
        var titles: [String] = []
        var parent = parentByID[todo.id]
        while let id = parent, let ancestor = byID[id] {
            titles.append(ancestor.title)
            parent = parentByID[id]
        }
        return titles.isEmpty ? nil : titles.reversed().joined(separator: " · ")
    }

    func blockerTitles(for todo: FleetBotTodo) -> [String] {
        todo.blockedBy.map { byID[$0]?.title ?? "#todo-\($0)" }
    }
}

struct FleetPromiseTodo: Codable, Sendable, Equatable, Identifiable {
    let id: Int
    let botID: String
    let botName: String
    let text: String
    let dueMs: Int64?
    let createdMs: Int64
    let overdue: Bool

    enum CodingKeys: String, CodingKey {
        case id
        case botID = "bot_id"
        case botName = "bot_name"
        case text
        case dueMs = "due_ms"
        case createdMs = "created_ms"
        case overdue
    }

    init(
        id: Int,
        botID: String,
        botName: String,
        text: String,
        dueMs: Int64?,
        createdMs: Int64,
        overdue: Bool
    ) {
        self.id = id
        self.botID = botID
        self.botName = botName
        self.text = text
        self.dueMs = dueMs
        self.createdMs = createdMs
        self.overdue = overdue
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        botID = try c.decode(String.self, forKey: .botID)
        botName = try c.decode(String.self, forKey: .botName)
        text = try c.decode(String.self, forKey: .text)
        dueMs = try c.decodeIfPresent(Int64.self, forKey: .dueMs)
        createdMs = try c.decodeIfPresent(Int64.self, forKey: .createdMs) ?? 0
        overdue = try c.decodeIfPresent(Bool.self, forKey: .overdue) ?? false
    }
}

struct FleetHandoffTodo: Codable, Sendable, Equatable, Identifiable {
    let id: Int
    let kind: String
    let state: String
    let senderID: String
    let senderName: String
    let receiverID: String
    let receiverName: String
    let text: String
    let createdMs: Int64
    let deadlineMs: Int64?

    enum CodingKeys: String, CodingKey {
        case id
        case kind
        case state
        case senderID = "sender_id"
        case senderName = "sender_name"
        case receiverID = "receiver_id"
        case receiverName = "receiver_name"
        case text
        case createdMs = "created_ms"
        case deadlineMs = "deadline_ms"
    }

    init(
        id: Int,
        kind: String,
        state: String,
        senderID: String,
        senderName: String,
        receiverID: String,
        receiverName: String,
        text: String,
        createdMs: Int64,
        deadlineMs: Int64?
    ) {
        self.id = id
        self.kind = kind
        self.state = state
        self.senderID = senderID
        self.senderName = senderName
        self.receiverID = receiverID
        self.receiverName = receiverName
        self.text = text
        self.createdMs = createdMs
        self.deadlineMs = deadlineMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        kind = try c.decodeIfPresent(String.self, forKey: .kind) ?? "handoff"
        state = try c.decodeIfPresent(String.self, forKey: .state) ?? "open"
        senderID = try c.decode(String.self, forKey: .senderID)
        senderName = try c.decode(String.self, forKey: .senderName)
        receiverID = try c.decode(String.self, forKey: .receiverID)
        receiverName = try c.decode(String.self, forKey: .receiverName)
        text = try c.decode(String.self, forKey: .text)
        createdMs = try c.decodeIfPresent(Int64.self, forKey: .createdMs) ?? 0
        deadlineMs = try c.decodeIfPresent(Int64.self, forKey: .deadlineMs)
    }
}

struct FleetGoalTodo: Codable, Sendable, Equatable, Identifiable {
    let id: Int
    let botID: String
    let botName: String
    let objective: String
    let state: String
    let pause: String?
    let detail: String
    let updatedMs: Int64

    enum CodingKeys: String, CodingKey {
        case id
        case botID = "bot_id"
        case botName = "bot_name"
        case objective
        case state
        case pause
        case detail
        case updatedMs = "updated_ms"
    }

    init(
        id: Int,
        botID: String,
        botName: String,
        objective: String,
        state: String,
        pause: String?,
        detail: String,
        updatedMs: Int64
    ) {
        self.id = id
        self.botID = botID
        self.botName = botName
        self.objective = objective
        self.state = state
        self.pause = pause
        self.detail = detail
        self.updatedMs = updatedMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        botID = try c.decode(String.self, forKey: .botID)
        botName = try c.decode(String.self, forKey: .botName)
        objective = try c.decode(String.self, forKey: .objective)
        state = try c.decodeIfPresent(String.self, forKey: .state) ?? "running"
        pause = try c.decodeIfPresent(String.self, forKey: .pause)
        detail = try c.decodeIfPresent(String.self, forKey: .detail) ?? ""
        updatedMs = try c.decodeIfPresent(Int64.self, forKey: .updatedMs) ?? 0
    }
}

struct FleetCheckinTodo: Codable, Sendable, Equatable, Identifiable {
    let id: Int
    let botID: String
    let botName: String
    let text: String
    let schedule: String
    let nextMs: Int64?

    enum CodingKeys: String, CodingKey {
        case id
        case botID = "bot_id"
        case botName = "bot_name"
        case text
        case schedule
        case nextMs = "next_ms"
    }

    init(
        id: Int,
        botID: String,
        botName: String,
        text: String,
        schedule: String,
        nextMs: Int64?
    ) {
        self.id = id
        self.botID = botID
        self.botName = botName
        self.text = text
        self.schedule = schedule
        self.nextMs = nextMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        botID = try c.decode(String.self, forKey: .botID)
        botName = try c.decode(String.self, forKey: .botName)
        text = try c.decode(String.self, forKey: .text)
        schedule = try c.decodeIfPresent(String.self, forKey: .schedule) ?? ""
        nextMs = try c.decodeIfPresent(Int64.self, forKey: .nextMs)
    }
}

struct FleetLiveChecklist: Codable, Sendable, Equatable, Identifiable {
    let botID: String
    let botName: String
    let launchKey: String
    let steps: [HerdrTodoStep]

    var id: String { "\(botID):\(launchKey)" }
    var doneCount: Int { steps.doneCount }
    var totalCount: Int { steps.totalCount }
    var activeTitle: String? { steps.activeTitle }

    enum CodingKeys: String, CodingKey {
        case botID = "bot_id"
        case botName = "bot_name"
        case launchKey = "launch_key"
        case steps
    }

    init(botID: String, botName: String, launchKey: String, steps: [HerdrTodoStep]) {
        self.botID = botID
        self.botName = botName
        self.launchKey = launchKey
        self.steps = steps
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        botID = try c.decode(String.self, forKey: .botID)
        botName = try c.decode(String.self, forKey: .botName)
        launchKey = try c.decodeIfPresent(String.self, forKey: .launchKey) ?? ""
        steps = try c.decodeIfPresent([HerdrTodoStep].self, forKey: .steps) ?? []
    }
}
