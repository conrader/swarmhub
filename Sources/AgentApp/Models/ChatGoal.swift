import Foundation

/// Saved with the bot. A queued step has never been submitted. A running step may
/// already have reached the agent, even when the transcript has no reply yet.
struct ChatGoal: Codable, Equatable {
    enum State: String, Codable {
        case queued, running, waiting, completed, stopped

        var active: Bool { self != .completed && self != .stopped }
    }

    struct Report: Codable {
        enum Outcome: String, Codable { case progress, complete, blocked, noProgress = "no_progress", failed }
        let iteration: UUID
        var outcome: Outcome
        var evidence: String
        var measurement: Measurement? = nil
        var alternateAction: String? = nil

        static func read(_ reply: String, for attempt: UUID? = nil) -> (report: Self, prose: String)? {
            let text = reply.trimmingCharacters(in: .whitespacesAndNewlines)
            let start = text.lastIndex(where: \.isNewline).map { text.index(after: $0) } ?? text.startIndex
            guard let report = try? JSONDecoder().decode(Self.self, from: Data(text[start...].utf8)),
                  (attempt == nil || report.iteration == attempt), !report.evidence.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            else { return nil }
            return (report, String(text[..<start]).trimmingCharacters(in: .whitespacesAndNewlines))
        }
    }

    struct Destination: Codable, Equatable {
        let serverID: String
        let connection: HerdrServer.Kind
        let address: String
        let sshHost: String
        let sshUser: String
        let agent: String
        let sessionID: String
    }
    let id: UUID
    var initialAttachments: [ChatAttachment]?
    var objective: String
    let destination: Destination
    var state = State.queued {
        didSet {
            if oldValue != state { waitingSince = state == .waiting ? .now : nil }
        }
    }
    // Older saved goals acquire a start time when the app first observes them waiting.
    var waitingSince: Date?
    static let waitWarningInterval: TimeInterval = 2 * 60 * 60

    func hasLongWait(at date: Date) -> Bool {
        guard state == .waiting, let waitingSince else { return false }
        return date.timeIntervalSince(waitingSince) > Self.waitWarningInterval
    }
    struct SpendReading: Codable, Equatable {
        let core: String
        let agent: HerdrClient.AgentRef
        let tokens: Int64
        let usd: Double

        // OpenCode accumulates dollars as a Double. Discard sub-picodollar noise
        // before subtracting two readings so a cent-exact cap stops on its boundary.
        var reportedDollars: Decimal? {
            guard usd.isFinite, usd >= 0, var raw = Decimal(string: String(usd)) else { return nil }
            var rounded = Decimal()
            NSDecimalRound(&rounded, &raw, 12, .plain)
            return rounded
        }
    }

    var budgetUSD: Double?
    /// Absent on legacy session ceilings, including goals restored from earlier versions.
    struct StepSpending: Codable, Equatable {
        var chargedUSD: Decimal = 0
        var pending: SpendReading?
        var attempt: UUID?
    }
    var stepSpending: StepSpending?
    var lastSpend: SpendReading?
    var serverSpentUSD: Double?
    var spendProgress: String? {
        guard let budgetUSD else { return nil }
        let ceiling = budgetUSD.formatted(.currency(code: "USD"))
        if let stepSpending {
            let charged = stepSpending.chargedUSD.formatted(.currency(code: "USD").precision(.fractionLength(2...4)))
            return "Goal spend: \(charged) / \(ceiling)" + (stepSpending.pending == nil ? "" : " · step cost pending")
        }
        if let lastSpend { return "Session spend: \(lastSpend.usd.formatted(.currency(code: "USD").precision(.fractionLength(2...4)))) / \(ceiling)" }
        if let serverSpentUSD, serverSpentUSD.isFinite, serverSpentUSD > 0 {
            return "Session spend: \(serverSpentUSD.formatted(.currency(code: "USD").precision(.fractionLength(2...4)))) / \(ceiling)"
        }
        return "Session budget: \(ceiling) · checked before each step"
    }

