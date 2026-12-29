import Foundation

/// What a turn has shown so far and what that means, whichever way it was learned: from the bridge's event stream or
/// from its polling routes. Both feed it the same things (saved rows, the reply so far, tool calls, the agent's
/// status), and it decides the same way for both: when the turn's reply is complete, what to show meanwhile, and
/// when an agent that saved nothing has gone quiet. Because it also remembers what it already reported, a turn can
/// move from the stream to polling in the middle and no step is shown twice.
struct HerdrTurnFollower: Sendable {
    enum Step: Sendable, Equatable { case status(HerdrTurnStatus), tool(HerdrClient.ToolCall, isNew: Bool), checklist([HerdrTodoStep]), partial(String), published(HerdrPublishedResult) }
    enum Verdict: Sendable, Equatable { case waiting, reply(String), failed(HerdrClient.Failure) }

    /// The newest saved row and tool call before the turn: its own are the ones after those.
    let after: Int, afterTool: UInt64
    let submittedText: String?
    var submittedTaskID: Int?
    var quietLimit: Duration = .seconds(45)
    /// After a reply with a steered message still unanswered: how long the agent may stay idle before the turn is over.
    var settle: Duration = .seconds(15)
    /// How long an agent that was starting when the turn began may sit idle before it shows work (`judgeAgent`).
    var startQuietLimit: Duration = .seconds(150)
    /// A new reply was just seen while a task is still unanswered: the agent's status is worth reading at once.
    var wantsAgentNow = false

    private var rows: [Int: HerdrClient.Item] = [:]
    private(set) var draft: HerdrEvent.Draft?
    /// seq → whether its end was reported too.
    private var reported: [UInt64: Bool] = [:]
    var toolCount: Int { reported.count }
    private var steps: [Step] = []
    private var lastChecklist: [HerdrTodoStep] = []
    private var lastStatus: HerdrTurnStatus?, lastDraft = ""
    /// The agent program's name for the status lines, and whether the turn started the agent (or found it starting):
    /// until the agent shows work, such a turn is "starting", any other "delivered" (`HerdrTurnStatus.of`).
    var program: String?, starting = false
    /// The agent has shown work in this turn: it said so, ran a tool, or wrote text.
    private var began = false
    private var repliesSeen = 0, settleSince: ContinuousClock.Instant?, quietSince: ContinuousClock.Instant?
    /// The agent's status as last heard; nil until it was.
    var priorSpendRefusals = 0
    var codexReference: String?
    var session: HerdrEmailDraft.Session? = nil
    private var providerStatus: HerdrTurnStatus?
    private var spendFailure: HerdrClient.Failure?
    private var agentState: String?
    private var agentMessage: String?
    private var lastErrorDetail: String?
    private var loginPrompt: HerdrClient.AgentRef?
    private var nextLoginCheck: ContinuousClock.Instant?

    init(after: Int, afterTool: UInt64 = 0, quietLimit: Duration = .seconds(45), program: String? = nil, starting: Bool = false,
         submittedText: String? = nil) {
        self.after = after; self.afterTool = afterTool; self.quietLimit = quietLimit; self.program = program; self.starting = starting
        self.submittedText = submittedText
    }

    /// The newest saved row this turn has seen, to resume a stream from.
    var newestRow: Int { max(after, rows.keys.max() ?? 0) }

    /// Time offline gives no evidence that an agent stayed idle or finished answering a steer.
    mutating func connectionLost() {
        if lastStatus != .reconnecting {
            steps.append(.status(.reconnecting))
            lastStatus = .reconnecting
        }
        quietSince = nil
        agentState = nil
        settleSince = nil
        wantsAgentNow = true
    }

    // MARK: What was learned

    /// Saved rows, in any order and as often as they come: a row replaces the one with its id.
    mutating func take(rows new: [HerdrClient.Item]) {
        for row in new where row.id > after {
            if rows[row.id] == nil, let result = HerdrPublishedResult.from(row, session: session) { steps.append(.published(result)) }
            rows[row.id] = row
        }
    }

