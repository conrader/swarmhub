import Foundation

extension ChatMessage {
    @MainActor var workspaceStatusLine: String? {
        guard !workspaceRetired else { return nil }
        if HerdrMessageDelivery(self) == .queued, metadata[AppStore.Submission.server] != nil,
           workspaceStatus == nil || workspaceStatus?.state == "received",
           let detail = metadata[AppStore.Submission.reason], !detail.isEmpty {
            return [workspaceLine, detail].compactMap { $0 }.joined(separator: " ")
        }
        return workspaceLine
    }

    @MainActor
    func confirmWorkspaceTask(_ task: Int, server: String) {
        workspaceConfirmedAt = .now
        metadata[AppStore.herdrTaskIDKey] = AppStore.herdrTaskIDValue(serverID: server, taskID: task)
    }

    /// Revision is an opaque identity, not a counter. Order overlapping reads by
    /// request start so an older roster cannot roll back a newer per-task read.
    @MainActor
    func projectWorkspaceStatus(_ status: HerdrClient.TaskStatus?, task: Int, bot: UUID,
                                server: String, started: ContinuousClock.Instant, awaitingTask: Bool = false) {
        let key = metadata[AppStore.herdrTaskIDKey]
        guard role == .user, !workspaceRetired, workspaceRead.map({ $0 <= started }) ?? true,
              (awaitingTask && key == nil) || key == AppStore.herdrTaskIDValue(serverID: server, taskID: task) else { return }
        guard let status else {
            // A read already in flight at confirmation can predate admission.
            guard workspaceConfirmedAt.map({ $0 <= started }) ?? true else { return }
            workspaceRead = started
            if workspaceStatus != nil { retireWorkspaceStatus() }
            else if workspaceLine != nil { workspaceLine = nil }
            return
        }
        guard UUID(uuidString: status.bot) == bot, UUID(uuidString: status.clientId) == id,
              status.taskId == task, !status.final, !status.revision.isEmpty,
              workspaceStatus.map({ $0.revision == status.revision && $0.taskId == task }) ?? true,
              !status.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if status.state == "steer_accepted", metadata[OutgoingMessageReceipt.readKey] == "1" {
            workspaceRead = started
            retireWorkspaceStatus()
            return
        }
        workspaceRead = started
        // The first positive roster can confirm admission before the POST returns.
        if workspaceConfirmedAt == nil { workspaceConfirmedAt = .now }
        workspaceStatus = status
        if status.state == "working" {
            markReceiptRead()
        } else if status.state == "steer_accepted" {
            markReceiptDelivered()
        }
        if workspaceLine != status.text { workspaceLine = status.text }
    }
}

extension AppStore {
    func armWorkspaceReceipt(_ user: ChatMessage, bot: Bot, delay: Duration = .seconds(4)) {
        guard !user.workspaceTimerArmed else { return }
        user.workspaceTimerArmed = true
        Task { [weak self, weak user, weak bot] in
            defer { user?.workspaceTimerArmed = false }
            do { try await Task.sleep(for: delay) } catch { return }
            guard let self, let user, let bot, !user.workspaceRetired, user.workspaceLine == nil,
                  user.metadata[Self.herdrTaskIDKey] == nil, user.metadata[Submission.problem] == nil,
                  bot.messages.contains(where: { $0 === user }), matchesSubmission(user, server: herdrServer(for: bot)),
                  turns.nextMessages.contains(where: { $0.bubble === user }) || turns.inFlightSteers.contains(user.id)
            else { return }
            user.workspaceLine = "Workspace receipt unconfirmed. Still checking…"
        }
    }