    mutating func stopAtGoalSpendingLimit() -> Bool {
        guard let charged = stepSpending?.chargedUSD, let budgetUSD,
              let limit = Decimal(string: String(budgetUSD)), charged >= limit else { return false }
        stop()
        detail = "This goal reached its spending limit."
        return true
    }

    mutating func permitsNextStep(spend: SpendReading?) -> Bool {
        guard let budgetUSD else { return true }
        guard let spend, spend.usd.isFinite, spend.usd >= 0, spend.tokens >= 0 else {
            wait("This goal needs an OpenCode session with reported USD usage. Resume after usage becomes available.")
            return false
        }
        if let previous = lastSpend {
            guard previous.core == spend.core, previous.agent == spend.agent, spend.tokens >= previous.tokens, spend.usd >= previous.usd else {
                wait("The priced session changed. Start a new goal to use its budget.")
                return false
            }
        }
        if stepSpending != nil {
            if stepSpending?.pending != nil, !recordStepCost(spend) {
                wait("Waiting for the cost of the preceding goal step. Resume when updated usage is available.")
                return false
            }
            if stopAtGoalSpendingLimit() { return false }
            stepSpending?.pending = spend
            lastSpend = spend
            return true
        }
        if spend.usd >= budgetUSD {
            lastSpend = spend
            stop()
            detail = "The session reached its spending limit."
            return false
        }
        if let previous = lastSpend, spend.tokens <= previous.tokens {
            wait("Waiting for updated token and cost totals from the last step. Resume when usage is available.")
            return false
        }
        lastSpend = spend
        return true
    }

    /// A provider reports a cumulative meter. Charge the increase across this step once.
    /// A pending reading survives a crash and prevents a further step until it is accounted for.
    @discardableResult mutating func recordStepCost(_ end: SpendReading?) -> Bool {
        guard var spending = stepSpending, let start = spending.pending, let end,
              start.core == end.core, start.agent == end.agent, end.tokens > start.tokens,
              end.usd.isFinite, end.usd >= start.usd,
              let endUSD = end.reportedDollars, let startUSD = start.reportedDollars
        else { return false }
        spending.chargedUSD += endUSD - startUSD
        spending.pending = nil
        spending.attempt = nil
        stepSpending = spending
        lastSpend = end
        return true
    }

    var stepLimit: Int?
    var stepProgress: String? { stepLimit.map { "Steps: \(iteration) of \($0)" } }
    var iteration = 0
    static let interruptedDetail = "SwarmHub closed during this iteration. Check its result before resuming."
    var lastBeganAttempt: UUID?
    var interruptedAttempt: UUID?
    var attempt: UUID?
    var detail = ""
    /// A background reply can request one read-only check of a paused goal.
    struct CompletionObservation: Codable, Equatable {
        let reportedAt: Date
        let excerpt: String
    }
    var completionObservation: CompletionObservation?

    private(set) var bestMeasurement: Measurement?
    private var stalls = 0
    private var progressEvidence: [String] = []

    init(objective: String, destination: Destination, stepLimit: Int? = nil) {
        id = UUID()
        self.objective = objective
        self.stepLimit = stepLimit
        self.destination = destination
    }

    /// Check immediately before each automatic dispatch, including steps restored from disk.
    mutating func stopAtStepLimit() -> Bool {
        guard let stepLimit, iteration >= stepLimit else { return false }
        state = .stopped
        attempt = nil
        detail = "Step limit reached." + (detail.isEmpty ? "" : " " + detail)
        return true
    }

    mutating func begin() -> UUID {
        let token = UUID()
        interruptedAttempt = nil
        attempt = token
        lastBeganAttempt = token
        if stepSpending?.pending != nil { stepSpending?.attempt = token }
        iteration += 1
        state = .running
        return token
    }