    /// Tool calls: each is reported when first seen, and once more when it has ended.
    mutating func take(tools calls: [HerdrClient.ToolCall]) {
        for call in calls.sorted(by: { $0.seq < $1.seq }) where call.seq > afterTool && reported[call.seq] != true {
            if reported[call.seq] == nil { steps.append(.tool(call, isNew: true)) } else if call.finished { steps.append(.tool(call, isNew: false)) } else { continue }
            reported[call.seq] = call.finished; began = true
        }
    }

    /// Live checklist steps for this turn, reported whenever the list changes.
    mutating func take(steps newSteps: [HerdrTodoStep]) {
        guard newSteps != lastChecklist else { return }
        lastChecklist = newSteps
        steps.append(.checklist(newSteps))
        if !newSteps.isEmpty { began = true }
    }

    /// The reply so far as the polling route gives it: the text alone, or nil when there is none.
    mutating func take(draftText text: String?) { draft = text.flatMap { $0.isEmpty ? nil : HerdrEvent.Draft(id: draft?.id ?? "", text: $0) } }

    /// The reply so far as the stream gives it: whole (`draft`), or nil when it is gone.
    mutating func take(draft whole: HerdrEvent.Draft?) { draft = whole }

    /// Text the reply so far gained. False when it does not fit what is held (another message, or another length):
    /// the reader must connect again to get it whole.
    mutating func append(draft id: String, offset: Int, text: String) -> Bool {
        if draft == nil, offset == 0 {
            draft = HerdrEvent.Draft(id: id, text: text)
            return true
        }
        guard let held = draft, held.id == id, held.text.utf8.count == offset else { return false }
        draft = HerdrEvent.Draft(id: id, text: held.text + text)
        return true
    }

    /// Appends an offset-free SSE token delta (`draft_delta` / `token` / `delta`) directly to the live draft.
    mutating func appendDelta(id: String?, text: String) {
        guard !text.isEmpty else { return }
        if let held = draft {
            if let id, !held.id.isEmpty, id != held.id {
                draft = HerdrEvent.Draft(id: id, text: text)
            } else {
                draft = HerdrEvent.Draft(id: held.id.isEmpty ? (id ?? "") : held.id, text: held.text + text)
            }
        } else {
            draft = HerdrEvent.Draft(id: id ?? "", text: text)
        }
    }

    mutating func take(agent: HerdrClient.Agent) {
        if let count = agent.spendRefusals, count > priorSpendRefusals {
            let message = agent.spendRefusalReason == "pricing"
                ? "OpenCode stopped before calling the model because it could not verify its token prices and limits."
                : "OpenCode stopped before calling the model because it could not reserve the maximum cost within this session’s spending limit."
            spendFailure = .http(409, message)
        }
        if let observed = agent.codexStatus(for: codexReference), providerStatus != observed {
            providerStatus = observed
            steps.append(.status(observed))
        }
        agentState = agent.status?.state ?? ""
        agentMessage = codexReference != nil || program?.lowercased() == "codex" ? nil : agent.status?.msg
        if agentState == "error" {
            lastErrorDetail = HerdrTurnStatus.cleanDetail(agentMessage) ?? "The agent reported an error."
        } else if agentState?.isEmpty == false {
            lastErrorDetail = nil
        }
        let current = agentState == "blocked" && agent.status?.kind?.lowercased() == "auth" ? agent.ref : nil
        if current != loginPrompt { nextLoginCheck = nil }
        loginPrompt = current
    }

    mutating func checkRejectedLogin(using client: HerdrClient, now: ContinuousClock.Instant) async throws {
        guard let loginPrompt, replies.isEmpty, rows.values.contains(where: { $0.kind == "task" && $0.state == "sent" }),
              nextLoginCheck.map({ now >= $0 }) ?? true else { return }
        nextLoginCheck = now + .seconds(4)
        guard let screen = try? await client.screen(of: loginPrompt), HerdrPrompt.requestsResendAfterLogin(screen) else { return }
        try Task.checkCancellation()
        throw HerdrClient.Failure.notDelivered("\(program ?? "The agent") needs you to sign in. Open its terminal and run /login.")
    }

