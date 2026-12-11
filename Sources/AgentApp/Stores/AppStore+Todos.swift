import Foundation

/// Scope shown in the right-panel Todos tab (`This bot` / `This group` vs `All fleet`).
enum InspectorTodosScope: String, CaseIterable, Identifiable, Sendable {
    case currentBot = "bot"
    case allFleet = "fleet"

    var id: String { rawValue }
}

/// Text handed from the right-panel Todos tab into an active chat composer.
struct PendingComposerInsertion: Equatable, Sendable {
    let id: UUID
    let conversationID: UUID
    let text: String

    init(conversationID: UUID, text: String, id: UUID = UUID()) {
        self.id = id
        self.conversationID = conversationID
        self.text = text
    }
}

extension AppStore {
    /// Refreshes `/api/fleet/todos` for `server` and stores the snapshot in `fleetTodosByServer`.
    @discardableResult
    func refreshFleetTodos(for server: HerdrServer, afterMutation: Bool = false) async -> Bool {
        guard afterMutation || fleetTodosInFlight[server.id] == nil else { return false }
        let requestID = UUID()
        fleetTodosInFlight[server.id] = requestID
        defer {
            if fleetTodosInFlight[server.id] == requestID {
                fleetTodosInFlight.removeValue(forKey: server.id)
            }
        }
        do {
            let client = try herdrClient(for: server)
            let response = try await client.fleetTodos()
            guard !Task.isCancelled, fleetTodosInFlight[server.id] == requestID else { return false }
            fleetTodosByServer[server.id] = response
            fleetTodosUnsupported.remove(server.id)
            fleetTodosErrors.removeValue(forKey: server.id)
            return true
        } catch HerdrClient.Failure.http(404, _) {
            guard !Task.isCancelled, fleetTodosInFlight[server.id] == requestID else { return false }
            fleetTodosUnsupported.insert(server.id)
            fleetTodosByServer.removeValue(forKey: server.id)
            fleetTodosErrors.removeValue(forKey: server.id)
            return false
        } catch is CancellationError {
            return false
        } catch {
            guard !Task.isCancelled, fleetTodosInFlight[server.id] == requestID else { return false }
            fleetTodosErrors[server.id] = error.localizedDescription
            UIClickDiagnostics.shared.recordUIError(
                domain: "fleet_todos",
                error: error.localizedDescription,
                action: "refresh_fleet_todos",
                userVisible: false
            )
            return false
        }
    }

    /// Marks an open promise done on `server` and refreshes its fleet todos snapshot.
    func closePromise(_ promise: FleetPromiseTodo, on server: HerdrServer) async throws {
        let client = try herdrClient(for: server)
        try await client.closePromise(botID: promise.botID, promiseID: promise.id, state: "done")
        _ = await refreshFleetTodos(for: server, afterMutation: true)
    }

    /// Creates a queued (or in_progress) todo for `botID` on `server` with zero LLM tokens and refreshes the snapshot.
    @discardableResult
    func createTodo(
        for botID: String,
        title: String,
        status: String = "queued",
        eta: String? = nil,
        parentID: Int? = nil,
        dependsOn: [Int]? = nil,
        detail: String? = nil,
        on server: HerdrServer
    ) async throws -> FleetBotTodo {
        let client = try herdrClient(for: server)
        let created = try await client.createTodo(
            botID: botID, title: title, status: status, eta: eta,
            parentID: parentID, dependsOn: dependsOn, detail: detail
        )
        _ = await refreshFleetTodos(for: server, afterMutation: true)
        return created
    }

    /// Transitions a bot todo (`done`, `dismissed`, `queued`, `in_progress`, `in_review`, `failed`) on `server` and refreshes the snapshot.
    @discardableResult
    func updateTodo(
        _ todo: FleetBotTodo,
        status: String,
        detail: String? = nil,
        eta: String? = nil,
        force: Bool? = nil,
        on server: HerdrServer
    ) async throws -> FleetBotTodo {
        let client = try herdrClient(for: server)
        let updated = try await client.updateTodoWithDependencies(
            botID: todo.botID,
            todoID: todo.id,
            status: status,
            detail: detail,
            eta: eta,
            force: force
        )
        if var snapshot = fleetTodosByServer[server.id] {
            snapshot.applyTodoUpdate(updated.todo, unblocked: updated.unblocked ?? [])
            fleetTodosByServer[server.id] = snapshot
        }
        _ = await refreshFleetTodos(for: server, afterMutation: true)
        return updated.todo
    }

