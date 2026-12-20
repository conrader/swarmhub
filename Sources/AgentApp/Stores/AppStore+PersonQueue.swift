import Foundation

extension AppStore {
    /// An explicit Queue action may hand its existing local claim to the workspace while the prior answer is active.
    /// The local claim remains responsible for older bridges and for submissions still awaiting a receipt.
    func submitDirectFollowUps(in bot: Bot) {
        guard !usesWorkspaceQueue(bot), storeRestoreOffer == nil, !turns.saveFailing, !herdrMovingWork.contains(bot.id),
              !modelSwitchPending(bot), !autoSwitchPending(bot),
              let active = turn(in: bot), !active.stopping, active.goalAttempt == nil,
              let receipt = active.assistant?.deliveryReceipt, receipt.taskID != nil,
              receipt.server == herdrServer(for: bot).id, let backend = active.backend as? HerdrBackend,
              let next = turns.nextMessages.first(where: { $0.conversation === bot }),
              next.kind == .turn, !next.restored, next.bubble.metadata[TurnWaitCopy.explicitQueue] == "1",
              !next.bubble.isDraftSend, next.bubble.metadata[ChoiceReply.cardKey] == nil, next.bubble.metadata[GoalKey.attempt] == nil,
              case .message(let predecessor) = next.predecessor,
              let previous = bot.messages.first(where: { $0.id == predecessor }),
              (active.assistant?.metadata[TurnKey.forUser] == predecessor.uuidString
               || (HerdrMessageDelivery(previous).map { $0 == .queued || $0 == .sent } == true
                   && previous.metadata[Self.herdrTaskIDKey]?.hasPrefix(receipt.server + ":") == true)),
              turns.submittingDirectFollowUps.insert(next.bubble.id).inserted else { return }
        Task { [weak self] in
            guard let self else { return }
            let user = next.bubble
            var settled = false
            defer {
                turns.submittingDirectFollowUps.remove(user.id)
                if settled { submitDirectFollowUps(in: bot) }
                sendQueuedNextMessage()
            }
            guard let workspace = try? await HerdrClient.withDeliveryTransport(operation: {
                try await backend.client.workspace()
            }), workspace.supportsPersonQueue,
                  workspace.core == receipt.core, let agent = backend.client.liveAgent(named: bot.herdrAgentName, in: workspace),
                  agent.address == receipt.address, agent.createdMs == receipt.createdMs,
                  agent.status?.state == "working",
                  isCurrent(active.token), !active.stopping, storeRestoreOffer == nil, !turns.saveFailing,
                  !modelSwitchPending(bot), !autoSwitchPending(bot),
                  herdrServer(for: bot).id == receipt.server,
                  turns.nextMessages.first(where: { $0.conversation === bot })?.id == next.id,
                  let index = bot.messages.firstIndex(where: { $0 === user }) else { return }
            let assistant = ChatMessage(role: .assistant, content: "", createdAt: now(),
                                        metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
            var submitted = false
            let delivery: HerdrMessageDelivery
            do {
                try validateArtifactAccess(user, botID: bot.id)
                try backend.client.checkLaunchRestrictions(of: agent)
                let files = try user.attachments.map(attachmentEncoder.taskFile(for:))
                if !files.isEmpty, workspace.attachments != true { return }
                let modelText = user.modelText
                let text = HerdrClient.plain(modelText.isEmpty && !files.isEmpty ? "Read the attached files." : modelText, bytes: Int.max)
                try HerdrClient.validateMessage(text, limit: files.isEmpty ? HerdrClient.messageBytes : 12 * 1024)
                try HerdrClient.TaskFile.validate(files)
                guard recordNextMessage(next, .submitting) else { return }
                submitted = true
                let harness = workspace.templates.first { $0.name == agent.template }?.runtime?.harness
                let reference = workspace.codexTurnSteer == true && harness?.lowercased() == "codex"
                    && text.utf8.count + HerdrClient.codexReferenceBytes <= (files.isEmpty ? HerdrClient.messageBytes : 12 * 1024)
                    ? (workspace.supportsMessageIdempotency ? user.id.uuidString : UUID().uuidString) : nil
                let clientMessageID = workspace.supportsMessageIdempotency ? user.id.uuidString : nil
                let result = try await HerdrClient.withDeliveryTransport {
                    try await backend.client.sendPreparedMessage(text, files: files, to: agent, core: receipt.core,
                                                                 turnReference: reference, queueIfBusy: true,
                                                                 clientMessageID: clientMessageID)
                }
                guard let taskID = result.taskId else { throw HerdrClient.Failure.personQueueUnconfirmed }
                let queuedTurn = HerdrClient.Turn(core: receipt.core, address: receipt.address, createdMs: receipt.createdMs,
                                                after: receipt.after, launched: false, codexReference: reference, personQueued: true, taskID: taskID)
                assistant.deliveryReceipt = HerdrDeliveryReceipt(server: receipt.server, turn: queuedTurn, text: text)
                user.confirmWorkspaceTask(taskID, server: receipt.server)
                delivery = result.queued == true ? .queued : .sent
            } catch {
                let ambiguous = submitted && TurnOutcome.classify(error: error).ambiguous
                delivery = ambiguous ? .unconfirmed : .failed
                if let uncertain = error as? HerdrClient.IdempotentDeliveryUnconfirmed {
                    assistant.metadata[TurnKey.deliveryRetryTarget] = uncertain.target.metadata
                    user.metadata[TurnKey.deliveryRetryTarget] = "1"
                }
                assistant.turnState = .notSent
                assistant.metadata[TurnKey.ambiguous] = ambiguous ? "1" : nil
                assistant.metadata[TurnKey.why] = "error"
                let metadata = assistant.metadata[TurnKey.deliveryRetryTarget] == nil ? [:] : [TurnKey.deliveryWarningFor: user.id.uuidString]
                addWarning(error.localizedDescription, in: bot, after: user, metadata: metadata)
                recordError(reason: .send, bot: bot, detail: error.localizedDescription)
            }
            guard bots.contains(where: { $0 === bot }), bot.messages.contains(where: { $0 === user }) else { return }
            settled = true
            endWait(user, in: bot)
            bot.messages.insert(assistant, at: (bot.messages.firstIndex(where: { $0 === user }) ?? index) + 1)
            updateHerdrDelivery(delivery, for: assistant, in: bot)
            turns.nextMessages.removeAll { $0.id == next.id }
            objectWillChange.send()
            if await saveNowAsync() == nil { recordNextMessage(next, .removed) }
            if assistant.deliveryReceipt != nil { recoverAcceptedReply(in: bot, row: assistant) }
        }
    }
}

extension AppStore {
    func herdrDelivery(for assistant: ChatMessage, in conversation: any Conversation) -> HerdrMessageDelivery? {
        trigger(of: assistant, in: conversation).flatMap(HerdrMessageDelivery.init)
    }