    /// The steps to show that the last readings produced, oldest first.
    mutating func drain() -> [Step] { defer { steps = [] }; return steps }

    // MARK: What it means

    var replyIDs: [Int] { (replies + memoryProposals + emailDrafts).map(\.id).sorted() }
    /// Nothing but the workspace's note of why the Claude turn failed was saved: the text is no answer of the bot.
    var endedInClaudeError: Bool {
        let replies = replies
        return !replies.isEmpty && replies.allSatisfy(\.isClaudeError)
    }
    var replyModel: (String, RunSummary.ModelSource)? {
        let items = replies
        guard items.contains(where: { $0.codexModel != nil }) else { return nil }
        var names: [String] = []
        for item in items {
            let name = item.codexModel ?? "Unreported"
            if !names.contains(name) { names.append(name) }
        }
        guard names.count == 1 else { return (names.joined(separator: ", "), .combined) }
        return (names[0], items.allSatisfy { $0.codexRerouted == true } ? .rerouted : .configured)
    }
    private func ownsTask(_ row: HerdrClient.Item) -> Bool {
        row.kind == "task" && (submittedTaskID == nil || row.id == submittedTaskID || row.detail == "steer")
    }
    private var independentTasks: [HerdrClient.Item] {
        rows.values.filter { $0.kind == "task" && !ownsTask($0) }
    }
    private var replies: [HerdrClient.Item] {
        let others = independentTasks
        return rows.values.filter { row in
            guard row.kind == "reply", !row.isMemoryProposal, !row.isEmailDraft else { return false }
            guard let submittedTaskID else { return true }
            let links = (row.replyToIds ?? []) + [row.replyToId, row.answerTo?.id].compactMap { $0 }
            if links.contains(submittedTaskID) || links.contains(where: { id in
                rows[id].map(ownsTask) == true
            }) { return true }
            if !links.isEmpty { return false }
            // An unlinked legacy reply can precede a later task, or arrive while it is still queued.
            return !others.contains { $0.id < row.id && $0.state != "pending" && !$0.wasNotSent }
        }.sorted { $0.id < $1.id }
    }
    private var memoryProposals: [HerdrClient.Item] { rows.values.filter(\.isMemoryProposal).sorted { $0.id < $1.id } }
    private var emailDrafts: [HerdrClient.Item] { rows.values.filter(\.isEmailDraft).sorted { $0.id < $1.id } }
    private var answered: String { replies.map(\.text).joined(separator: "\n\n") }

    /// The saved rows and the reply so far. A message steered into the turn is one more task: the agent may answer
    /// it within the same reply, or queue it and answer it right after, and then the turn's text is both replies.
    mutating func judgeSaved(now: ContinuousClock.Instant) -> Verdict {
        let replies = replies, tasks = rows.values.filter { $0.reachedAgent && ownsTask($0) }.count, answered = answered
        // A message the bridge kept for an agent that was still starting, and then gave up: it was never typed.
        if replies.isEmpty, rows.values.contains(where: \.wasNotSent) {
            let matching = rows.values.filter { row in
                ownsTask(row) && (submittedTaskID != nil ? row.id == submittedTaskID : submittedText == nil || row.text == submittedText)
            }
            if matching.count == 1, let lost = matching.first, lost.wasNotSent {
                return .failed(.notDelivered(lost.detail.flatMap { $0.isEmpty ? nil : $0 }))
            }
        }
        if !replies.isEmpty {
            let hasUnansweredSteer = rows.values.contains { $0.reachedAgent && $0.detail == "steer" && $0.id > (replies.last?.id ?? 0) }
            let steerStillWorking = agentState == "working" && tasks == 1 && replies.count == 1
                && rows.values.contains { $0.reachedAgent && $0.detail == "steer" }
            if replies.count >= max(tasks, 1) && !hasUnansweredSteer && !steerStillWorking { return .reply(answered) }
            if replies.count != repliesSeen { repliesSeen = replies.count; settleSince = now; steps.append(.partial(answered)); wantsAgentNow = true }
            let since = settleSince ?? now
            settleSince = since
            if now - since >= settle { return .reply(answered) }
        }
        if !independentTasks.contains(where: { $0.state == "sent" }),
           let text = draft?.text, !text.isEmpty, text != lastDraft { steps.append(.partial(answered.isEmpty ? text : answered + "\n\n" + text)); lastDraft = text; began = true }
        return .waiting
    }

