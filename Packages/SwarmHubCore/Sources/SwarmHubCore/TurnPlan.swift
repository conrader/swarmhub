import Foundation

/// A bot's plan for one task, as the workspace keeps it: one sentence, the steps, and whether the work goes on.
///
/// Reading it never fails. A plan this build cannot read is empty and stays hidden, so its message is still shown.
public struct TurnPlan: Codable, Sendable, Equatable, Hashable {
    public enum Phase: String, Codable, Sendable, Hashable {
        /// The bot works on it.
        case live
        /// The bot's turn is over and a helper works on the current step.
        case waiting
        /// Nothing goes on any more: the list belongs to an answer.
        case ended
    }

    public let intro: String?
    public let steps: [TodoStep]
    public let phase: Phase
    /// How many helpers the plan waits for.
    public let helpers: Int

    private enum CodingKeys: String, CodingKey {
        case intro, steps, helpers
        case phase = "state"
    }

    public init(intro: String? = nil, steps: [TodoStep], phase: Phase = .live, helpers: Int = 0) {
        self.intro = intro.flatMap { $0.isEmpty ? nil : $0 }
        self.steps = steps
        self.phase = phase
        self.helpers = helpers
    }

    /// The steps of a workspace that does not know plans yet; nil when there are none.
    public init?(_ steps: [HerdrTodoStep]) {
        guard !steps.isEmpty else { return nil }
        self.init(steps: steps.map { TodoStep(title: $0.title, status: $0.parsedStatus) })
    }

    public init(from decoder: Decoder) throws {
        let values = try? decoder.container(keyedBy: CodingKeys.self)
        let phase = (try? values?.decodeIfPresent(String.self, forKey: .phase)).flatMap(Phase.init(rawValue:))
        self.init(
            intro: try? values?.decodeIfPresent(String.self, forKey: .intro),
            steps: (try? values?.decodeIfPresent([TodoStep].self, forKey: .steps)) ?? [],
            // An unknown word must not leave a ring turning.
            phase: phase ?? .ended,
            helpers: (try? values?.decodeIfPresent(Int.self, forKey: .helpers)) ?? 0
        )
    }

    public var isEmpty: Bool { steps.isEmpty }
    public var isWaiting: Bool { phase == .waiting }
    public var isEnded: Bool { phase == .ended }
    /// Shown above the message field; every other plan belongs to a message.
    public var isShownLive: Bool { !isEmpty && !isEnded }

    /// The status to draw. The end of the work finishes no step, and it leaves none in progress either.
    public func status(at index: Int) -> TodoStepStatus {
        let status = steps[index].status
        return isEnded && (status == .pending || status == .inProgress) ? .unfinished : status
    }

    public var doneCount: Int { steps.completedCount }
    /// Every step was done or left out on purpose.
    public var isComplete: Bool { !isEmpty && steps.allSatisfy { $0.status == .done || $0.status == .skipped } }
    public var hasFailed: Bool { steps.hasFailed }
    /// The step the bot is at, or the next one.
    public var currentIndex: Int? {
        guard !isEnded else { return nil }
        return steps.firstIndex { $0.status == .inProgress } ?? steps.firstIndex { $0.status == .pending }
    }

    /// The rows a small window shows: the step the bot is at with its neighbours, or the last ones when all are done.
    public func window(of rows: Int) -> Range<Int> {
        guard rows > 0, rows < steps.count else { return 0..<max(0, rows > 0 ? steps.count : 0) }
        let last = steps.count - rows
        let first = currentIndex.map { min(last, max(0, $0 - rows / 2)) } ?? last
        return first..<first + rows
    }

    /// How many steps were finished between two readings of the same plan. A plan that is only now known has none.
    public func finished(since old: TurnPlan?) -> Int {
        guard let old else { return 0 }
        func done(_ plan: TurnPlan) -> [String: Int] {
            Dictionary(plan.steps.map { ($0.title, $0.status == .done ? 1 : 0) }, uniquingKeysWith: +)
        }
        let before = done(old)
        return done(self).reduce(0) { sum, step in sum + max(0, step.value - (before[step.key] ?? step.value)) }
    }

    /// The same plan once its work is over.
    public func ended() -> TurnPlan {
        let last = TurnPlan(intro: intro, steps: steps, phase: .ended)
        return TurnPlan(
            intro: intro,
            steps: steps.indices.map { TodoStep(title: steps[$0].title, status: last.status(at: $0)) },
            phase: .ended
        )
    }

    // MARK: Words

    /// "7 steps", with the form some languages use for two to four.
    public func countLabel(locale: String? = nil) -> String {
        Self.stepsLabel(steps.count, locale: locale)
    }

    public static func stepsLabel(_ count: Int, locale: String? = nil) -> String {
        if count == 1 { return SwarmHubL10n.tr("1 step", locale: locale) }
        let few = (2...4).contains(count % 10) && !(12...14).contains(count % 100)
        return SwarmHubL10n.tr(few ? "%lld steps (few)" : "%lld steps", Int64(count), locale: locale)
    }

    /// The folded line under an answer: "7 steps", or "7 steps · 5 of 7 done" when some were not.
    public func summary(locale: String? = nil) -> String {
        guard !isComplete else { return countLabel(locale: locale) }
        let done = SwarmHubL10n.tr("%lld of %lld done", Int64(doneCount), Int64(steps.count), locale: locale)
        return "\(countLabel(locale: locale)) · \(done)"
    }

    /// What VoiceOver says after the step's own words: "Step 4 of 7, In progress".
    public func position(of index: Int, locale: String? = nil) -> String {
        let place = SwarmHubL10n.tr("Step %lld of %lld", Int64(index + 1), Int64(steps.count), locale: locale)
        let status = status(at: index)
        let words = status == .inProgress && isWaiting ? waitingLabel(locale: locale) : status.label(locale: locale)
        return "\(place), \(words)"
    }

    public func waitingLabel(locale: String? = nil) -> String {
        SwarmHubL10n.tr(helpers > 1 ? "Waiting for helpers" : "Waiting for a helper", locale: locale)
    }

    // MARK: Kept with a message

    /// The plan as text for a message's metadata: the same plan always gives the same text.
    public var stored: String? {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        return (try? encoder.encode(self)).flatMap { String(data: $0, encoding: .utf8) }
    }

    public init?(stored: String?) {
        guard let stored, let plan = try? JSONDecoder().decode(TurnPlan.self, from: Data(stored.utf8)), !plan.isEmpty else { return nil }
        self = plan
    }
}
