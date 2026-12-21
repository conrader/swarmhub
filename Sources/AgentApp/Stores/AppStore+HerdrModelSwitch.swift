import Foundation

extension Bot {
    func canSwitch(to template: HerdrClient.Template) -> Bool {
        template.error == nil && (!documentReadOnly || template.supportsDocumentReview == true)
            && (requiresToolReview != true || template.supportsToolReview == true)
            && (reviewedRole.map { $0.template == template.name && $0.program == template.toolReviewProgram
                && $0.commandSha256 == template.toolReviewCommandSha256 } ?? true)
            && (sessionCapCents == nil || template.supportsSessionCap == true)
    }
}

extension AppStore {
    func modelSwitchPending(_ bot: Bot) -> Bool { defaults.bool(forKey: "herdr.changeOnSend.\(bot.id)") }

    func markModelSwitch(_ bot: Bot) {
        setHerdrMoveSkipsCarry(false, for: bot)
        defaults.set(true, forKey: "herdr.changeOnSend.\(bot.id)")
    }

    func clearModelSwitch(_ botID: UUID) { defaults.removeObject(forKey: "herdr.changeOnSend.\(botID)") }

    func autoSwitchPending(_ bot: Bot) -> Bool { defaults.bool(forKey: "herdr.autoChangeOnSend.\(bot.id)") }

    func markAutoSwitch(_ bot: Bot) { defaults.set(true, forKey: "herdr.autoChangeOnSend.\(bot.id)") }

    func clearAutoSwitch(_ botID: UUID) { defaults.removeObject(forKey: "herdr.autoChangeOnSend.\(botID)") }

    func herdrExistingAgentNames(for bot: Bot) -> [String] {
        // Older workspace launches have no stored bot ID. Include their direct and group names.
        let direct = bot.herdrAgentName
        let groups = groups.filter { $0.memberIDs.contains(bot.id) }.compactMap { group in
            let session = group.session(for: bot.id) ?? sessionNamespace + GroupRouting.sessionID(group: group.id, bot: bot.id)
            return HerdrBackend.groupRuntimeName(sessionID: session, botID: bot.id)
        }
        return [direct] + groups
    }

    /// Saves this bot's Auto mode setting, replaces any unused warm-started agent immediately, and marks an active
    /// conversation session so the next direct message restarts it with Auto mode and carries the chat over.
    @discardableResult func applyProjectAutoMode(_ enabled: Bool, for bot: Bot, on server: HerdrServer, existingAgents: [String]? = nil) async throws -> HerdrClient.BotAgentSettings {
        let names = existingAgents ?? herdrExistingAgentNames(for: bot)
        let client = try herdrClient(for: server)
        let saved = try await client.setProjectAutoMode(enabled, for: bot.id, existingAgents: names)
        await approvalSettingsChanged(bot, client: client, names: names)
        return saved
    }

    func approvalSettingsChanged(_ bot: Bot, client: HerdrClient, names: [String]) async {
        markAutoSwitch(bot)
        if launchWorkEnabled {
            await herdrChoiceChanged(for: bot)
            for groupName in names.dropFirst() {
                _ = try? await client.endUnused(name: groupName)
            }
            await refreshHerdrAgentReading(for: bot)
        }
    }

    func readyForModelSwitch(_ bot: Bot, agent: HerdrClient.Agent, workspace: HerdrClient.Workspace,
                             client: HerdrClient) async throws -> Bool {
        guard agent.isIdleForRollover else { return false }
        let children = workspace.agents.filter { $0.isLive && $0.parent == agent.ref }
        let cachedUnanswered = herdrHasUnansweredHelpers(bot, parent: agent.ref)
        // Legacy bridges end the session unconditionally, so wait until all child terminals close.
        guard workspace.endIfIdle == true else { return children.isEmpty && !cachedUnanswered }
        guard children.allSatisfy({ ["idle", "done"].contains($0.status?.state ?? "") }) else { return false }
        guard cachedUnanswered || !children.isEmpty || workspace.helperSessionParents?.contains(agent.ref) == true else { return true }
        let list: HerdrClient.Helpers
        do { list = try await client.helpers(of: agent.ref, core: workspace.core) }
        catch HerdrClient.Failure.http(404, _) { return false }
        guard list.parent == agent.ref, list.core == workspace.core, !list.nativeThreads.contains(where: \.isWorking),
              !list.helpers.contains(where: { $0.isLive && $0.answered != true }) else { return false }
        return children.allSatisfy { child in
            list.helpers.contains { $0.address == child.address && $0.createdMs == child.createdMs && $0.answered == true }
        }
    }

    /// The model-change detector: the bot's running agent is ended and a new one started on the bot's choice (its chat
    /// carried over) when a switch is pending or the agent runs another template. Never for an agent that a quota
    /// fallback started (`AppStore+HerdrQuotaFallback.swift`).
    nonisolated static func herdrReplacesAgent(onFallback: Bool, autoPending: Bool, staleAuto: Bool, target: String,
                                               running: String?, modelPending: Bool) -> Bool {
        guard !onFallback else { return false }
        return autoPending || staleAuto || (target != running && (running != nil || modelPending))
    }