    func projectWorkspaceStatuses(_ statuses: [HerdrClient.TaskStatus], on server: HerdrServer,
                                  started: ContinuousClock.Instant) {
        let byTask = Dictionary(grouping: statuses, by: \.taskId)
        let byClient = Dictionary(grouping: statuses, by: { UUID(uuidString: $0.clientId) })
        for bot in herdrBots(on: server) where !bot.isReadOnlyArchive {
            for user in bot.messages where user.role == .user && !user.workspaceRetired {
                // A roster may beat the POST response. Only bind an attempted
                // upload or steer on this endpoint to one exact client key.
                if user.metadata[Self.herdrTaskIDKey] == nil,
                   user.metadata[Submission.attempted] != nil || turns.inFlightSteers.contains(user.id),
                   matchesSubmission(user, server: server),
                   let matches = byClient[user.id]?.filter({ UUID(uuidString: $0.bot) == bot.id }),
                   matches.count == 1, let status = matches.first, !status.final, !status.revision.isEmpty {
                    user.projectWorkspaceStatus(status, task: status.taskId, bot: bot.id, server: server.id,
                                                started: started, awaitingTask: true)
                    propagateReceiptToBurstPeers(of: user, in: bot)
                    continue
                }
                guard let key = user.metadata[Self.herdrTaskIDKey], key.hasPrefix(server.id + ":"),
                      let task = Int(key.dropFirst(server.id.count + 1)),
                      user.metadata[Submission.server] == nil || matchesSubmission(user, server: server),
                      byTask[task] != nil || user.workspaceStatus != nil else { continue }
                user.projectWorkspaceStatus(byTask[task]?.first, task: task, bot: bot.id, server: server.id, started: started)
                propagateReceiptToBurstPeers(of: user, in: bot)
            }
        }
    }