    /// The agent's status as last heard: what to say the turn is waiting for (`HerdrTurnStatus`), and whether an
    /// agent that saved nothing has been quiet for too long.
    mutating func judgeAgent(now: ContinuousClock.Instant) -> Verdict {
        if let spendFailure { return .failed(spendFailure) }
        if let failure = providerStatus?.providerFailure { return .failed(failure) }
        guard let state = agentState else { return .waiting }
        // The bridge still keeps the turn's message for an agent that is starting: whatever the program reports
        // meanwhile is its own start-up (Codex's counts as a turn), not work on the message.
        if rows.values.contains(where: { $0.kind == "task" && $0.state == "pending" && (submittedTaskID == nil || $0.id == submittedTaskID) }) {
            let status = HerdrTurnStatus.starting(program: program)
            if status != lastStatus { steps.append(.status(status)); lastStatus = status }
            quietSince = nil
            return .waiting
        }
        // Working again after a reply: the queued message is being answered, so keep waiting for it.
        if state == "working", settleSince != nil { settleSince = now }
        if state == "working" { began = true }
        let status = HerdrTurnStatus.of(agentState: state, program: codexReference == nil ? program : "Codex",
                                        detail: agentMessage, began: began, starting: starting)
        if status != lastStatus { steps.append(.status(status)); lastStatus = status }
        // "done" or "idle" with nothing saved: the hook may still be writing; stop waiting once it cannot be.
        guard state == "done" || state == "idle" else { quietSince = nil; return .waiting }
        let since = quietSince ?? now
        quietSince = since
        let startNotObserved = !began && replies.isEmpty && rows.values.contains(where: \.startNotObserved)
        // A starting agent may report idle before it can take its first message.
        let limit = if startNotObserved { min(quietLimit, .seconds(20)) }
                    else if starting && !began { max(quietLimit, startQuietLimit) }
                    else { quietLimit }
        guard now - since >= limit else { return .waiting }
        if !memoryProposals.isEmpty || !emailDrafts.isEmpty { return .reply(answered) }
        return .failed(startNotObserved ? .startNotObserved : .silent)
    }

    /// The session is over: the turn's replies if its hook saved any as it closed, else the turn ended unanswered.
    func ended() throws -> String {
        if let spendFailure { throw spendFailure }
        if replies.isEmpty, !memoryProposals.isEmpty || !emailDrafts.isEmpty { return "" }
        if replies.isEmpty, let failure = providerStatus?.providerFailure { throw failure }
        if replies.isEmpty, let lastErrorDetail { throw HerdrClient.Failure.agentError(lastErrorDetail) }
        guard !replies.isEmpty else { throw HerdrClient.Failure.ended }
        return answered
    }
}

