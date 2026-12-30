import Foundation

/// Whether a Herdr bot's agent is running, as the chat header says it. A bot with no agent has no entry.
enum HerdrAgentReadiness: Equatable, Sendable {
    /// Its agent program is starting (`program`: the server's name for it); a message sent now waits for it.
    case starting(program: String?)
    /// Running and ready: a message is answered without waiting for the agent program to start.
    case ready
    /// Running, but showing a prompt in its terminal: it takes no message until the person has answered there.
    case blocked(program: String?)
    /// The person's newest message has not reached the agent. No server reading says this; `headerReadiness` does.
    case queued

    /// What the server's list says about a bot's agent; nil when it has none.
    init?(_ agent: HerdrClient.Agent?, in workspace: HerdrClient.Workspace) { self.init(agent, program: agent.flatMap(workspace.program(of:))) }

    init?(_ agent: HerdrClient.Agent?, program: String?) {
        guard let agent, agent.isLive else { return nil }
        if agent.status?.state == "blocked" { self = .blocked(program: program) } else if agent.isStarting { self = .starting(program: program) } else { self = .ready }
    }

    var isStarting: Bool { if case .starting = self { true } else { false } }
    var isBlocked: Bool { if case .blocked = self { true } else { false } }

    /// The header's word, and what it means when the pointer rests on it.
    var word: String {
        switch self {
        case .starting(let program): "Starting \(program ?? "its agent")…"
        case .ready: "Ready"
        case .blocked: "Check terminal"
        case .queued: L10n.tr("Message queued…")
        }
    }

    var help: String {
        switch self {
        case .starting: "It is starting. You can write now: your message is delivered as soon as it is ready."
        case .ready: "Ready: a reply starts at once."
        case .blocked(let program): "The terminal status for \(program ?? "this agent") needs another check."
        case .queued: L10n.tr("Your message is waiting to be delivered. The bot starts as soon as it has it.")
        }
    }
}

/// Starting a Herdr bot's agent ahead of its first message. An agent program takes from several seconds to a minute to
/// start, and a first message used to wait for all of it. So the app starts the agent of the bot whose chat is on
/// screen (when the chat opens, at launch, and when the app comes back to the front) if none is running, with no task:
/// the first message then finds a running agent and carries what a first task carries (`HerdrClient.deliver`).
/// Only the bot on screen, never the whole roster, and never a second agent for a bot: a message sent while a start
/// is on its way waits for it (`HerdrBackend.starting`). A start that fails changes nothing: the first message starts
/// the agent as before. The server ends an agent that is never written to after its own idle limit.
extension AppStore {
    // MARK: The switch

    /// "Keep its agent ready", on unless the person turned it off.
    static func herdrKeepsReadyKey(_ botID: UUID) -> String { "herdrKeepReady.\(botID.uuidString.lowercased())" }
    func herdrKeepsReady(_ bot: Bot) -> Bool { defaults.object(forKey: Self.herdrKeepsReadyKey(bot.id)) as? Bool ?? true }

    func setHerdrKeepsReady(_ on: Bool, for bot: Bot) {
        defaults.set(on, forKey: Self.herdrKeepsReadyKey(bot.id)); objectWillChange.send()
        if on, launchWorkEnabled, selectedGroup == nil, selectedBot?.id == bot.id { warmHerdrAgent(for: bot) }
    }

    /// False once the bot's server has refused to start its agent program ahead of time: an older server refuses
    /// every program, a newer one only a program that must be given its first task as it starts. Kept until the app
    /// quits, so a server is asked once for each program.
    func herdrStartsAhead(for bot: Bot) -> Bool { !herdrNoWarmStarts.contains(herdrWarmKey(for: bot)) }
    private func herdrWarmKey(for bot: Bot) -> String { "\(herdrServer(for: bot).id)|\(herdrTemplate(for: bot) ?? "")" }

