import Foundation

/// A group round and one member's turn. Members answer one after another; every member the round did not reach
/// gets a `notSent` row, so nothing is skipped without a trace.
extension AppStore {
    func runGroupRound(group: GroupChat, run: GroupRun, token: UUID, recipients: [UUID], images: [String], trigger: ChatMessage) async {
        var skipped: [UUID] = []; var skipWhy = "stopped"
        for (index, botID) in recipients.enumerated() {
            let rest = Array(recipients[index...])
            while let parallel = runningTurns.values.first(where: { $0.conversation === group && $0.token != token && $0.botID == botID }), let task = parallel.task {
                await task.value
            }
            if run.stopped || Task.isCancelled { skipped = rest; skipWhy = "stopped"; break }
            // A round starts no member's turn while the path is down.
            if turns.pathDown { skipped = rest; skipWhy = "offline"; break }
            group.round?.remaining.removeAll { $0 == botID }
            guard group.memberIDs.contains(botID), let bot = bots.first(where: { $0.id == botID && !$0.isReadOnlyArchive }) else { save(); continue }
            group.round?.active = botID; save()
            let outcome = await groupTurn(bot: bot, group: group, run: run, token: token, images: images, trigger: trigger)
            group.round?.active = nil; save()
            if case .stopsRest(let why)? = outcome?.round, index + 1 < recipients.count { skipped = Array(recipients[(index + 1)...]); skipWhy = why; break }
        }
        markSkipped(skipped, in: group, trigger: trigger, why: skipWhy)
        group.round = nil; group.activeMemberID = nil
        endTurn(token)
        objectWillChange.send(); save()
        sendQueuedNextMessage()
    }