extension HerdrClient {
    /// The turn on the bridge's event stream. Returns the reply, throws what the turn itself came to (`.ended`,
    /// `.silent`), and returns nil when the stream is no use: the bridge has no such route or no stream free, or it
    /// failed `streamAttempts` times in a row. The caller then polls, with `follower` as it stands. A stream that
    /// breaks after it delivered something is opened again from the newest row seen, so nothing is read twice.
    func streamedReply(to turn: Turn, follower: inout HerdrTurnFollower, emit: ([HerdrTurnFollower.Step]) -> Void,
                       live: @Sendable (LiveNote) -> Void) async throws -> String? {
        enum Input: Sendable { case event(HerdrEvent), tick, closed(Error?) }
        let clock = ContinuousClock(), agent = AgentRef(address: turn.address, createdMs: turn.createdMs)
        // `connections` bounds a stream that opens and breaks over and over: that is polling by another name.
        var failures = 0, connections = 0
        while failures < streamAttempts, connections < 24 {
            connections += 1
            try Task.checkCancellation()
            let resume = follower.newestRow
            let source = events(of: agent, after: resume > 0 ? resume : nil)
            // Events and a clock in one line: the settle and quiet limits have to pass even when nothing arrives.
            let (inputs, feed) = AsyncStream<Input>.makeStream(bufferingPolicy: .unbounded)
            let reader = Task {
                do { for try await event in source { feed.yield(.event(event)) }; feed.yield(.closed(nil)) } catch { feed.yield(.closed(error)) }
            }
            let ticker = Task { while !Task.isCancelled { try? await Task.sleep(for: pollInterval); feed.yield(.tick) } }
            defer { reader.cancel(); ticker.cancel(); feed.finish() }
            var delivered = false, broke: Error?
            connection: for await input in inputs {
                if Task.isCancelled { reader.cancel(); ticker.cancel(); throw CancellationError() }
                switch input {
                case .tick: break
                case .closed(let error):
                    broke = error; break connection
                case .event(let event):
                    switch event {
                    case .snapshot(let snapshot):
                        delivered = true; failures = 0
                        live(.following(true))
                        follower.take(rows: snapshot.rows); follower.take(tools: snapshot.tools); follower.take(draft: snapshot.draft); follower.take(steps: snapshot.steps)
                        if let agent = snapshot.agent { follower.take(agent: agent) }
                        live(.helpers(snapshot.helpers))
                        live(.plan(snapshot.plan, over: false))
                    case .history(let row): follower.take(rows: [row])
                    case .draft(let draft): follower.take(draft: draft)
                    case .draftAppend(let id, let offset, let text):
                        // Text that does not fit what is held: connect again and take the reply so far whole.
                        if !follower.append(draft: id, offset: offset, text: text) { break connection }
                    case .draftDelta(let id, let text):
                        follower.appendDelta(id: id, text: text)
                    case .tool(let call):
                        follower.take(tools: [call])
                        if HerdrBackend.toolName(call.tool) == "todo",
                           let seen = try? await preview(core: turn.core, address: turn.address, createdMs: turn.createdMs) {
                            follower.take(steps: seen.steps)
                        }
                    case .steps(let items): follower.take(steps: items)
                    case .plan(let plan): live(.plan(plan, over: plan == nil))
                    case .agent(let agent): follower.take(agent: agent)
                    case .helpers(let helpers): live(.helpers(helpers))
                    case .end:
                        // The server waited for the hook's last reply before it said so: the rows are final.
                        emit(follower.drain())
                        return try follower.ended()
                    case .heartbeat: break
                    }
                }
                let saved = follower.judgeSaved(now: clock.now), agentVerdict = follower.judgeAgent(now: clock.now)
                emit(follower.drain())
                if case .reply(let text) = saved { return text }
                if case .failed(let failure) = saved { throw failure }
                if case .failed(let failure) = agentVerdict { throw failure }
                try await follower.checkRejectedLogin(using: self, now: clock.now)
            }
            reader.cancel(); ticker.cancel()
            try Task.checkCancellation()
            // No route (an older bridge), no stream free, or not let in: the polling routes say the same more slowly.
            if let failure = broke as? Failure, !delivered { if case .http = failure { return nil }; if failure == .unauthorized || failure == .refusedHost { return nil } }
            failures += 1
            if failures < streamAttempts { try await Task.sleep(for: .milliseconds(300 * failures)) }
        }
        return nil
    }
}