    func renameTodo(_ todo: FleetBotTodo, title: String, on server: HerdrServer) async throws {
        let client = try herdrClient(for: server)
        _ = try await client.renameTodo(botID: todo.botID, todoID: todo.id, title: title)
        _ = await refreshFleetTodos(for: server, afterMutation: true)
    }

    /// Inserts a todo `#` mention into `conversationID`'s composer and requests keyboard focus.
    func insertTodoMention(_ item: TodoMentionItem, into conversationID: UUID) {
        pendingComposerInsertion = PendingComposerInsertion(conversationID: conversationID, text: item.insertionText)
        composerFocus = conversationID
    }

    /// Matches a server todo's `botID` / `botName` against a local `Bot`.
    /// When `botID` is a valid UUID, exact UUID equality is authoritative so bots with duplicate names never collide.
    func todoMatchesBot(_ bot: Bot, botID: String, botName: String) -> Bool {
        if let uuid = UUID(uuidString: botID) {
            return uuid == bot.id
        }
        if botID.caseInsensitiveCompare(bot.id.uuidString) == .orderedSame {
            return true
        }
        return !botName.isEmpty && botName.caseInsensitiveCompare(bot.name) == .orderedSame
    }

    /// Merged live steps for `bot`: prefers in-flight streamed `liveSteps[bot.id]`, falling back to `fleetTodosByServer`.
    func effectiveLiveSteps(for bot: Bot) -> [HerdrTodoStep] {
        let streamed = herdrPolling.botBox(for: bot.id).liveSteps
        if !streamed.isEmpty {
            return streamed
        }
        guard bot.backend == .herdr else { return [] }
        let server = herdrServer(for: bot)
        if let checklist = fleetTodosByServer[server.id]?.liveChecklists.first(where: {
            !$0.steps.isEmpty && todoMatchesBot(bot, botID: $0.botID, botName: $0.botName)
        }) {
            return checklist.steps
        }
        return []
    }

    /// Builds `#` todo mention candidates for a direct bot chat: this bot's items first, then other fleet items on the same server.
    func todoMentionItems(for bot: Bot) -> [TodoMentionItem] {
        let serverID: String = bot.backend == .herdr ? herdrServer(for: bot).id : "local"
        return herdrPolling.cachedTodoMentionItems(for: bot.id, serverID: serverID) {
            var result: [TodoMentionItem] = []
            var seen: Set<String> = []

            func appendUnique(_ item: TodoMentionItem) {
                if seen.insert(item.id).inserted { result.append(item) }
            }

            let fleet: FleetTodosResponse? = bot.backend == .herdr ? fleetTodosByServer[serverID] : nil

            let ownOpenTodos = Self.sortedBotTodos(
                (fleet?.todos ?? []).filter { $0.isOpen && todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }
            )
            let otherOpenTodos = Self.sortedBotTodos(
                (fleet?.todos ?? []).filter { $0.isOpen && !todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }
            )

            // 1. Current bot's failed, in-review & in-progress bot todos (highest priority)
            for todo in ownOpenTodos where todo.isFailed || todo.isInReview || todo.isInProgress {
                appendUnique(Self.makeTodoMention(todo, serverID: serverID, includeBotName: false, isCurrentBot: true))
            }

            // 2. Current bot's live steps (streamed or server fallback)
            let ownSteps = effectiveLiveSteps(for: bot)
            for (index, step) in ownSteps.enumerated() {
                appendUnique(Self.makeStepMention(
                    step: step,
                    number: index + 1,
                    scopeID: bot.id.uuidString.lowercased(),
                    botLabel: nil,
                    isCurrentBot: true
            ))
        }

        guard let fleet else { return result }

        // 3. Current bot's queued bot todos
        for todo in ownOpenTodos where todo.isQueued {
            appendUnique(Self.makeTodoMention(todo, serverID: serverID, includeBotName: false, isCurrentBot: true))
        }

        let ownPromises = fleet.promises.filter { todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }
        let otherPromises = fleet.promises.filter { !todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }

        let ownGoals = fleet.goals.filter { todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }
        let otherGoals = fleet.goals.filter { !todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }

        let ownCheckins = fleet.checkins.filter { todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }
        let otherCheckins = fleet.checkins.filter { !todoMatchesBot(bot, botID: $0.botID, botName: $0.botName) }

        // 4. Current bot's promises, goals, check-ins (hand-offs are excluded from todos)
        for promise in Self.sortedPromises(ownPromises) {
            appendUnique(Self.makePromiseMention(promise, serverID: serverID, includeBotName: false, isCurrentBot: true))
        }
        for goal in ownGoals.sorted(by: { $0.updatedMs > $1.updatedMs }) {
            appendUnique(Self.makeGoalMention(goal, serverID: serverID, includeBotName: false, isCurrentBot: true))
        }
        for checkin in ownCheckins.sorted(by: { ($0.nextMs ?? Int64.max) < ($1.nextMs ?? Int64.max) }) {
            appendUnique(Self.makeCheckinMention(checkin, serverID: serverID, includeBotName: false, isCurrentBot: true))
        }

        // 5. Other bots' todo items on the same server (tagged with their bot name; hand-offs excluded)
        for todo in otherOpenTodos where todo.isFailed || todo.isInReview || todo.isInProgress {
            appendUnique(Self.makeTodoMention(todo, serverID: serverID, includeBotName: true, isCurrentBot: false))
        }
        for checklist in fleet.liveChecklists where !checklist.steps.isEmpty && !todoMatchesBot(bot, botID: checklist.botID, botName: checklist.botName) {
            for (index, step) in checklist.steps.enumerated() {
                appendUnique(Self.makeStepMention(
                    step: step,
                    number: index + 1,
                    scopeID: checklist.id,
                    botLabel: checklist.botName,
                    isCurrentBot: false
                ))
            }
        }
        for todo in otherOpenTodos where todo.isQueued {
            appendUnique(Self.makeTodoMention(todo, serverID: serverID, includeBotName: true, isCurrentBot: false))
        }
        for promise in Self.sortedPromises(otherPromises) {
            appendUnique(Self.makePromiseMention(promise, serverID: serverID, includeBotName: true, isCurrentBot: false))
        }
        for goal in otherGoals.sorted(by: { $0.updatedMs > $1.updatedMs }) {
            appendUnique(Self.makeGoalMention(goal, serverID: serverID, includeBotName: true, isCurrentBot: false))
        }
        for checkin in otherCheckins.sorted(by: { ($0.nextMs ?? Int64.max) < ($1.nextMs ?? Int64.max) }) {
            appendUnique(Self.makeCheckinMention(checkin, serverID: serverID, includeBotName: true, isCurrentBot: false))
        }

        return result
        }
    }