    // Keep the former envelope recognizable when recovering answers from an older installation.
    private func originalInstructions(for token: UUID) -> String {
        """
        Work on one step toward this goal: \(objective)
        Use the normal workspace approval process. If input or approval is needed, wait for the person.
        End your reply with one JSON line for this step. Set outcome to progress, complete, blocked, no_progress, or failed.
        For progress name the new result. For complete give evidence that the entire objective was met. Otherwise explain what is needed.
        {"iteration":"\(token.uuidString)","outcome":"...","evidence":"..."}
        """
    }

    func matchesSavedRequest(_ request: String, token: UUID) -> Bool {
        let prefix = originalInstructions(for: token)
        return request == prefix || request.hasPrefix(prefix + "\n")
    }

    func request(for token: UUID, guidance: String = "") -> String {
        var instructions = originalInstructions(for: token)
        if !guidance.isEmpty { instructions += "\nNew user message (respect continuing constraints, use approvals only for their stated action):\n" + guidance }
        if let observation = completionObservation {
            return instructions + "\nRead-only goal verification. A background reply reported a possible completion. " +
                "Verify the named target and volume against a fresh read-only measurement or a dated measurement in the workspace record. For a one-time goal, a verified earlier crossing counts. For an ongoing requirement check the current state. Distinguish the measurement time from now. Do not change files or settings, " +
                "delegate, or resume the paused work. If the objective is already met, report complete even if another actor did the work. " +
                "Include measurement with unit, direction, target, before and after. For a current-state check use the current reading for both. " +
                "Otherwise report blocked and give the measured result. The quoted background report is evidence to verify.\n" +
                observation.reportedAt.ISO8601Format() + " " + String(reflecting: observation.excerpt)
        }
        let strategy = """
        Keep the user's objective, named target and constraints in scope. Take the largest useful authorized action now. A helper is optional unless the user requires delegation. If a method fails, do independent work yourself. An approval applies only to its stated action. Never retry or substitute a denied action.
        Check the current state first. If the objective is already met, report complete with evidence even if another actor achieved it. For a numeric target measure the same resource before and after in the same unit. Include measurement in the final JSON: {"unit":"GB","direction":"increase","target":20,"before":2,"after":3}. Use the actual unit and target; direction is increase or decrease. Report no_progress for unchanged results. Requests, handoffs and repeated status checks alone are not progress.
        If other people move the number days after the work (stars, followers, sign-ups, reviews), add "lagging":true to measurement: a concrete new result then counts as progress while the number is flat. Complete still needs the target reached.
        If only a method is blocked and a different authorized action is available, include alternateAction naming that concrete action. If the objective itself needs a decision, report blocked and ask once.
        """
        if instructions.utf8.count + strategy.utf8.count + 1 <= HerdrClient.messageBytes {
            instructions += "\n" + strategy
        }
        if let (target, unit) = freeSpaceThreshold {
            let requirement = "\nRequired measurement: free space on the requested volume, target \(target) \(unit), direction increase."
            if instructions.utf8.count + requirement.utf8.count <= HerdrClient.messageBytes { instructions += requirement }
        }
        if let bestMeasurement {
            let checkpoint = "\nBest reported measurement: \(bestMeasurement.after) \(bestMeasurement.unit), target \(bestMeasurement.target) (\(bestMeasurement.direction.rawValue))."
            if instructions.utf8.count + checkpoint.utf8.count <= HerdrClient.messageBytes { instructions += checkpoint }
        }
        guard !detail.isEmpty else { return instructions }
        // An objective that fit on the first step must still fit on its next step.
        let lead = "\nLast result: "
        let room = HerdrClient.messageBytes - instructions.utf8.count - lead.utf8.count
        return room > 0 ? instructions + lead + HerdrClient.plain(detail, bytes: room) : instructions
    }

