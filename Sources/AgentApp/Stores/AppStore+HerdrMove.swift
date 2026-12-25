import Foundation

// phase 2: remove — one server (0.8.154): nothing in the app moves bots between servers any more; this is unused.
/// The source must answer before staging routines or interrupting any work.
struct HerdrMoveSourceUnavailable: LocalizedError {
    let server: HerdrServer
    let underlying: Error
    var problem: HerdrSetupProblem { HerdrSetupProblem.of(underlying) }
    var errorDescription: String? { "Source workspace " + server.name + ". " + problem.line(for: server) }
}

enum HerdrMoveMapping {
    case matching
    case one(template: String, model: String)
}

struct HerdrServerMoveRecord {
    struct Choice: Equatable {
        let template: String
        let model: String
    }

    struct Change {
        let botID: UUID
        let name: String
        let before: Choice
        let after: Choice
        let projects: [HerdrBotProject]
        let wasMain: Bool
        let isMain: Bool
        let carryOver: AppStore.HerdrCarryOver?
        let sourceLaunch: HerdrAgentLaunch?
        let messageCount: Int
        let skippedCarry: Bool
    }

    let id = UUID()
    let source: HerdrServer
    let destination: HerdrServer
    let changes: [Change]
    let carryHistory: Bool
    let skipped: [String]
    var cleanup = Cleanup()
    var receipts: [RoutineMoveReceipt] = []
    var webhookOwners: Set<UUID> { Set(receipts.filter(\.webhook).map(\.owner)) }
    var activationPending = false
    var resumed: [String] = []

    struct Cleanup {
        var stopped = 0
        var stoppedSourceAgents: Set<UUID> = []
        var busy: [String] = []
        var failed: [String] = []
    }
}

enum HerdrMoveError: LocalizedError {
    case documentReviewUnavailable
    case sessionCapUnavailable
    case serversChanged, sameWorkspace, selectionChanged, aiUnavailable, undoUnavailable, undoBusy, mainChanged, saveFailed, toolReviewUnavailable

    var errorDescription: String? {
        switch self {
        case .serversChanged: "A server changed while this sheet was open. Open Move Bots again to see the current servers."
        case .sameWorkspace: "Both connections lead to the same Herdr workspace. Choose another destination server."
        case .selectionChanged: "The selected bots changed. Review the bot list and try again."
        case .documentReviewUnavailable: "Choose a standard OpenCode API template on a workspace that supports read-only document review."
        case .sessionCapUnavailable: "Choose a standard OpenCode API template on a workspace that supports session spending limits."
        case .toolReviewUnavailable: "Choose an available runtime that supports review before every tool call."
        case .aiUnavailable: "The selected AI or model is unavailable on the destination server. Go back and check the connection."
        case .undoUnavailable: "A moved bot’s settings changed. This move can no longer be undone as a group."
        case .undoBusy: "A moved bot is still answering. Wait for the reply to finish, then try Undo again."
        case .mainChanged: "The source server already has a new Main bot. Choose None in its Main bot setting before undoing this move."
        case .saveFailed: "Couldn’t save the move. Check that SwarmHub can write to its data folder and try again."
        }
    }
}

extension AppStore {
    func movableHerdrBots(on server: HerdrServer) -> [Bot] {
        herdrBots(on: server).filter { !$0.isReadOnlyArchive && !$0.isDemo }
    }

    func herdrBotIsBusy(_ bot: Bot) -> Bool {
        herdrStreaming.contains(bot.id) || runningTurns.values.contains { $0.botID == bot.id }
            || herdrPresence(for: bot)?.isActive == true && herdrReadiness[bot.id]?.isStarting != true
            || hasActiveQueuedReceipt(in: bot)
            || herdrHasWorkingHelpers(bot)
    }