    /// Members the round did not ask: a `notSent` row each (Retry lives there) and one line naming them.
    func markSkipped(_ ids: [UUID], in group: GroupChat, trigger: ChatMessage, why: String) {
        let members = ids.compactMap { id in group.memberIDs.contains(id) ? bots.first { $0.id == id } : nil }
        guard !members.isEmpty else { return }
        for bot in members {
            group.messages.append(ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: trigger.id.uuidString, TurnKey.why: why], authorID: bot.id, turnState: .notSent))
        }
        let names = members.map(\.name).joined(separator: ", ")
        let line = why == "stopped" ? "Stopped. Skipped: \(names)." : why == "quit" ? "\(AppConstants.name) quit before \(names) were asked. Retry on their rows." : "Not sent to \(names) (\(why))."
        group.messages.append(ChatMessage(role: .system, content: line, metadata: [TurnKey.tone: "warning"]))
        objectWillChange.send()
    }

    /// One member's turn. `reusing` is a `notSent` row Retry sends into.
    @discardableResult func groupTurn(bot: Bot, group: GroupChat, run: GroupRun, token: UUID, images: [String], trigger: ChatMessage, reusing row: ChatMessage? = nil, preparedFiles: [HerdrClient.TaskFile]? = nil) async -> TurnOutcome? {
        guard !run.stopped, !Task.isCancelled, group.memberIDs.contains(bot.id), !bot.isReadOnlyArchive,
              groups.contains(where: { $0 === group }), bots.contains(where: { $0 === bot }) else { return nil }
        if isSleeping(bot) {
            markSkipped([bot.id], in: group, trigger: trigger, why: "sleeping until woken")
            return nil
        }
        // A saved document whose access was removed after the round started is never sent to this member.
        do { try validateArtifactAccess(trigger, botID: bot.id) } catch { group.messages.append(ChatMessage(role: .system, content: "\(bot.name) was skipped: \(error.localizedDescription)")); return nil }
        let activeBackend: any AgentBackend
        do { activeBackend = try backend(for: bot) } catch { group.messages.append(ChatMessage(role: .system, content: "\(bot.name) was skipped: \(error.localizedDescription)")); return nil }
        let assistant: ChatMessage
        let priorReply = row.map(ReplySnapshot.init)
        if let row, let priorReply {
            assistant = row
            priorReply.prepareForRetry(row)
        } else {
            assistant = ChatMessage(role: .assistant, content: "", isStreaming: true, metadata: [TurnKey.forUser: trigger.id.uuidString], authorID: bot.id, turnState: .incomplete)
            group.messages.append(assistant)
        }
        if let herdr = activeBackend as? HerdrBackend { assistant.metadata[TurnKey.agent] = herdr.client.sendTransportStatus.code }
        if runningTurns[group.id]?.token == token { group.activeMemberID = bot.id }
        if let turn = turn(token: token) {
            turn.botID = bot.id; turn.assistant = assistant; turn.backend = activeBackend
            turn.awaitingSteerCapability = (activeBackend as? HerdrBackend)?.steers == true
        }
        objectWillChange.send()
        let saveFailure = saveNow()
        if turns.saveFailing {
            if let row, let priorReply {
                let error = BackendError.unavailable("Could not save this message in chat history. \(saveFailure ?? "Could not save chat.")")
                restoreRefusedGroupRetry(row, snapshot: priorReply, failure: error, bot: bot, in: group, token: token)
                return nil
            }
            assistant.isStreaming = false
            assistant.turnState = .notSent
            assistant.metadata[TurnKey.why] = "could not save chat"
            if runningTurns[group.id]?.token == token { group.activeMemberID = nil }
            if let turn = turn(token: token) { turn.botID = nil; turn.backend = nil }
            setSteerAvailable(false, token: token)
            objectWillChange.send()
            return TurnOutcome(state: .notSent, why: "could not save chat", round: .stopsRest(why: "could not save chat"))
        }
        let sessionID = turnSessionID(in: group, bot: bot)
        let isReview = trigger.metadata[Self.groupHandoffResultKey] != nil
        let configuredHandoffs = isReview ? [] : (group.workflows[bot.id]?.handoffs ?? [])
        var end: TurnEnd
        do {
            try Task.checkCancellation()
            let member = GroupRouting.Member(id: bot.id, name: bot.name)
            let members = routingMembers(of: group)
            let messages = readableMessages(group.messages, for: bot.id).filter { $0.metadata[TurnWaitCopy.key] != "waiting" }
            let herdr = activeBackend as? HerdrBackend
            var files = try preparedFiles ?? (herdr == nil ? [] : trigger.attachments.map(attachmentEncoder.taskFile(for:)))
            var workflow = group.workflowPrefix(for: bot, members: self.members(of: group), includeHandoffs: !isReview)
            let author = trigger.authorID.flatMap { id in members.first { $0.id == id }?.name } ?? userName
            let current = "\(author): \(trigger.modelText)"
            if isReview {
                let original = group.messages.first { $0.id == trigger.replyToID }?.modelText ?? ""
                workflow += "Continue your original group task using the review below.\nOriginal task: " + original + "\n\n"
            }
            let context: String
            if let herdr {
                let limit = groupMessageBudget(herdr, hasFiles: !files.isEmpty)
                let inline = workflow.utf8.count + current.utf8.count <= limit
                let available = inline ? limit - workflow.utf8.count : limit
                let history = isReview && current.utf8.count > available ? current : try GroupRouting.herdrContext(for: member, groupName: group.name, members: members,
                    messages: messages, current: trigger, limit: available, userName: userName, currentLine: current)
                let delivery = try TeamWorkflowDelivery(workflow: workflow, message: history, inlineLimit: limit,
                    fileLimit: groupMessageBudget(herdr, hasFiles: true), occupiedNames: Set(files.map { $0.uploadName.lowercased() }))
                context = delivery.text
                if let file = delivery.file { files.append(file) }
                assistant.metadata[GroupRouting.contextThrough] = trigger.id.uuidString
            } else {
                let lastVisible = messages.last { !$0.isSteer && ($0.role == .user || $0.role == .assistant && !$0.content.isEmpty) }
                let through = trigger.metadata[ChoiceReply.cardKey] == nil ? lastVisible ?? trigger : trigger
                assistant.metadata[GroupRouting.contextThrough] = through.id.uuidString
                context = workflow + GroupRouting.context(for: member, groupName: group.name, members: members,
                    messages: messages, current: trigger.id, userName: userName)
            }
            if let failure = saveBeforeSending() {
                if let row, let priorReply {
                    restoreRefusedGroupRetry(row, snapshot: priorReply, failure: failure, bot: bot, in: group, token: token)
                    return nil
                }
                throw failure
            }
            let stream = try await activeBackend.send(.init(sessionID: sessionID, systemPrompt: bot.outboundPersona,
                messages: [(role: "user", content: context)], images: herdr == nil ? images : [], files: files,
                clientMessageID: trigger.id.uuidString,
                deliveryRetryTarget: HerdrClient.DeliveryTarget.decode(assistant.metadata[TurnKey.deliveryRetryTarget])))
            if herdr == nil, isCurrent(token) { setSteerAvailable((try? await activeBackend.features())?.contains("run_steer") == true, token: token) }
            end = try await consumeTurn(stream, assistant: assistant, bot: bot, group: group, cumulativeReplacements: herdr != nil)
        } catch is CancellationError { end = .stoppedByUser
        } catch let error as URLError where error.code == .cancelled && Task.isCancelled { end = .stoppedByUser
        } catch { end = .error(error) }
        if Task.isCancelled || run.stopped, case .completed = end {} else if Task.isCancelled || run.stopped { end = .stoppedByUser }
        let reply = endTurnParts(assistant, end: end)
        if case .stoppedByUser = end, reply.turnState != .stopped { reply.turnState = .stopped; reply.metadata[TurnKey.why] = "stopped" }
        let outcome = finishTurn(end, assistant: reply, bot: bot, in: group)
        if runningTurns[group.id]?.token == token { group.activeMemberID = nil }
        if let turn = turn(token: token) { turn.botID = nil; turn.backend = nil }
        setSteerAvailable(false, token: token)
        if outcome.state == .finished && !run.stopped && !Task.isCancelled {
            deliverGroupHandoff(in: group, from: bot, trigger: trigger, reply: reply, configured: configuredHandoffs)
        }
        groupReplyArrived(reply, state: outcome.state, from: bot, in: group)
        objectWillChange.send(); save()
        return outcome
    }

    private func restoreRefusedGroupRetry(_ row: ChatMessage, snapshot: ReplySnapshot, failure: BackendError, bot: Bot, in group: GroupChat, token: UUID) {
        restoreRefusedRetry(row, snapshot: snapshot, failure: failure, bot: bot, in: group)
        if runningTurns[group.id]?.token == token { group.activeMemberID = nil }
        if let turn = turn(token: token) { turn.botID = nil; turn.backend = nil }
        setSteerAvailable(false, token: token)
        objectWillChange.send()
    }

    func groupReplyArrived(_ reply: ChatMessage, state: TurnState, from bot: Bot, in group: GroupChat) {
        let text = reply.content.trimmingCharacters(in: .whitespacesAndNewlines)
        if reply.countsAsUnreadReply && (state == .finished || state == .incomplete) && !showsGroupChat(group) { group.unreadCount += 1 }
        if state == .finished && !text.isEmpty {
            AvatarReactions.shared.completed(bot)
            if ChoiceFallback.blocksWork(reply.content) {
                alertUnlessWithMainBot(bot: bot, reply: reply) { [weak self] in
                    self?.notifyBlockingCard(bot: bot, group: group, reply: reply)
                }
            } else {
                let kind = NotificationClassifier.classifyReply(reply.content)
                guard kind == .decision else {
                    return notify(bot: bot, group: group, kind: kind, body: reply.finalText.trimmingCharacters(in: .whitespacesAndNewlines))
                }
                alertUnlessWithMainBot(bot: bot, reply: reply) { [weak self] in
                    self?.notify(bot: bot, group: group, kind: kind, body: NotificationClassifier.decisionBody(from: reply.content))
                }
            }
        }
    }
}