    /// The server's name for the agent program this bot starts, once its server was read (`refreshHerdrAgentReading`).
    func herdrProgramName(for bot: Bot) -> String? { herdrAgentReadings[bot.id]?.runtime?.programName }

    /// A bot with an open session may already have a different AI configured for its next launch.
    /// The short name of the model the bot's agent runs on ("Opus", "Neon", "Flash"), else the agent program's name.
    /// A bot whose agent was started without a model (`.unstated`) names the model it is set to start on: the
    /// server does not say which one the program picked, and that is the model its next direct turn uses. A bot
    /// the app has not read yet names the model of its own choice, the one the app starts it on.
    func sidebarProgram(for bot: Bot) -> String? {
        let program = sidebarProgramName(for: bot)
        guard bot.sampleModelLabel == nil else { return program }
        guard let reading = herdrAgentReadings[bot.id] else { return sidebarOwnModel(for: bot) ?? program }
        // A model recorded for another session than the live one is not what runs now.
        if let session = herdrPresence(for: bot)?.session, reading.session != session { return program }
        let model: String? = switch reading.running {
        case .model(let id, let label): HerdrProgramName.sidebarModel(id: id, label: label)
        case .none, .unstated: reading.model.flatMap { HerdrProgramName.sidebarModel(id: $0.id, label: $0.label) }
        case .unknown: nil
        }
        return model ?? program
    }