    /// True when a message has a live, non-retired server-queued receipt on the bot's current server.
    /// Ignores stale receipts left behind by cancelled, stopped, finished, errored, or old-core turns.
    func hasActiveQueuedReceipt(in bot: Bot, workspace: HerdrClient.Workspace? = nil) -> Bool {
        let serverID = herdrServer(for: bot).id
        let activeTaskIDs: Set<Int>? = workspace?.taskStatuses.map { statuses in
            Set(statuses.compactMap { status in
                guard !status.final, UUID(uuidString: status.bot) == bot.id else { return nil }
                return status.taskId
            })
        }
        return bot.messages.contains { row in
            guard let receipt = row.deliveryReceipt, receipt.personQueued == true,
                  receipt.server == serverID,
                  row.turnState == .incomplete,
                  row.metadata[TurnKey.why] != "error",
                  row.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  let user = trigger(of: row, in: bot),
                  !user.workspaceRetired,
                  HerdrMessageDelivery(user) == .queued else { return false }
            if let core = workspace?.core, !receipt.core.isEmpty, receipt.core != core { return false }
            if let activeTaskIDs, let taskID = receipt.taskID, !activeTaskIDs.contains(taskID) { return false }
            return true
        }
    }

    /// True when the bot's current direct session has a helper that is actively working (not an old
    /// unanswered helper that already went idle/done/error, nor a helper from an archived or group session).
    func herdrHasWorkingHelpers(_ bot: Bot) -> Bool {
        let liveSession = herdrPresence(for: bot)?.session
        return herdrHelpers.contains { key, list in
            guard key.botID == bot.id, key.groupRuntime == nil, key.archive == nil else { return false }
            if let liveSession, list.parent != liveSession { return false }
            if list.nativeThreads.contains(where: \.isWorking) { return true }
            return list.helpers.contains { helper in
                guard helper.isLive, helper.answered != true else { return false }
                switch helper.status?.state {
                case "working", "running", "blocked": return true
                case "idle", "done", "error": return false
                default: return helper.openTask == true
                }
            }
        }
    }

    func herdrMoveWorkspace(on server: HerdrServer, key: String? = nil) async throws -> HerdrClient.Workspace {
        let workspace = try await herdrClient(for: server, token: key).workspace()
        guard workspace.core != nil else { throw BackendError.unavailable(HerdrSetupProblem.noCore.line(for: server)) }
        return workspace
    }

    func herdrMoveDefault(in templates: [HerdrClient.Template]) -> HerdrClient.Template? {
        let shared = defaults.string(forKey: HerdrBackend.templateKey)
        return templates.first { $0.name == shared } ?? templates.first
    }