    /// Builds `#` todo mention candidates for a group chat: member bots' todos first, then other fleet items on their servers.
    func todoMentionItems(for group: GroupChat) -> [TodoMentionItem] {
        let groupMembers = members(of: group)
        var result: [TodoMentionItem] = []
        var seen: Set<String> = []

        func appendUnique(_ item: TodoMentionItem) {
            if seen.insert(item.id).inserted { result.append(item) }
        }

        func matchesAnyMember(botID: String, botName: String) -> Bool {
            groupMembers.contains { todoMatchesBot($0, botID: botID, botName: botName) }
        }

        // Unique Herdr servers represented in this group
        var seenServers: Set<String> = []
        let servers = groupMembers
            .filter { $0.backend == .herdr }
            .map { herdrServer(for: $0) }
            .filter { seenServers.insert($0.id).inserted }

        // Member bots' failed, in-review & in-progress bot todos
        for server in servers {
            guard let fleet = fleetTodosByServer[server.id] else { continue }
            let memberTodos = Self.sortedBotTodos(fleet.todos.filter { $0.isOpen && matchesAnyMember(botID: $0.botID, botName: $0.botName) })
            for todo in memberTodos where todo.isFailed || todo.isInReview || todo.isInProgress {
                appendUnique(Self.makeTodoMention(todo, serverID: server.id, includeBotName: true, isCurrentBot: true))
            }
        }

        // Member bots' live steps
        for member in groupMembers {
            let steps = effectiveLiveSteps(for: member)
            for (index, step) in steps.enumerated() {
                appendUnique(Self.makeStepMention(
                    step: step,
                    number: index + 1,
                    scopeID: member.id.uuidString.lowercased(),
                    botLabel: member.name,
                    isCurrentBot: true
                ))
            }
        }

        // Member bots' queued todos, promises, goals, check-ins (hand-offs are excluded from todos)
        for server in servers {
            guard let fleet = fleetTodosByServer[server.id] else { continue }
            let memberQueued = Self.sortedBotTodos(fleet.todos.filter { $0.isQueued && matchesAnyMember(botID: $0.botID, botName: $0.botName) })
            for todo in memberQueued {
                appendUnique(Self.makeTodoMention(todo, serverID: server.id, includeBotName: true, isCurrentBot: true))
            }
            for promise in Self.sortedPromises(fleet.promises.filter { matchesAnyMember(botID: $0.botID, botName: $0.botName) }) {
                appendUnique(Self.makePromiseMention(promise, serverID: server.id, includeBotName: true, isCurrentBot: true))
            }
            for goal in fleet.goals.filter({ matchesAnyMember(botID: $0.botID, botName: $0.botName) }).sorted(by: { $0.updatedMs > $1.updatedMs }) {
                appendUnique(Self.makeGoalMention(goal, serverID: server.id, includeBotName: true, isCurrentBot: true))
            }
            for checkin in fleet.checkins.filter({ matchesAnyMember(botID: $0.botID, botName: $0.botName) }).sorted(by: { ($0.nextMs ?? Int64.max) < ($1.nextMs ?? Int64.max) }) {
                appendUnique(Self.makeCheckinMention(checkin, serverID: server.id, includeBotName: true, isCurrentBot: true))
            }
        }

        // Other fleet todo items on the same servers (hand-offs excluded)
        for server in servers {
            guard let fleet = fleetTodosByServer[server.id] else { continue }
            let otherTodos = Self.sortedBotTodos(fleet.todos.filter { $0.isOpen && !matchesAnyMember(botID: $0.botID, botName: $0.botName) })
            for todo in otherTodos where todo.isFailed || todo.isInReview || todo.isInProgress {
                appendUnique(Self.makeTodoMention(todo, serverID: server.id, includeBotName: true, isCurrentBot: false))
            }
            for checklist in fleet.liveChecklists where !checklist.steps.isEmpty && !matchesAnyMember(botID: checklist.botID, botName: checklist.botName) {
                for (index, step) in checklist.steps.enumerated() {
                    appendUnique(Self.makeStepMention(
                        step: step,
                        number: index + 1,
                        scopeID: checklist.id,
                        botLabel: checklist.botName,
                        isCurrentBot: false
                    ))
                }
            }
            for todo in otherTodos where todo.isQueued {
                appendUnique(Self.makeTodoMention(todo, serverID: server.id, includeBotName: true, isCurrentBot: false))
            }
            for promise in Self.sortedPromises(fleet.promises.filter { !matchesAnyMember(botID: $0.botID, botName: $0.botName) }) {
                appendUnique(Self.makePromiseMention(promise, serverID: server.id, includeBotName: true, isCurrentBot: false))
            }
            for goal in fleet.goals.filter({ !matchesAnyMember(botID: $0.botID, botName: $0.botName) }).sorted(by: { $0.updatedMs > $1.updatedMs }) {
                appendUnique(Self.makeGoalMention(goal, serverID: server.id, includeBotName: true, isCurrentBot: false))
            }
            for checkin in fleet.checkins.filter({ !matchesAnyMember(botID: $0.botID, botName: $0.botName) }).sorted(by: { ($0.nextMs ?? Int64.max) < ($1.nextMs ?? Int64.max) }) {
                appendUnique(Self.makeCheckinMention(checkin, serverID: server.id, includeBotName: true, isCurrentBot: false))
            }
        }

        return result
    }