    /// One explicit steer, pinned to the displayed session. Never replay a
    /// possibly delivered write as a new queue entry after a transport failure.
    func sendWorkspaceSteer(_ user: ChatMessage, bot: Bot, session: WorkspaceSteerTarget) -> Bool {
        let server = herdrServer(for: bot)
        guard let core = botQueueCores[server], !core.isEmpty, !herdrWaits(bot).waits,
              !herdrMovingWork.contains(bot.id), let client = try? herdrBackend(for: bot).client else { return false }
        let files: [HerdrClient.TaskFile]
        do {
            try validateArtifactAccess(user, botID: bot.id)
            files = try user.attachments.map(attachmentEncoder.taskFile(for:))
            try HerdrClient.TaskFile.validate(files)
        } catch { presentError(error.localizedDescription, reason: .send, bot: bot); return false }
        captureAttachments(user, readers: [bot.id])
        pinSubmission(user, bot: bot)
        user.metadata[SteerKey.steer] = "sent"
        stampOutgoingBubbleGroupIfUnread(user, in: bot)
        let activeTurn = turn(in: bot)
        let activeOrigin = steerOrigin(activeTurn)
        let placeholder: ChatMessage? = activeOrigin == nil
            ? session.task.flatMap { task in
                bot.messages.last {
                    $0.role == .assistant && $0.turnState == .incomplete
                        && $0.deliveryReceipt?.server == server.id
                        && $0.deliveryReceipt?.taskID == task
                }
            }
            : nil
        let turnOrigin = activeOrigin?.uuidString
            ?? placeholder.map { $0.metadata[TurnReplyText.origin] ?? $0.id.uuidString }
        if let turnOrigin {
            user.metadata[TurnReplyText.origin] = turnOrigin
        }
        if let activeOrigin {
            turns.steers[activeOrigin, default: PendingSteer(conversation: bot)].bubbles.append(user)
        }
        if let task = session.task {
            user.metadata[SteerKey.targetTask] = Self.herdrTaskIDValue(serverID: server.id, taskID: task)
        }
        let insertionAnchor = activeTurn?.assistant ?? placeholder
        if let insertionAnchor {
            insertInActiveTurn(user, in: bot, after: insertionAnchor)
        } else {
            bot.messages.append(user)
        }
        if let preceding = Self.immediatelyPrecedingReply(before: user, in: bot.messages),
           !preceding.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || preceding.turnState == .finished {
            user.metadata[SteerKey.afterVisibleReply] = preceding.id.uuidString
        }
        guard saveNow() == nil else {
            if let activeOrigin {
                turns.steers[activeOrigin]?.bubbles.removeAll { $0 === user }
                if turns.steers[activeOrigin]?.bubbles.isEmpty == true { turns.steers[activeOrigin] = nil }
            }
            user.metadata[SteerKey.steer] = nil
            user.metadata[TurnReplyText.origin] = nil
            user.metadata[SteerKey.targetTask] = nil
            user.metadata[SteerKey.afterVisibleReply] = nil
            bot.messages.removeAll { $0 === user }
            return false
        }
        turns.inFlightSteers.insert(user.id)
        armWorkspaceReceipt(user, bot: bot)
        Task {
            defer { turns.inFlightSteers.remove(user.id) }
            do {
                let workspace = try await client.workspace()
                guard workspace.core == core, workspace.currentTurnSteer == true, workspace.taskStatuses != nil,
                      let agent = client.liveAgent(named: bot.herdrAgentName, in: workspace),
                      agent.ref == session.session,
                      agent.opencodeApi != true,
                      (session.task.map { agent.activeHumanTask == $0 }
                          ?? (agent.activeHumanTask == nil
                              && (agent.status?.state == "working" || agent.status?.state == "running"))),
                      files.isEmpty || workspace.attachments == true, !herdrWaits(bot).waits,
                      herdrServer(for: bot) == server, bots.contains(where: { $0 === bot }),
                      bot.messages.contains(where: { $0 === user }), !user.workspaceRetired
                else { throw BackendError.unavailable("The current turn is unavailable.") }
                try client.checkLaunchRestrictions(of: agent)
                guard let task = try await client.steerCurrentTurn(of: agent, core: core, text: user.modelText,
                                                                   files: files, clientID: user.id)
                else { throw HerdrClient.Failure.unconfirmedDelivery }
                user.confirmWorkspaceTask(task, server: server.id)
                user.metadata[SteerKey.steer] = "server"
                if user.workspaceStatus == nil { user.workspaceLine = nil }
                if let preceding = Self.immediatelyPrecedingReply(before: user, in: bot.messages),
                   let journal = HerdrJournalReceipt(preceding), journal.serverID == server.id {
                    let replyToTaskIDs = session.task.map { [$0] } ?? []
                    if Self.repositionReplyAfterCoveredSteers(
                        preceding,
                        replyID: journal.id,
                        serverID: server.id,
                        replyToTaskIDs: replyToTaskIDs,
                        in: &bot.messages
                    ) {
                        bot.objectWillChange.send()
                        objectWillChange.send()
                    }
                }
                save()
                let started = ContinuousClock.now
                if let result: HerdrClient.QueueStatus = try? await client.get("/api/bots/\(bot.id.uuidString.lowercased())/messages/\(task)"),
                   herdrServer(for: bot) == server {
                    user.projectWorkspaceStatus(result.taskStatus, task: task, bot: bot.id, server: server.id, started: started)
                }
            } catch {
                for key in turns.steers.keys {
                    turns.steers[key]?.bubbles.removeAll { $0 === user }
                    if turns.steers[key]?.bubbles.isEmpty == true { turns.steers[key] = nil }
                }
                if Self.shouldFallbackWorkspaceSteerToQueue(error),
                   !steerDeliveryIsUncertain(error),
                   user.metadata[Self.herdrTaskIDKey] == nil,
                   !user.workspaceRetired,
                   usesWorkspaceQueue(bot),
                   herdrServer(for: bot) == server,
                   bots.contains(where: { $0 === bot }),
                   bot.messages.contains(where: { $0 === user }) {
                    user.metadata[SteerKey.steer] = nil
                    user.metadata[TurnReplyText.origin] = nil
                    user.metadata[SteerKey.targetTask] = nil
                    user.metadata[SteerKey.afterVisibleReply] = nil
                    user.workspaceStatus = nil
                    user.workspaceLine = nil
                    if waitForTurn(user, in: bot, reason: "Draft on this Mac · awaiting workspace confirmation",
                                   predecessor: .independent) {
                        armWorkspaceReceipt(user, bot: bot)
                        sendQueuedNextMessage()
                        return
                    }
                }
                let uncertain = steerDeliveryIsUncertain(error)
                user.retireWorkspaceStatus()
                user.metadata[SteerKey.steer] = uncertain ? "uncertain" : "failed"
                if !uncertain {
                    user.metadata[TurnReplyText.origin] = nil
                    user.metadata[SteerKey.targetTask] = nil
                    user.metadata[SteerKey.afterVisibleReply] = nil
                }
            }
            save()
        }
        return true
    }

    private static func shouldFallbackWorkspaceSteerToQueue(_ error: Error) -> Bool {
        if case HerdrClient.Failure.http(let code, _) = error, code == 404 || code == 409 {
            return true
        }
        if case BackendError.unavailable(let reason) = error, reason == "The current turn is unavailable." {
            return true
        }
        return false
    }
}