    /// Read both servers first. Apply all eligible bots' settings in one main-actor transaction, then clean up.
    func moveHerdrBots(_ selected: Set<UUID>, from source: HerdrServer, to destination: HerdrServer,
                       mapping: HerdrMoveMapping, carryHistory: Bool, stopIdleAgents: Bool, resumeActiveWork: Bool = false) async throws -> HerdrServerMoveRecord {
        try checkHerdrMoveServers(source: source, destination: destination)
        guard !herdrMoveInProgress else { throw HerdrMoveError.selectionChanged }
        herdrMoveInProgress = true
        defer { herdrMoveInProgress = false }
        try await recoverRoutineMove(from: source, to: destination)
        let destinationClient = try herdrClient(for: destination)
        let destinationWorkspace = try await herdrMoveWorkspace(on: destination)
        let templates = destinationWorkspace.templates.filter { $0.error == nil }
        guard let fallback = herdrMoveDefault(in: templates) else { throw HerdrMoveError.aiUnavailable }

        // A failed model discovery still leaves the models published in the template available.
        var offered: [String: [HerdrClient.Template.Model]] = [:]
        let templatesToRead: [HerdrClient.Template]
        let explicit: HerdrClient.Template?
        switch mapping {
        case .matching:
            explicit = nil
            templatesToRead = templates
        case .one(let name, _):
            guard let template = templates.first(where: { $0.name == name }) else { throw HerdrMoveError.aiUnavailable }
            explicit = template
            templatesToRead = [template]
        }
        for template in templatesToRead where template.takesModel {
            offered[template.name] = (try? await destinationClient.models(for: template)) ?? template.models ?? []
        }
        if case .one(_, let model) = mapping, let explicit, explicit.takesModel,
           model != HerdrModelChoice.recommended, model != "",
           offered[explicit.name]?.contains(where: { $0.id == model }) != true,
           !(explicit.modelAgent?.caseInsensitiveCompare("OpenCode") == .orderedSame && HerdrModelChoice.apiModelID(model) == model) {
            throw HerdrMoveError.aiUnavailable
        }

        let sourceClient: HerdrClient
        let workspace: HerdrClient.Workspace
        do {
            sourceClient = try herdrClient(for: source)
            workspace = try await sourceClient.workspace()
        } catch {
            try Task.checkCancellation()
            throw HerdrMoveSourceUnavailable(server: source, underlying: error)
        }
        guard let sourceCore = workspace.core else { throw HerdrMoveError.serversChanged }
        if sourceCore == destinationWorkspace.core { throw HerdrMoveError.sameWorkspace }
        try Task.checkCancellation()
        try checkHerdrMoveServers(source: source, destination: destination)
        let targets = movableHerdrBots(on: source).filter { selected.contains($0.id) }
        guard !selected.isEmpty, targets.count == selected.count,
              targets.allSatisfy({ !herdrMovesCleaning.contains($0.id) }) else { throw HerdrMoveError.selectionChanged }

        var interrupted: [UUID: MoveCheckpoint] = [:]
        if resumeActiveWork {
            herdrMovingWork.formUnion(selected)
        }
        defer {
            herdrMovingWork.subtract(selected)
            sendQueuedNextMessage()
        }
        var skipped: [String] = []
        let mainAvailable = herdrMainBot(on: destination) == nil
        var names: [UUID: [String]] = [:]
        var warmStarts: [Task<Void, Never>] = []
        let changes = targets.compactMap { bot -> HerdrServerMoveRecord.Change? in
            let agentNames = herdrExistingAgentNames(for: bot)
            let agents = moveAgents(named: agentNames, in: workspace)
            if bot.goal?.state.active == true {
                skipped.append(bot.name)
                return nil
            }
            if herdrBotIsBusy(bot) || agents.contains(where: { herdrAgentIsBusy($0, in: workspace.agents) }) {
                if resumeActiveWork, let checkpoint = moveCheckpoint(for: bot, agents: agents, workspace: workspace) {
                    interrupted[bot.id] = checkpoint
                } else {
                    skipped.append(bot.name)
                    return nil
                }
            }

            let before = herdrMoveChoice(for: bot)
            let match = matchingMoveTemplate(for: bot, source: workspace.templates, destination: templates)
            let template = explicit ?? match ?? fallback
            let model: String
            if !template.takesModel { model = "" }
            else if case .one(_, let chosen) = mapping { model = chosen }
            else if match != nil, offered[template.name]?.contains(where: { $0.id == before.model }) == true { model = before.model }
            else { model = HerdrModelChoice.recommended }
            let wasMain = createsHerdrBots(bot)
            let isMain = wasMain && mainAvailable
            names[bot.id] = agentNames
            if let warming = herdrWarming[bot.id] { warmStarts.append(warming) }
            let launch = agents.first { $0.name == agentNames[0] || HerdrClient.suffix(of: $0.name) == HerdrClient.suffix(of: agentNames[0]) }
                .map { HerdrAgentLaunch(server: source.id, core: sourceCore, address: $0.address, createdMs: $0.createdMs) }
            return .init(botID: bot.id, name: bot.name, before: before, after: .init(template: template.name, model: model),
                         projects: herdrProjects(for: bot), wasMain: wasMain, isMain: isMain,
                         carryOver: herdrCarryOver(for: bot), sourceLaunch: launch, messageCount: bot.messages.count,
                         skippedCarry: herdrMoveSkipsCarry(bot))
        }
        var record = HerdrServerMoveRecord(source: source, destination: destination, changes: changes, carryHistory: carryHistory, skipped: skipped)
        guard !changes.isEmpty else { return record }
        let byID = Dictionary(uniqueKeysWithValues: targets.map { ($0.id, $0) })
        var reviewedBindings: [UUID: HerdrClient.BotAgentSettings.ReviewedRole] = [:]
        do {
            for change in changes {
                guard let bot = byID[change.botID] else { continue }
                try await copyRoleRestrictions(for: bot, to: destinationClient, template: change.after.template, templates: templates)
                var preference = bot.requiresToolReview
                if preference != true && workspace.templates.contains(where: { $0.supportsToolReview != nil }) {
                    preference = try await sourceClient.botAgentSettings(for: bot.id).reviewEveryTool ?? preference
                }
                if bot.reviewedRole != nil {
                    reviewedBindings[bot.id] = try await confirmMovedReview(for: bot, on: destination, template: change.after.template)
                } else {
                    try await copyToolReview(preference, for: bot, to: destinationClient, template: change.after.template, templates: templates)
                }
                await copyAutoMode(for: bot, from: sourceClient, to: destinationClient, toolReview: preference)
            }
            record.receipts = try await stageRoutines(record, workspace: workspace, destination: destinationWorkspace, reviewedBindings: reviewedBindings)
            for change in changes {
                guard let checkpoint = interrupted[change.botID], let bot = byID[change.botID] else { continue }
                if try await interruptForMove(bot, checkpoint: checkpoint, source: source, core: sourceCore, client: sourceClient) {
                    record.resumed.append(bot.name)
                }
            }
            try Task.checkCancellation()
            try checkHerdrMoveServers(source: source, destination: destination)
            guard !changes.contains(where: \.isMain) || herdrMainBot(on: destination) == nil,
                  changes.allSatisfy({ change in
                guard let bot = byID[change.botID] else { return false }
                return bots.contains(bot) && herdrServer(for: bot) == source && !herdrBotIsBusy(bot)
                    && herdrMoveChoice(for: bot) == change.before && createsHerdrBots(bot) == change.wasMain
            }) else { throw HerdrMoveError.selectionChanged }
            try applyHerdrMoveRoles(changes.compactMap { change in byID[change.botID].map { ($0, change.isMain) } })
        } catch {
            // Cancellation of the UI task must not cancel its compensation requests.
            try await Task { try await self.recoverRoutineMove(from: source, to: destination) }.value
            throw error
        }
        for change in changes {
            guard let bot = byID[change.botID] else { continue }
            if let binding = reviewedBindings[bot.id] { bot.reviewedRole = binding }
            applyHerdrMoveChoice(change.after, server: destination, to: bot)
            if carryHistory || interrupted[bot.id] != nil { armHerdrCarryOver(for: [bot], running: [:]) }
            else { setHerdrCarryOver(nil, for: bot) }
            setHerdrMoveSkipsCarry(!carryHistory && interrupted[bot.id] == nil, for: bot)
            latestHerdrMoves[bot.id] = record.id
        }
        do {
            try await recoverRoutineMove(from: source, to: destination)
        } catch { record.activationPending = true }
        if !reviewedBindings.isEmpty { saveNow() }
        objectWillChange.send()

        if stopIdleAgents {
            let moving = changes.map(\.botID)
            herdrMovesCleaning.formUnion(moving)
            defer { herdrMovesCleaning.subtract(moving) }
            for task in warmStarts { await task.value }
            record.cleanup = await cleanHerdrMove(record, client: sourceClient, names: names)
        }
        return record
    }