    /// The running agent changed under a model switch (relaunched, or its workspace restarted) after the message read it.
    private struct HerdrAgentChangedDuringSwitch: Error {}

    static let herdrAgentChangedMessage = "The running agent changed while checking its model. Please retry the message."

    /// Called inside the direct turn, after an outstanding warm start and before either history or user input.
    /// Reconcile the live session as well as newly changed choices: older app versions only saved the preference.
    /// An agent that really changed meanwhile is read again and the switch tried once more on the new agent; only a
    /// second change says so on the message.
    func prepareDirectModel(bot: Bot, server: HerdrServer, template: String?, model: String, in current: HerdrClient.Workspace,
                            status: @Sendable (HerdrTurnStatus) -> Void = { _ in }) async throws -> [HerdrHandoffSource] {
        do {
            return try await prepareDirectModelOnce(bot: bot, server: server, template: template, model: model, in: current, status: status)
        } catch is HerdrAgentChangedDuringSwitch {
            let fresh = try await herdrClient(for: server).workspace()
            do {
                return try await prepareDirectModelOnce(bot: bot, server: server, template: template, model: model, in: fresh, status: status)
            } catch is HerdrAgentChangedDuringSwitch {
                throw BackendError.unavailable(Self.herdrAgentChangedMessage)
            }
        }
    }