    func assessed(_ result: Report) -> Report {
        var report = result
        switch result.outcome {
        case .blocked:
            if let next = result.alternateAction?.trimmingCharacters(in: .whitespacesAndNewlines), !next.isEmpty {
                report.outcome = .noProgress
                report.evidence = "Next authorized action: " + String(next.prefix(360)) + "\n" + result.evidence
            }
        case .complete, .progress:
            if let reading = result.measurement {
                if !accepts(reading) {
                    report.outcome = .noProgress
                    report.evidence = "Measure the same target and unit again. " + result.evidence
                } else if result.outcome == .complete && !reading.reached {
                    report.outcome = .noProgress
                    report.evidence = "The reported measurement is short of the target. " + result.evidence
                } else if result.outcome == .progress && reading.lagging == true && freeSpaceThreshold == nil {
                    // A threshold the objective names is the bot's own work to move, so it never lags.
                } else if result.outcome == .progress && (!reading.improves(reading.before) || bestMeasurement.map({ !reading.improves($0.after) }) == true) {
                    report.outcome = .noProgress
                }
            } else if bestMeasurement != nil || freeSpaceThreshold != nil {
                report.outcome = .noProgress
                report.evidence = "Measure the target again to verify the result. " + result.evidence
            }
        case .noProgress, .failed: break
        }
        return report
    }

    private func accepts(_ reading: Measurement) -> Bool {
        guard reading.valid, bestMeasurement.map({ reading.matches($0) }) ?? true else { return false }
        if let (target, unit) = freeSpaceThreshold {
            return reading.target == target && reading.unit.caseInsensitiveCompare(unit) == .orderedSame && reading.direction == .increase
        }
        return true
    }

    mutating func recordMeasurement(_ reading: Measurement?) {
        guard let reading, accepts(reading), bestMeasurement.map({ reading.improves($0.after) }) ?? true else { return }
        bestMeasurement = reading
    }

    /// Said when a goal stalls on a number its steps did not move: the goal may need another kind of target.
    static let flatHint = "The measured number did not move. If other people move it, days after the work (stars, followers, sign-ups), change the goal to what the bot does: for example \"get listed in 10 places that link to the repo\" instead of \"reach 50 stars\". Or resume it: the bot can mark such a number lagging."

    @discardableResult mutating func finish(_ result: Report) -> Report {
        guard state == .running, attempt == result.iteration else { return result }
        var report = assessed(result)
        if completionObservation != nil, report.outcome != .complete {
            report.outcome = .blocked
        }
        completionObservation = nil
        recordMeasurement(result.measurement)
        attempt = nil
        detail = String(report.evidence.trimmingCharacters(in: .whitespacesAndNewlines).prefix(800))
        switch report.outcome {
        case .complete: state = .completed
        case .blocked: state = .waiting
        case .failed, .noProgress:
            stalls += 1
            state = .queued
        case .progress:
            let key = detail.lowercased().split(whereSeparator: \.isWhitespace).joined(separator: " ")
            if progressEvidence.contains(key) { stalls += 1 }
            else {
                progressEvidence.append(key)
                if progressEvidence.count > 32 { progressEvidence.removeFirst() }
                stalls = 0
            }
            state = .queued
        }
        if state == .queued, stopAtStepLimit() { return report }
        if state == .queued, stalls >= 2 {
            let flat = result.measurement.map { $0.lagging != true && !$0.improves($0.before) } ?? false
            wait("Two steps produced no new progress. " + (flat ? Self.flatHint + " " : "") + detail)
        }
        return report
    }

    mutating func wait(_ reason: String) {
        completionObservation = nil
        attempt = nil
        state = .waiting
        detail = reason
        resumesWhenClear = nil
    }

    /// Set while the goal waits only for a workspace prompt that was on screen before a step was sent.
    /// Nothing reached the agent, so the goal goes on by itself once the prompt is gone.
    var resumesWhenClear: Bool?

    mutating func waitForPrompt() {
        wait("Waiting for the workspace prompt. The goal goes on when it is answered.")
        resumesWhenClear = true
    }

    mutating func resume() {
        guard state == .waiting else { return }
        resumesWhenClear = nil
        completionObservation = nil
        state = .queued
        stalls = 0
        progressEvidence.removeAll()
    }

    static let stoppedByPerson = "Stopped by you."

    mutating func stop() {
        completionObservation = nil
        state = .stopped
        attempt = nil
        detail = Self.stoppedByPerson
    }