    /// Restores every bot together. If the move is no longer the latest change, leave the whole batch as it is.
    func undoHerdrMove(_ record: HerdrServerMoveRecord) async throws {
        guard !herdrMoveInProgress else { throw HerdrMoveError.undoBusy }
        herdrMoveInProgress = true
        defer { herdrMoveInProgress = false }
        let beforeUndo = try validatedUndoTargets(for: record)
        var reviewedBindings: [UUID: HerdrClient.BotAgentSettings.ReviewedRole] = [:]
        if beforeUndo.contains(where: { $0.0.documentReadOnly || $0.0.requiresToolReview != nil || $0.0.sessionCapCents != nil }) {
            let source = try herdrClient(for: record.source)
            let destination = try herdrClient(for: record.destination)
            let templates = try await source.workspace().templates
            let canRead = try await destination.workspace().templates.contains { $0.supportsToolReview != nil }
            for (bot, change) in beforeUndo {
                var current = bot.requiresToolReview
                if canRead && current == false { current = try await destination.botAgentSettings(for: bot.id).reviewEveryTool ?? current }
                let original = change.before.template.isEmpty ? herdrMoveDefault(in: templates)?.name : change.before.template
                try await copyRoleRestrictions(for: bot, to: source, template: original, templates: templates)
                if bot.reviewedRole != nil {
                    reviewedBindings[bot.id] = try await confirmMovedReview(for: bot, on: record.source, template: original)
                } else {
                    try await copyToolReview(current, for: bot, to: source, template: original, templates: templates)
                }
            }
        }
        let targets: [(Bot, HerdrServerMoveRecord.Change)]
        do {
            try await suspendRoutineMove(record)
            try Task.checkCancellation()
            targets = try validatedUndoTargets(for: record)
            try applyHerdrMoveRoles(targets.map { ($0, $1.wasMain) })
        } catch {
            try await Task { try await self.recoverRoutineMove(from: record.source, to: record.destination) }.value
            throw error
        }
        for (bot, change) in targets {
            if let binding = reviewedBindings[bot.id] { bot.reviewedRole = binding }
            applyHerdrMoveChoice(change.before, server: record.source, to: bot)
            setHerdrProjects(change.projects, for: bot)
            let sourceStopped = record.cleanup.stoppedSourceAgents.contains(bot.id)
            if let previous = change.carryOver { setHerdrCarryOver(previous, for: bot) }
            else if sourceStopped { armHerdrCarryOver(for: [bot], running: [:]) }
            else if record.carryHistory {
                let launch = bot.messages.count == change.messageCount ? change.sourceLaunch : nil
                armHerdrCarryOver(for: [bot], running: launch.map { [bot.id: $0] } ?? [:])
            } else { setHerdrCarryOver(nil, for: bot) }
            setHerdrMoveSkipsCarry(!sourceStopped && (change.skippedCarry || !record.carryHistory && change.carryOver == nil), for: bot)
            latestHerdrMoves[bot.id] = nil
        }
        if !reviewedBindings.isEmpty { saveNow() }
        try await recoverRoutineMove(from: record.source, to: record.destination)
        objectWillChange.send()
    }