    /// The bot's own model choice, when the agent it shows (if any) runs on the bot's own template.
    private func sidebarOwnModel(for bot: Bot) -> String? {
        let id = herdrModel(for: bot)
        guard !id.isEmpty, !id.hasPrefix("@"), defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id))?.isEmpty == false else { return nil }
        if let presence = herdrPresence(for: bot), presence.session != nil, presence.template != herdrTemplate(for: bot) { return nil }
        return HerdrProgramName.sidebarModel(id: id, label: nil)
    }

    struct HerdrBotQuotaContext: Equatable, Sendable {
        let serverID: String
        let program: String?
        let harness: String?
        let template: String?
        let modelID: String?
        let modelLabel: String?
    }

    /// Resolves the active server, program/harness, template, and model identifiers used to match `bot`'s quota row.
    func herdrQuotaContext(for bot: Bot) -> HerdrBotQuotaContext {
        let server = herdrServer(for: bot)
        let reading = herdrAgentReadings[bot.id]
        let presence = herdrPresence(for: bot)
        let hasLiveSession = presence?.session != nil
        let readingMatchesLive = hasLiveSession && reading?.session == presence?.session
        let program = sidebarProgramName(for: bot)
        let harness = (readingMatchesLive ? nil : reading?.runtime?.runtime?.harness ?? reading?.runtime?.modelAgent)
            ?? (reading?.changesProgram == false ? reading?.runtime?.runtime?.harness ?? reading?.runtime?.modelAgent : nil)
        let template: String? = (hasLiveSession ? presence?.template : nil)
            ?? (herdrTemplate(for: bot) ?? reading?.runtime?.name)
        let hasOwnTemplate = defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id))?.isEmpty == false
        let ownModel = herdrModel(for: bot)
        let configuredModel = (!ownModel.isEmpty && !ownModel.hasPrefix("@") && hasOwnTemplate) ? ownModel : nil
        let modelID: String?
        let modelLabel: String?
        if hasLiveSession {
            if let reading, readingMatchesLive {
                switch reading.running {
                case .model(let id, let label):
                    modelID = id; modelLabel = label.isEmpty ? HerdrModelNames.label(id) : label
                case .none, .unstated:
                    if reading.changesProgram {
                        modelID = nil; modelLabel = nil
                    } else {
                        let id = reading.model?.id ?? (presence?.template == herdrTemplate(for: bot) ? configuredModel : nil)
                        modelID = id; modelLabel = reading.model?.label ?? id.flatMap(HerdrModelNames.label)
                    }
                case .unknown:
                    modelID = nil; modelLabel = nil
                }
            } else {
                let onOwnTemplate = presence?.template == herdrTemplate(for: bot)
                modelID = onOwnTemplate ? configuredModel : nil
                modelLabel = modelID.flatMap(HerdrModelNames.label)
            }
        } else {
            let id = reading?.model?.id ?? configuredModel
            modelID = id
            modelLabel = reading?.model?.label ?? id.flatMap(HerdrModelNames.label)
        }
        return HerdrBotQuotaContext(
            serverID: server.id,
            program: program,
            harness: harness,
            template: template,
            modelID: modelID,
            modelLabel: modelLabel
        )
    }

    /// The quota reading matching `bot` (its live session model/template when running, else its configured
    /// template/model). Nil on demos, archives, non-Herdr bots, or unmetered providers.
    func botQuota(for bot: Bot, in quotas: [AIQuota.Row]) -> AIQuota.Selected? {
        guard !quotas.isEmpty,
              bot.backend == .herdr,
              !bot.isDemo,
              !bot.isReadOnlyArchive else { return nil }
        let context = herdrQuotaContext(for: bot)
        guard let row = AIQuota.matching(
            in: quotas,
            serverID: context.serverID,
            program: context.program,
            harness: context.harness,
            template: context.template,
            modelID: context.modelID,
            modelLabel: context.modelLabel
        ) else { return nil }
        let label = sidebarProgram(for: bot) ?? row.quota.provider
        return AIQuota.Selected(label: label, row: row)
    }

    /// The quota reading matching the currently selected bot (its live session model/template when running,
    /// else its configured template/model). Nil on Needs Attention, groups, helpers, demos, or unmetered providers.
    func selectedBotQuota(in quotas: [AIQuota.Row]) -> AIQuota.Selected? {
        guard !coversChat,
              selectedGroup == nil,
              openHerdrHelper == nil,
              let bot = selectedBot else { return nil }
        return botQuota(for: bot, in: quotas)
    }

    private func sidebarProgramName(for bot: Bot) -> String? {
        if let model = bot.sampleModelLabel { return model.components(separatedBy: " · ")[0] }
        let reading = herdrAgentReadings[bot.id]
        if let presence = herdrPresence(for: bot) {
            guard let session = presence.session else {
                if let program = presence.program, presence.nextTemplate == herdrTemplate(for: bot) { return program }
                return reading?.runtime?.programName
            }
            if reading?.session == session, let launched = reading?.launchedProgramName { return launched }
            return presence.program
        }
        return reading?.launchedProgramName ?? reading?.runtime?.programName
    }

    /// What the switch means, in the words of the state it is in.
    nonisolated static func keepsReadyCaption(bot: String, program: String?, available: Bool) -> String {
        guard available else { return "This server cannot start \(bot) ahead of time, so it starts with your first message." }
        return "\(bot) starts when you open its chat, so the first reply comes sooner. Off: it starts with your first message."
    }

    // MARK: Starting ahead

    /// A chat that is only passed through on the way to another starts nothing.
    static let herdrWarmDelay: Duration = .milliseconds(800)

    /// The chat of `bot` is on screen: its agent is started ahead of time when it has none. The view's task calls
    /// this, so leaving the chat within `herdrWarmDelay` cancels it.
    func herdrChatShown(_ bot: Bot) async {
        try? await Task.sleep(for: Self.herdrWarmDelay)
        if Task.isCancelled { return }
        warmHerdrAgent(for: bot)
    }

    /// The app came back to the front with `bot`'s chat on screen: an agent the server closed meanwhile is started again.
    func herdrChatReturned(_ bot: Bot) {
        guard herdrReadiness[bot.id] == nil else { return }
        warmHerdrAgent(for: bot)
    }

    /// Starts `bot`'s agent ahead of time when it has none, in the background, with the name, server, agent program,
    /// model and projects its first message would start it with. Nothing happens for a bot that is answering (its
    /// turn starts the agent, or has one), whose start is already on its way, whose switch is off, or whose server
    /// does not start agents ahead of time. Returns the start that was begun, for callers that wait for it.
    /// `replacingUnused`: the bot's agent program or model was just changed, so an agent that was started ahead of
    /// time and has not been written to is ended first, and the new one starts as now chosen. An agent that has had
    /// a message is never ended here.
    @discardableResult func warmHerdrAgent(for bot: Bot, replacingUnused: Bool = false) -> Task<Void, Never>? {
        guard !isSleeping(bot), storeRestoreOffer == nil, bot.backend == .herdr, !bot.isReadOnlyArchive, !bot.isDemo, herdrWarming[bot.id] == nil,
              !runningTurns.values.contains(where: { $0.botID == bot.id }), herdrStartsAhead(for: bot),
              let backend = try? herdrBackend(for: bot) else { return nil }
        let starts = herdrKeepsReady(bot)
        guard starts || replacingUnused else { return nil }
        let id = bot.id, refused = herdrWarmKey(for: bot), server = herdrServer(for: bot)
        let task = Task { [weak self] in
            if replacingUnused, (try? await backend.client.endUnused(name: backend.agentName)) == true {
                self?.herdrReadiness[id] = nil
                self?.clearAutoSwitch(id)
            }
            let outcome = starts && self?.isSleeping(bot) == false ? try? await backend.client.warm(name: backend.agentName, template: backend.template, model: backend.model, projects: backend.projects, workspaceID: backend.botID) : nil
            guard let self else { return }
            self.herdrWarming[id] = nil
            guard self.bots.contains(bot), self.herdrServer(for: bot) == server else { return }
            switch outcome {
            case .started(let agent, let program)?:
                // A new agent has the bot's projects and Auto mode as they are now.
                self.clearAutoSwitch(id)
                if backend.projectsChanged { backend.onProjectsSynced?() }
                self.herdrReadiness[id] = HerdrAgentReadiness(agent, program: program)
                self.herdrAgentPresence[id] = HerdrAgentPresence(server: server, agent: agent, program: program)
                // What the running agent was started on, for Details; a message that waits for this start does not wait for that.
                if let bot = self.bots.first(where: { $0.id == id }) { Task { await self.refreshHerdrAgentReading(for: bot) } }
            case .running(let agent, let program)?:
                self.herdrReadiness[id] = HerdrAgentReadiness(agent, program: program)
                self.herdrAgentPresence[id] = HerdrAgentPresence(server: server, agent: agent, program: program)
            case .unavailable?: self.herdrNoWarmStarts.insert(refused)
            // The server could not be read, or refused this start: the first message starts the agent as before.
            case nil: break
            }
        }
        herdrWarming[id] = task
        return task
    }

    /// The bot's agent program, model or projects were changed: an agent that was started ahead of time and has not
    /// been written to is replaced by one that starts as now chosen, also when its start is still on its way.
    func herdrChoiceChanged(for bot: Bot) async {
        await herdrWarming[bot.id]?.value
        await warmHerdrAgent(for: bot, replacingUnused: true)?.value
    }

    /// What a workspace read says about the watched bots. Each server's poll prunes its own bots' readings.
    func noteHerdrReadiness(_ read: [UUID: HerdrAgentReadiness?], watched: [Bot], on server: HerdrServer? = nil) {
        var keeping = Set(watched.map(\.id)).union(herdrWarming.keys).union(runningTurns.values.compactMap(\.botID))
        if let server {
            for bot in bots where bot.backend == .herdr && herdrServer(for: bot).id != server.id { keeping.insert(bot.id) }
        }
        var now = herdrReadiness.filter { keeping.contains($0.key) }
        for (id, readiness) in read { now[id] = readiness }
        if now != herdrReadiness { herdrReadiness = now }
        else { for bot in watched where herdrWaits(bot).waits { herdrPromptCheck(bot) } }

    }
}