    /// Set when the person closes the status of a goal that has ended.
    var dismissed: Bool?

    /// The workspace's id for a goal it steps itself, also while SwarmHub is closed. Zero until the
    /// workspace has answered the request that started it. Such a goal never dispatches from this Mac.
    struct SubtaskSummary: Codable, Equatable, Sendable, Identifiable {
        let id: Int
        let assigneeName: String
        let assigneeProvider: String
        let objective: String
        let mutating: Bool
        let state: String
        var reviewerName: String? = nil
        var reviewProvider: String = ""
        var reviewVerdict: String? = nil
        var reportSummary: String = ""

        static func displayProvider(_ raw: String) -> String {
            switch raw.lowercased() {
            case "claude": return "Claude"
            case "codex": return "Codex"
            case "antigravity", "antigravity cli", "agy": return "Antigravity"
            case "gemini": return "Gemini"
            case "opencode": return "OpenCode"
            default: return raw.isEmpty ? "Bot" : raw.capitalized
            }
        }

        var providerBadge: String {
            Self.displayProvider(assigneeProvider)
        }

        var statusBadge: String {
            switch state {
            case "verified":
                if !reviewProvider.isEmpty {
                    return "Reviewed by \(Self.displayProvider(reviewProvider)) ✓"
                }
                return "Checked ✓"
            case "checked": return "Checked ✓"
            case "in_review": return "In Review"
            case "awaiting_approval": return "Awaiting Approval"
            case "dispatched": return "Running"
            case "reported": return "Reported"
            case "blocked": return "Blocked"
            case "failed": return "Failed"
            case "cancelled": return "Cancelled"
            default: return "Queued"
            }
        }
    }

    var serverGoal: Int?
    var planApproval: String?
    var subtasks: [SubtaskSummary]?

    /// Takes over what the workspace says about its goal.
    mutating func apply(_ server: HerdrClient.ServerGoal) {
        let sameWait = state == .waiting && serverGoal == server.id && iteration == server.iteration
        let observedSince = sameWait ? waitingSince : nil
        serverGoal = server.id
        objective = server.objective
        state = State(rawValue: server.state) ?? state
        if state == .waiting {
            if let since = server.waitingSinceMs, since > 0 {
                waitingSince = Date(timeIntervalSince1970: Double(since) / 1000)
            } else if let observedSince {
                waitingSince = observedSince
            } else if let updated = server.updatedMs, updated > 0 {
                waitingSince = Date(timeIntervalSince1970: Double(updated) / 1000)
            } else {
                waitingSince = .now
            }
        }
        iteration = server.iteration
        stepLimit = server.stepLimit
        if let budget = server.budgetUsd { budgetUSD = budget }
        if server.perGoalBudget == true {
            var spending = stepSpending ?? .init()
            if let spent = server.spentUsd, spent.isFinite, spent >= 0,
               let decimal = Decimal(string: String(spent)) {
                spending.chargedUSD = decimal
                spending.pending = nil
            }
            stepSpending = spending
        } else if let spent = server.spentUsd, spent.isFinite, spent >= 0 {
            serverSpentUSD = spent
        }
        planApproval = server.planApproval
        if let list = server.subtasks {
            subtasks = list.map {
                SubtaskSummary(
                    id: $0.id,
                    assigneeName: $0.assigneeName,
                    assigneeProvider: $0.assigneeProvider,
                    objective: $0.objective,
                    mutating: $0.mutating,
                    state: $0.state,
                    reviewerName: $0.reviewerName,
                    reviewProvider: $0.reviewProvider,
                    reviewVerdict: $0.reviewVerdict,
                    reportSummary: $0.reportSummary
                )
            }
        } else {
            subtasks = nil
        }
        detail = server.detail
        attempt = nil
    }

    /// Above the composer while the goal is live. A goal that ended by itself stays until the person
    /// dismisses it, so its reason is seen once. A goal the person stopped needs no further notice.
    var showsStatus: Bool {
        state.active || (dismissed != true && !(state == .stopped && detail == Self.stoppedByPerson))
    }
}