    private func copyRoleRestrictions(for bot: Bot, to client: HerdrClient, template: String?, templates: [HerdrClient.Template]) async throws {
        let target = templates.first { $0.name == template && $0.error == nil }
        if bot.documentReadOnly {
            guard target?.supportsDocumentReview == true, try await client.enableDocumentReview(for: bot.id).documentReadOnly == true else {
                throw HerdrMoveError.documentReviewUnavailable
            }
        }
        guard let cap = bot.sessionCapCents else { return }
        guard target?.supportsSessionCap == true, try await client.setSessionCap(cap, for: bot.id).sessionCapCents == cap else {
            throw HerdrMoveError.sessionCapUnavailable
        }
    }

    /// A move never changes how much a bot asks: the destination takes the source's Auto mode.
    /// Review before every tool call has already turned Auto off there.
    private func copyAutoMode(for bot: Bot, from source: HerdrClient, to destination: HerdrClient, toolReview: Bool?) async {
        guard toolReview != true, let auto = try? await source.botAgentSettings(for: bot.id).autoMode else { return }
        _ = try? await destination.setProjectAutoMode(auto, for: bot.id, existingAgents: [])
    }

    private func confirmMovedReview(for bot: Bot, on server: HerdrServer, template: String?) async throws -> HerdrClient.BotAgentSettings.ReviewedRole {
        let offers = try await reviewedRuntimes(on: server)
        guard let source = bot.reviewedRole,
              let selected = offers.first(where: { $0.template.name == template && $0.program == source.program }),
              let binding = selected.binding(for: bot.id) else {
            throw HerdrMoveError.toolReviewUnavailable
        }
        try await herdrClient(for: server).confirmToolReview(binding)
        return binding
    }