    func updateHerdrDelivery(_ delivery: HerdrMessageDelivery, for assistant: ChatMessage, in conversation: any Conversation) {
        guard let user = trigger(of: assistant, in: conversation) else { return }
        if let bot = conversation as? Bot {
            if delivery == .unconfirmed || delivery == .unknown {
                turns.herdrDeliveryNotices[bot.id] = user.id
            } else if turns.herdrDeliveryNotices[bot.id] == user.id {
                turns.herdrDeliveryNotices[bot.id] = nil
            }
        }
        user.metadata[HerdrMessageDelivery.key] = delivery.rawValue
    }

    @discardableResult func updateHerdrRuntimeWarning(_ status: HerdrTurnStatus, for assistant: ChatMessage) -> Bool {
        let key = HerdrMessageDelivery.runtimeWarningKey
        let warning: String?
        switch status {
        case .runtimeReconnecting:
            warning = [status.line, status.note].compactMap { $0 }.joined(separator: " ")
        case .runtimeRecovered: warning = nil
        case .working(let program) where program?.lowercased() != "codex": warning = nil
        case .runtimeFailed: warning = status.line
        case .failing(let program, let detail):
            if program?.lowercased() == "codex", assistant.metadata[key] != nil { return false }
            warning = HerdrMessageDelivery.runtimeWarning(program: program, detail: detail)
        default: return false
        }
        guard assistant.metadata[key] != warning else { return false }
        assistant.metadata[key] = warning
        return true
    }

    func isWorkspaceQueued(in conversation: any Conversation) -> Bool {
        guard let assistant = turn(in: conversation)?.assistant else { return false }
        return herdrDelivery(for: assistant, in: conversation) == .queued
    }

    func canDismissHerdrDeliveryNotice(for bot: Bot) -> Bool {
        guard turn(in: bot) == nil,
              let user = bot.messages.last(where: { $0.role == .user }),
              turns.herdrDeliveryNotices[bot.id] == user.id else { return false }
        let lastReply = bot.messages.last(where: { $0.role == .assistant })
        return lastReply?.metadata[TurnKey.forUser] == user.id.uuidString
    }

    func dismissHerdrDeliveryNotice(for bot: Bot) {
        guard turns.herdrDeliveryNotices.removeValue(forKey: bot.id) != nil else { return }
        bot.objectWillChange.send()
        objectWillChange.send()
    }

    func herdrComposerNotice(for bot: Bot) -> String? {
        guard bot.backend == .herdr else { return nil }
        let current = turn(in: bot)?.assistant
        let status = current?.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:))
        let workspaceReconnect = status == .reconnecting || current?.metadata[TurnKey.reconnecting] == "1"
        let reply = current ?? bot.messages.last(where: { $0.role == .assistant })
        let runtimeWarning = reply?.turnState == .finished ? nil : reply?.metadata[HerdrMessageDelivery.runtimeWarningKey]
        let delivery = bot.messages.last(where: { $0.role == .user })
        let state = delivery.flatMap(HerdrMessageDelivery.init)
        let uncertain = state == .unconfirmed || state == .unknown
        let showUnconfirmed = canDismissHerdrDeliveryNotice(for: bot)
        let offline = reply?.turnState != .finished && reply?.metadata[HerdrMessageDelivery.workspaceWarningKey] == "1"
            && (!uncertain || showUnconfirmed)
        let deliveryNotice: String? = switch state {
        case .failed:
            state?.line
        case .unconfirmed, .unknown:
            showUnconfirmed ? state?.line : nil
        case .acknowledged, .delivered, .queued, .sent, nil:
            nil
        }
        let latest = deliveryNotice ?? delivery.flatMap(SteerCopy.failureNotice)
        let connection: String? = if workspaceReconnect {
            "Reconnecting to the workspace. Provider connection status is unknown."
        } else if offline {
            "Workspace connection was interrupted. Provider connection status is unknown."
        } else { nil }
        let text = [connection, runtimeWarning, latest].compactMap { $0 }.joined(separator: " ")
        return text.isEmpty ? nil : text
    }
}