    // MARK: - Mention Builders

    static func sortedBotTodos(_ todos: [FleetBotTodo]) -> [FleetBotTodo] {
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

    static func todoStatusLabel(_ todo: FleetBotTodo) -> String {
        switch todo.parsedStatus {
        case .failed: "Failed"
        case .inReview: "In review"
        case .inProgress: "In progress"
        case .queued: "Queued"
        case .done: "Done"
        case .dismissed: "Dismissed"
        }
    }

    static func todoSymbol(_ todo: FleetBotTodo) -> String {
        switch todo.parsedStatus {
        case .failed: "exclamationmark.triangle.fill"
        case .inReview: "checkmark.shield"
        case .inProgress: todo.parsedSource == .helper ? "bolt.circle.fill" : "circle.dotted"
        case .queued: "tray"
        case .done: "checkmark.circle.fill"
        case .dismissed: "minus.circle"
        }
    }

    static func makeTodoMention(
        _ todo: FleetBotTodo,
        serverID: String,
        includeBotName: Bool,
        isCurrentBot: Bool
    ) -> TodoMentionItem {
        var parts: [String] = []
        if includeBotName, !todo.botName.isEmpty { parts.append(todo.botName) }
        parts.append(todoStatusLabel(todo))
        if todo.parsedSource == .helper { parts.append("Helper") }
        if let eta = todo.eta?.trimmingCharacters(in: .whitespacesAndNewlines), !eta.isEmpty, todo.isQueued {
            parts.append("ETA \(eta)")
        } else if let detail = todo.detail?.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty,
                  todo.isFailed || todo.isInReview {
            parts.append(TodoMention.truncatedTitle(detail, limit: 36))
        }
        return TodoMentionItem(
            id: "todo:\(serverID):\(todo.id)",
            kind: .todo,
            token: todo.mentionToken,
            title: todo.title,
            subtitle: parts.joined(separator: " · "),
            symbol: todoSymbol(todo),
            isCurrentBot: isCurrentBot
        )
    }

    static func sortedPromises(_ promises: [FleetPromiseTodo]) -> [FleetPromiseTodo] {
        promises.sorted { lhs, rhs in
            if lhs.overdue != rhs.overdue { return lhs.overdue }
            let lDue = lhs.dueMs ?? Int64.max
            let rDue = rhs.dueMs ?? Int64.max
            if lDue != rDue { return lDue < rDue }
            return lhs.createdMs > rhs.createdMs
        }
    }

    static func stepSymbol(_ step: HerdrTodoStep) -> String {
        switch step.parsedStatus {
        case .done: "checkmark.circle.fill"
        case .inProgress: "circle.dotted"
        case .pending: "circle"
        case .skipped: "minus.circle"
        case .failed: "xmark.circle.fill"
        }
    }

    static func stepStatusLabel(_ step: HerdrTodoStep) -> String {
        switch step.parsedStatus {
        case .done: "Done"
        case .inProgress: "In progress"
        case .pending: "Pending"
        case .skipped: "Skipped"
        case .failed: "Failed"
        }
    }

    static func makeStepMention(
        step: HerdrTodoStep,
        number: Int,
        scopeID: String,
        botLabel: String?,
        isCurrentBot: Bool
    ) -> TodoMentionItem {
        let status = stepStatusLabel(step)
        let subtitle: String
        if let botLabel, !botLabel.isEmpty {
            subtitle = "\(botLabel) · \(status)"
        } else {
            subtitle = status
        }
        return TodoMentionItem(
            id: "step:\(scopeID):\(number)",
            kind: .step,
            token: "#\(number)",
            title: step.title,
            subtitle: subtitle,
            symbol: stepSymbol(step),
            isCurrentBot: isCurrentBot
        )
    }

    static func makePromiseMention(
        _ promise: FleetPromiseTodo,
        serverID: String,
        includeBotName: Bool,
        isCurrentBot: Bool
    ) -> TodoMentionItem {
        var parts: [String] = []
        if includeBotName, !promise.botName.isEmpty { parts.append(promise.botName) }
        if promise.overdue { parts.append("Overdue") }
        let subtitle = parts.isEmpty ? "Promise" : parts.joined(separator: " · ")
        return TodoMentionItem(
            id: "promise:\(serverID):\(promise.id)",
            kind: .promise,
            token: "#promise-\(promise.id)",
            title: promise.text,
            subtitle: subtitle,
            symbol: promise.overdue ? "exclamationmark.circle.fill" : "checkmark.circle",
            isCurrentBot: isCurrentBot
        )
    }

    static func makeGoalMention(
        _ goal: FleetGoalTodo,
        serverID: String,
        includeBotName: Bool,
        isCurrentBot: Bool
    ) -> TodoMentionItem {
        let isPaused = goal.pause != nil || goal.state.lowercased() == "paused"
        let stateLabel = isPaused ? "Paused" : goal.state.capitalized
        var parts: [String] = []
        if includeBotName, !goal.botName.isEmpty { parts.append(goal.botName) }
        if !stateLabel.isEmpty { parts.append(stateLabel) }
        let subtitle = parts.isEmpty ? "Goal" : parts.joined(separator: " · ")
        return TodoMentionItem(
            id: "goal:\(serverID):\(goal.id)",
            kind: .goal,
            token: "#goal-\(goal.id)",
            title: goal.objective,
            subtitle: subtitle,
            symbol: "flag",
            isCurrentBot: isCurrentBot
        )
    }

    static func makeCheckinMention(
        _ checkin: FleetCheckinTodo,
        serverID: String,
        includeBotName: Bool,
        isCurrentBot: Bool
    ) -> TodoMentionItem {
        var parts: [String] = []
        if includeBotName, !checkin.botName.isEmpty { parts.append(checkin.botName) }
        if !checkin.schedule.isEmpty { parts.append(checkin.schedule) }
        let subtitle = parts.isEmpty ? "Check-in" : parts.joined(separator: " · ")
        return TodoMentionItem(
            id: "checkin:\(serverID):\(checkin.id)",
            kind: .checkin,
            token: "#checkin-\(checkin.id)",
            title: checkin.text,
            subtitle: subtitle,
            symbol: "clock",
            isCurrentBot: isCurrentBot
        )
    }
}