    private func copyToolReview(_ preference: Bool?, for bot: Bot, to client: HerdrClient,
                                template: String?, templates: [HerdrClient.Template]) async throws {
        guard let preference else { return }
        let target = templates.first { $0.name == template && $0.error == nil }
        if preference && target?.supportsToolReview != true { throw HerdrMoveError.toolReviewUnavailable }
        if templates.contains(where: { $0.supportsToolReview != nil }) {
            let saved = try await client.setToolReview(preference, for: bot.id)
            guard saved.reviewEveryTool == preference, !preference || !saved.autoMode else { throw HerdrMoveError.toolReviewUnavailable }
        }
        bot.requiresToolReview = preference
    }

    private func validatedUndoTargets(for record: HerdrServerMoveRecord) throws -> [(Bot, HerdrServerMoveRecord.Change)] {
        try checkHerdrMoveServers(source: record.source, destination: record.destination)
        let current = movableHerdrBots(on: record.destination)
        let targets = try record.changes.map { change in
            guard let bot = current.first(where: { $0.id == change.botID }), latestHerdrMoves[bot.id] == record.id,
                  herdrMoveChoice(for: bot) == change.after, herdrProjects(for: bot).isEmpty, createsHerdrBots(bot) == change.isMain else {
                throw HerdrMoveError.undoUnavailable
            }
            guard !herdrMovesCleaning.contains(bot.id), !herdrBotIsBusy(bot) else { throw HerdrMoveError.undoBusy }
            return (bot, change)
        }
        if record.changes.contains(where: \.wasMain), herdrMainBot(on: record.source) != nil { throw HerdrMoveError.mainChanged }
        return targets
    }

    private func checkHerdrMoveServers(source: HerdrServer, destination: HerdrServer) throws {
        guard persistenceEnabled else { throw HerdrMoveError.saveFailed }
        guard source.id != destination.id, herdrServer(id: source.id) == source, herdrServer(id: destination.id) == destination else {
            throw HerdrMoveError.serversChanged
        }
    }

