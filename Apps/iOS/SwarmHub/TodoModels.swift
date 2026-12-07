import Foundation

/// One step in an agent's live turn checklist, decoded from `/api/history/.../draft` or `/api/fleet/todos`.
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

/// Response from `GET /api/fleet/todos`.
struct FleetTodosSnapshot: Decodable, Sendable, Equatable {
    struct Promise: Decodable, Sendable, Identifiable, Equatable {
        let id: Int
        let botId: String
        let botName: String
        let text: String
        var dueMs: Int64? = nil
        let createdMs: Int64
        var overdue: Bool = false

        enum CodingKeys: String, CodingKey {
            case id, botId, botName, text, dueMs, createdMs, overdue
        }

        init(id: Int, botId: String, botName: String, text: String, dueMs: Int64? = nil, createdMs: Int64, overdue: Bool = false) {
            self.id = id
            self.botId = botId
            self.botName = botName
            self.text = text
            self.dueMs = dueMs
            self.createdMs = createdMs
            self.overdue = overdue
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(Int.self, forKey: .id)
            botId = try c.decode(String.self, forKey: .botId)
            botName = try c.decode(String.self, forKey: .botName)
            text = try c.decode(String.self, forKey: .text)
            dueMs = try c.decodeIfPresent(Int64.self, forKey: .dueMs)
            createdMs = try c.decode(Int64.self, forKey: .createdMs)
            overdue = try c.decodeIfPresent(Bool.self, forKey: .overdue) ?? false
        }
    }

    struct Handoff: Decodable, Sendable, Identifiable, Equatable {
        let id: Int
        let kind: String
        let state: String
        let senderId: String
        let senderName: String
        let receiverId: String
        let receiverName: String
        let text: String
        let createdMs: Int64
        var deadlineMs: Int64? = nil
    }

    struct Goal: Decodable, Sendable, Identifiable, Equatable {
        let id: Int
        let botId: String
        let botName: String
        let objective: String
        let state: String
        var pause: String? = nil
        var detail: String = ""
        let updatedMs: Int64

        enum CodingKeys: String, CodingKey {
            case id, botId, botName, objective, state, pause, detail, updatedMs
        }

        init(id: Int, botId: String, botName: String, objective: String, state: String, pause: String? = nil, detail: String = "", updatedMs: Int64) {
            self.id = id
            self.botId = botId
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
            botId = try c.decode(String.self, forKey: .botId)
            botName = try c.decode(String.self, forKey: .botName)
            objective = try c.decode(String.self, forKey: .objective)
            state = try c.decode(String.self, forKey: .state)
            pause = try c.decodeIfPresent(String.self, forKey: .pause)
            detail = try c.decodeIfPresent(String.self, forKey: .detail) ?? ""
            updatedMs = try c.decode(Int64.self, forKey: .updatedMs)
        }
    }

    struct Checkin: Decodable, Sendable, Identifiable, Equatable {
        let id: Int
        let botId: String
        let botName: String
        let text: String
        let schedule: String
        var nextMs: Int64? = nil
    }

    struct LiveChecklist: Decodable, Sendable, Identifiable, Equatable {
        let botId: String
        let botName: String
        let launchKey: String
        let steps: [TodoStep]

        var id: String { "\(botId):\(launchKey)" }
    }

    var generatedMs: Int64 = 0
    var promises: [Promise] = []
    var handoffs: [Handoff] = []
    var goals: [Goal] = []
    var checkins: [Checkin] = []
    var liveChecklists: [LiveChecklist] = []

    enum CodingKeys: String, CodingKey {
        case generatedMs, promises, handoffs, goals, checkins, liveChecklists
    }

    init(generatedMs: Int64 = 0,
         promises: [Promise] = [],
         handoffs: [Handoff] = [],
         goals: [Goal] = [],
         checkins: [Checkin] = [],
         liveChecklists: [LiveChecklist] = []) {
        self.generatedMs = generatedMs
        self.promises = promises
        self.handoffs = handoffs
        self.goals = goals
        self.checkins = checkins
        self.liveChecklists = liveChecklists
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        generatedMs = try c.decodeIfPresent(Int64.self, forKey: .generatedMs) ?? 0
        promises = try c.decodeIfPresent([Promise].self, forKey: .promises) ?? []
        handoffs = try c.decodeIfPresent([Handoff].self, forKey: .handoffs) ?? []
        goals = try c.decodeIfPresent([Goal].self, forKey: .goals) ?? []
        checkins = try c.decodeIfPresent([Checkin].self, forKey: .checkins) ?? []
        liveChecklists = try c.decodeIfPresent([LiveChecklist].self, forKey: .liveChecklists) ?? []
    }

    /// Badge count for the Todos tab: open promises + active hand-offs + active goals + live checklists.
    var badgeCount: Int { promises.count + handoffs.count + goals.count + liveChecklists.count }

    var isEmpty: Bool {
        promises.isEmpty && handoffs.isEmpty && goals.isEmpty && checkins.isEmpty && liveChecklists.isEmpty
    }
}
