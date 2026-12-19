import Foundation

/// One step in an agent's live turn checklist, decoded from `/api/history/.../draft`.
struct TodoStep: Decodable, Sendable, Equatable, Hashable {
    enum Status: String, Decodable, Sendable, Equatable, Hashable {
        case pending
        case inProgress = "in_progress"
        case done
        case skipped
        case failed

        init(from decoder: Decoder) throws {
            let raw = try decoder.singleValueContainer().decode(String.self)
            self = Status(rawValue: raw) ?? .pending
        }

        var symbolName: String {
            switch self {
            case .pending: "circle"
            case .inProgress: "circle.inset.filled"
            case .done: "checkmark.circle.fill"
            case .skipped: "minus.circle"
            case .failed: "xmark.circle.fill"
            }
        }

        var label: String {
            switch self {
            case .pending: "Pending"
            case .inProgress: "In progress"
            case .done: "Done"
            case .skipped: "Skipped"
            case .failed: "Failed"
            }
        }

        var isDone: Bool { self == .done }
        var isTerminal: Bool { self == .done || self == .skipped || self == .failed }
    }

    let title: String
    let status: Status
}

extension Array where Element == TodoStep {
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
            return "\(progress) · All done"
        }
        return progress
    }
}

/// Response from `GET /api/history/{core}/{address}/{created_ms}/draft`.
struct DraftPreview: Decodable, Sendable, Equatable {
    struct Draft: Decodable, Sendable, Equatable {
        let text: String
    }

    var draft: Draft? = nil
    var steps: [TodoStep] = []

    enum CodingKeys: String, CodingKey {
        case draft
        case steps
    }

    init(draft: Draft? = nil, steps: [TodoStep] = []) {
        self.draft = draft
        self.steps = steps
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        draft = try container.decodeIfPresent(Draft.self, forKey: .draft)
        steps = try container.decodeIfPresent([TodoStep].self, forKey: .steps) ?? []
    }
}

/// A tracked per-bot todo item (`bot_todos`), matching macOS `FleetBotTodo`.
/// Note: decoded with `WorkspaceAPI.decoder` (`.convertFromSnakeCase`), so CodingKeys use camelCase.
struct FleetBotTodo: Decodable, Sendable, Equatable, Identifiable {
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

    var statusLabel: String {
        switch parsedStatus {
        case .failed: "Failed"
        case .inReview: "In review"
        case .inProgress: "In progress"
        case .queued: "Queued"
        case .done: "Done"
        case .dismissed: "Dismissed"
        }
    }

    var symbolName: String {
        switch parsedStatus {
        case .failed: "exclamationmark.triangle.fill"
        case .inReview: "checkmark.shield"
        case .inProgress: parsedSource == .helper ? "bolt.circle.fill" : "circle.dotted"
        case .queued: "tray"
        case .done: "checkmark.circle.fill"
        case .dismissed: "minus.circle"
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
        case botID = "botId"
        case botName
        case title
        case status
        case source
        case helperLaunch
        case helperName
        case eta
        case detail
        case createdMs
        case updatedMs
        case completedMs
        case parentID = "parentId"
        case sortOrder
        case dependsOn
        case blockedBy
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

    /// Orders todos identically to macOS `AppStore.sortedBotTodos(_:)`:
    /// `failed` → `in_review` → `in_progress` → `queued` → `done` → `dismissed`.
    static func sorted(_ todos: [FleetBotTodo]) -> [FleetBotTodo] {
        todos.sorted { lhs, rhs in
            if lhs.priorityRank != rhs.priorityRank {
                return lhs.priorityRank < rhs.priorityRank
            }
            if lhs.isQueued {
                if lhs.createdMs != rhs.createdMs { return lhs.createdMs < rhs.createdMs }
                return lhs.id < rhs.id
            }
            if lhs.updatedMs != rhs.updatedMs { return lhs.updatedMs > rhs.updatedMs }
            return lhs.id > rhs.id
        }
    }
}

/// Response from `PATCH /api/bots/{id}/todos/{todo_id}`.
struct BotTodoEnvelope: Decodable, Sendable, Equatable {
    let todo: FleetBotTodo
    let unblocked: [FleetBotTodo]?
}

/// Response from `GET /api/fleet/todos`.
/// Only tracked todos are surfaced, matching macOS commit c8b3fb6ec.
struct FleetTodosSnapshot: Decodable, Sendable, Equatable {
    var generatedMs: Int64 = 0
    var todos: [FleetBotTodo] = []

    enum CodingKeys: String, CodingKey {
        case generatedMs
        case todos
    }

    init(generatedMs: Int64 = 0, todos: [FleetBotTodo] = []) {
        self.generatedMs = generatedMs
        self.todos = todos
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        generatedMs = try c.decodeIfPresent(Int64.self, forKey: .generatedMs) ?? 0
        todos = try c.decodeIfPresent([FleetBotTodo].self, forKey: .todos) ?? []
    }

    mutating func applyTodoUpdate(_ todo: FleetBotTodo, unblocked: [FleetBotTodo]) {
        let changes = Dictionary((unblocked + [todo]).map { ($0.id, $0) }, uniquingKeysWith: { _, latest in latest })
        todos = todos.compactMap { current in
            guard let updated = changes[current.id], updated.updatedMs >= current.updatedMs else { return current }
            return updated.isDismissed ? nil : updated
        }
    }

    /// Older workspace servers also return internal helper lifecycle records; exclude them from user-facing Todos.
    var trackedTodos: [FleetBotTodo] { todos.filter { $0.parsedSource != .helper } }

    /// Open tracked todos sorted by priority (`failed` → `in_review` → `in_progress` → `queued`).
    var openTrackedTodos: [FleetBotTodo] { FleetBotTodo.sorted(trackedTodos.filter(\.isOpen)) }

    /// Badge count for the Todos tab: open tracked todos only.
    var openBadgeCount: Int { trackedTodos.filter(\.isOpen).count }

    var isEmpty: Bool { todos.isEmpty }

    /// Structural equality ignoring `generatedMs` so repeat polls with unchanged items do not trigger view invalidation.
    func contentEquals(_ other: FleetTodosSnapshot) -> Bool {
        todos == other.todos
    }
}