    private func herdrMoveChoice(for bot: Bot) -> HerdrServerMoveRecord.Choice {
        .init(template: defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id)) ?? "", model: herdrModel(for: bot))
    }

    private func matchingMoveTemplate(for bot: Bot, source: [HerdrClient.Template], destination: [HerdrClient.Template]) -> HerdrClient.Template? {
        let name = herdrTemplate(for: bot) ?? source.first(where: { $0.error == nil })?.name
        let origin = source.first(where: { $0.name == name }) ?? herdrAgentReadings[bot.id]?.runtime
        func sameProgram(_ candidate: HerdrClient.Template) -> Bool {
            guard let origin else { return candidate.name == name }
            if let harness = origin.runtime?.harness, candidate.runtime?.harness?.caseInsensitiveCompare(harness) == .orderedSame { return true }
            if let program = origin.programName ?? origin.modelAgent {
                return (candidate.programName ?? candidate.modelAgent)?.caseInsensitiveCompare(program) == .orderedSame
            }
            return candidate.name == name
        }
        let matches = destination.filter(sameProgram)
        return matches.first { $0.name == name } ?? matches.first
    }

    /// Save role changes with rollback before changing server bindings and runtime caches.
    private func applyHerdrMoveRoles(_ roles: [(Bot, Bool)]) throws {
        var changed = roles.filter { $0.0.canManageBots != $0.1 }
        if let main = roles.first(where: { createsHerdrBots($0.0) }) {
            let moving = Set(roles.map { $0.0.id })
            let duplicates = duplicateHerdrMainBots(of: main.0)
            changed += duplicates.filter { !moving.contains($0.id) }.map { ($0, false) }
        }
        guard !changed.isEmpty else { return }
        let transaction = SetupTransaction(self)
        for (bot, role) in changed {
            let before = bot.canManageBots
            transaction.record { bot.canManageBots = before }
            bot.canManageBots = role
        }
        do { try transaction.run { try saveThrowing() } }
        catch { throw HerdrMoveError.saveFailed }
    }

    private func applyHerdrMoveChoice(_ choice: HerdrServerMoveRecord.Choice, server: HerdrServer, to bot: Bot) {
        setHerdrServer(server.id, for: bot) // Also clears the old server's project grants and readings.
        setHerdrTemplate(choice.template, for: bot)
        setHerdrModel(choice.model, for: bot)
        clearAutoSwitch(bot.id)
        markModelSwitch(bot)
    }

    private func moveAgents(named names: [String], in workspace: HerdrClient.Workspace) -> [HerdrClient.Agent] {
        guard let direct = names.first else { return [] }
        let groups = Set(names.dropFirst())
        return workspace.agents.filter {
            $0.isLive && $0.parent == nil && (groups.contains($0.name) || $0.name == direct
                || HerdrClient.suffix(of: $0.name) == HerdrClient.suffix(of: direct))
        }
    }

    func herdrAgentIsBusy(_ agent: HerdrClient.Agent, in agents: [HerdrClient.Agent]) -> Bool {
        agent.firstMessage?.sent == false || ["working", "blocked"].contains(agent.status?.state ?? "")
            || agents.contains { $0.isLive && $0.parent == agent.ref }
    }

    private func cleanHerdrMove(_ record: HerdrServerMoveRecord, client: HerdrClient?, names: [UUID: [String]]) async -> HerdrServerMoveRecord.Cleanup {
        var result = HerdrServerMoveRecord.Cleanup()
        guard let client, let workspace = try? await client.workspace(useCache: false), let core = workspace.core else {
            result.failed = record.changes.map(\.name)
            return result
        }
        for change in record.changes {
            // Undo restores the original binding, including the source session.
            if record.receipts.contains(where: { $0.owner == change.botID }) { continue }
            let agents = moveAgents(named: names[change.botID] ?? [], in: workspace)
            guard !agents.isEmpty else { continue }
            var busy = false
            var failed = false
            for agent in agents {
                // Recheck the exact launch immediately before ending it. A new task or helper may have started.
                guard herdrServer(id: record.source.id) == record.source,
                      let current = try? await client.workspace(useCache: false), current.core == workspace.core else { failed = true; break }
                guard let live = current.agents.first(where: { $0.isLive && $0.ref == agent.ref }) else { continue }
                guard !herdrAgentIsBusy(live, in: current.agents), live.isIdleForRollover else { busy = true; continue }
                if let bot = bots.first(where: { $0.id == change.botID }), herdrServer(for: bot).id == record.source.id {
                    busy = true
                    continue
                }
                do {
                    try await client.end(live)
                    result.stopped += 1
                    let launch = HerdrAgentLaunch(server: record.source.id, core: core, address: live.address, createdMs: live.createdMs)
                    if change.sourceLaunch == launch { result.stoppedSourceAgents.insert(change.botID) }
                }
                catch HerdrClient.Failure.http(404, _) { }
                catch { failed = true }
            }
            if busy { result.busy.append(change.name) }
            if failed { result.failed.append(change.name) }
        }
        return result
    }

    static func herdrMoveSkipsCarryKey(_ id: UUID) -> String { "herdr.moveWithoutCarry.\(id)" }

    func herdrMoveSkipsCarry(_ bot: Bot) -> Bool { defaults.bool(forKey: Self.herdrMoveSkipsCarryKey(bot.id)) }

    func setHerdrMoveSkipsCarry(_ skip: Bool, for bot: Bot) {
        let key = Self.herdrMoveSkipsCarryKey(bot.id)
        if skip { defaults.set(true, forKey: key) }
        else { defaults.removeObject(forKey: key) }
    }
}
