import Foundation
@_exported import SwarmHubCore

/// Global fleet todo payload returned by `GET /api/fleet/todos`.
/// Core tracked-todo models (`FleetBotTodo`, `BotTodoEnvelope`, `BotTodoTree`, `HerdrTodoStep`, `TodoStep`,
/// `FleetTodosSnapshot`) live in `Packages/SwarmHubCore`.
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

    /// Open work only, so todos that wait do not count.
    var openBadgeCount: Int { trackedTodos.filter(\.isActionable).count }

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