    private func prepareDirectModelOnce(bot: Bot, server: HerdrServer, template: String?, model: String, in current: HerdrClient.Workspace,
                                        status: @Sendable (HerdrTurnStatus) -> Void) async throws -> [HerdrHandoffSource] {
        func checkChoice() throws {
            try Task.checkCancellation()
            guard server == herdrServer(for: bot), template == herdrTemplate(for: bot), model == herdrModel(for: bot) else {
                throw BackendError.unavailable("The model choice changed while preparing this message. Send it again to use the new choice.")
            }
        }
        try checkChoice()
        if bot.documentReadOnly && HerdrAgentReading.template(own: template, shared: nil, in: current.templates).template?.supportsDocumentReview != true {
            throw HerdrMoveError.documentReviewUnavailable
        }
        let skipsCarry = herdrMoveSkipsCarry(bot)
        let modelPending = modelSwitchPending(bot)
        let autoPending = autoSwitchPending(bot)
        let pending = modelPending || autoPending
        let client = try herdrClient(for: server)
        if bot.promotedHelper?.awaitsReply == true {
            await collectPromotedReply(for: bot, on: server, workspace: current, client: client, preparingDirectTurn: true)
            try checkChoice()
        }
        let name = bot.herdrAgentName
        do {
            if let agent = client.liveAgent(named: name, in: current) {
                let staleAuto = agent.autoRestartPending == true && current.program(of: agent) == "Codex"
                if !pending && !staleAuto && template == nil && model.isEmpty {
                    try checkChoice()
                    return [grokHandoffSource(for: bot), herdrCarrySource(for: bot)].compactMap { $0 }
                }
                guard let target = HerdrAgentReading.template(own: template, shared: nil, in: current.templates.filter { $0.error == nil }).template else {
                    throw HerdrRetiredProgram.missing(template, else: HerdrClient.Failure.noTemplate)
                }
                // An agent the server started for a quota fallback runs on the fallback's program and model on
                // purpose: it is neither replaced nor carried over from, and the server takes the bot back itself. A
                // switch the person made meanwhile stays pending and applies once the bot is back.
                let onFallback = herdrQuotaFallback(for: bot) != nil
                var replace = Self.herdrReplacesAgent(onFallback: onFallback, autoPending: autoPending, staleAuto: staleAuto,
                                                      target: target.name, running: agent.template, modelPending: modelPending)
                if onFallback { return [grokHandoffSource(for: bot), herdrCarrySource(for: bot)].compactMap { $0 } }
                var liveModel: HerdrClient.Template.Model?
                // The reading kept for this very session already shows it on the chosen model and nothing is pending:
                // no fresh read (workspace, profiles and the server's model list, which runs `codex-models` for Codex).
                if !replace, target.takesModel, !modelPending, !model.isEmpty, let kept = herdrAgentReadings[bot.id],
                   kept.session == agent.ref, kept.core == current.core, kept.catalogServer == server, kept.model?.id == model,
                   case .model(let active, _) = kept.running, active == model {
                    liveModel = kept.model
                } else if !replace, target.takesModel, modelPending || !model.isEmpty {
                    if let reading = await refreshHerdrAgentReading(for: bot, requireFresh: true), reading.session == agent.ref, reading.core == current.core {
                        liveModel = reading.model
                        if case .model(let active, _) = reading.running { replace = reading.model.map { $0.id != active } ?? modelPending }
                        else { replace = modelPending || (reading.running == .unstated && reading.model != nil) }
                    } else {
                        // No reading of this session (the server could not be read, or the agent was relaunched meanwhile):
                        // the message still goes. A pending switch goes through the checked replacement below, which
                        // reads the workspace again; otherwise the running agent takes it.
                        try checkChoice()
                        replace = modelPending
                    }
                }
                // The poll may not have seen a fallback that began since: settle it before ending anything.
                if replace, await herdrQuotaFallbackBegan(bot, client: client) {
                    try checkChoice()
                    return [grokHandoffSource(for: bot), herdrCarrySource(for: bot)].compactMap { $0 }
                }
                if replace {
                    // Use the exact launch, never an agent found again by name after an asynchronous read.
                    let live = try await client.workspaceForDelivery(name: name, status: status)
                    try checkChoice()
                    guard live.core == current.core else { throw HerdrAgentChangedDuringSwitch() }
                    let active = client.liveAgent(named: name, in: live)
                    if let active {
                        guard active.ref == agent.ref else { throw HerdrAgentChangedDuringSwitch() }
                        func deferred(_ reason: String) -> any Error {
                            if HerdrClient.queueWhenBusy, let core = live.core {
                                return HerdrClient.BusySession(core: core, ref: active.ref, waitingForModelSwitch: true)
                            }
                            return HerdrClient.Failure.notDelivered(reason)
                        }
                        guard active.isIdleForRollover else {
                            throw deferred("The existing session is busy. The saved choice will apply at a safe launch.")
                        }
                        guard try await client.approvals(for: name).isEmpty else {
                            throw deferred("Review the existing session’s approval before switching.")
                        }
                        guard try await readyForModelSwitch(bot, agent: active, workspace: live, client: client) else {
                            // Human-first: the live session itself is idle with no pending approval,
                            // and only background helpers prevent safe session retirement. Defer the
                            // model switch (keeping modelSwitchPending and carry-over armed) so the
                            // person's message dispatches immediately on the live session.
                            try checkChoice()
                            return [grokHandoffSource(for: bot), herdrCarrySource(for: bot)].compactMap { $0 }
                        }
                    }
                    try checkChoice()
                    // Auto mode is set in the process environment at launch, so OpenCode cannot apply it in place.
                    if !autoPending, active != nil, target.name == agent.template, target.modelAgent == "OpenCode", let core = current.core, let liveModel {
                        _ = try await client.selectModel(liveModel.id, for: agent.ref, core: core)
                        try checkChoice()
                        rememberModel(.init(server: server.id, core: core, address: agent.address, created: agent.createdMs,
                                            id: liveModel.id, label: HerdrAgentReading.name(liveModel)), for: bot)
                        clearModelSwitch(bot.id)
                        setHerdrMoveSkipsCarry(false, for: bot)
                        return [grokHandoffSource(for: bot), herdrCarrySource(for: bot)].compactMap { $0 }
                    }
                    // Save the handoff before ending the old launch, so an interrupted start can resume it.
                    let old = current.core.map { HerdrAgentLaunch(server: server.id, core: $0, address: agent.address, createdMs: agent.createdMs) }
                    if !skipsCarry {
                        let summaryEnd = herdrCarryOver(for: bot)?.summaryEndsAt
                        setHerdrCarryOver(HerdrCarryOver(old: old, at: now(), summaryEndsAt: summaryEnd), for: bot)
                    }
                    try checkChoice()
                    if active != nil {
                        guard let core = current.core else { throw HerdrClient.Failure.noTemplate }
                        do { try await client.endIfIdle(agent, core: core, workspace: live) }
                        catch {
                            let latest = try await client.workspace()
                            let remaining = client.liveAgent(named: name, in: latest)
                            if HerdrClient.queueWhenBusy, latest.core == core, remaining?.ref == agent.ref,
                               case HerdrClient.Failure.http(409, let detail) = error,
                               ["The existing session is busy or waiting for a decision.", "The existing session has a pending delivery."].contains(detail) {
                                throw HerdrClient.BusySession(core: core, ref: agent.ref, waitingForModelSwitch: true)
                            }
                            guard latest.core == current.core, remaining == nil else { throw error }
                        }
                    }
                    try checkChoice()
                    herdrReadiness[bot.id] = nil
                }
            } else if pending, !skipsCarry, herdrCarryOver(for: bot) == nil, !bot.messages.isEmpty {
                setHerdrCarryOver(HerdrCarryOver(old: nil, at: now()), for: bot)
            }
            try checkChoice()
            clearModelSwitch(bot.id)
            clearAutoSwitch(bot.id)
            setHerdrMoveSkipsCarry(false, for: bot)
        }
        return [grokHandoffSource(for: bot), herdrCarrySource(for: bot)].compactMap { $0 }
    }
}
