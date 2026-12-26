import Foundation
import SwarmHubCore

/// P27 D9: one tool event from a backend stream. `preview` is already one line, redacted and truncated by the backend;
/// `callID` pairs a finish with its start when the stream carries one.
struct ToolEvent: Sendable, Equatable {
    enum Phase: String, Sendable { case started, progress, completed, failed }
    var phase: Phase; var name: String; var preview: String? = nil; var callID: String? = nil
    /// P34: a started step's full command when it runs bot-msg (P41: from the args, else the uncut first line of the
    /// display text), or a staged updater command. Results are kept up to 1 MB for all tools.
    var command: String? = nil; var result: String? = nil

    static let previewLimit = 80

    /// A preview safe to show and store: first line only, secrets removed (the shared filter and the connection's own
    /// key), at most `previewLimit` characters. Nil when nothing is left.
    static func preview(_ raw: String?, key: String = "") -> String? {
        guard let raw else { return nil }
        let text = redacted(raw.split(whereSeparator: \.isNewline).first.map(String.init) ?? "", key: key)
        guard !text.isEmpty else { return nil }
        return text.count > previewLimit ? String(text.prefix(previewLimit - 1)) + "…" : text
    }

    /// One line with secrets removed (the shared filter and the connection's own key), not cut.
    static func redacted(_ line: String, key: String = "") -> String {
        var text = line
        if key.count >= 4 { text = text.replacingOccurrences(of: key, with: "[key]") }
        text = SecretFilter.redacted(text)
        // `API_SERVER_KEY=…`, `token: …`: the value after any key-ish name goes too.
        return text.replacingOccurrences(of: #"(?i)\b([A-Z0-9_.-]*(?:KEY|TOKEN|SECRET|PASSWORD|PASSWD)[A-Z0-9_.-]*\s*[=:]\s*)("[^"]*"|'[^']*'|\S+)"#,
                                         with: "$1[removed]", options: .regularExpression).trimmingCharacters(in: .whitespaces)
    }
}

/// One step of a reply: a tool the bot ran, what it ran it on, when, and whether it failed.
struct ToolStep: Codable, Equatable, Sendable {
    var name: String; var preview: String?; var startedAt: Date; var finishedAt: Date?; var failed = false; var callID: String?
    /// P43: where in the reply's text (UTF-16 offset into `content`) the step started; nil on steps saved before P43.
    var textOffset: Int?
    var isRunning: Bool { finishedAt == nil }
}

/// The ordered steps of one assistant reply, kept with the message. Only the last `limit` steps are kept; `total` still
/// counts every one, so the folded row says how many there were.
struct ToolActivity: Codable, Equatable, Sendable {
    static let limit = 50
    var steps: [ToolStep] = []; var total = 0; var endedAt: Date?

    /// Internal tools (`_thinking`) are not steps.
    static func isShown(_ name: String) -> Bool { !name.isEmpty && !name.hasPrefix("_") }

    mutating func apply(_ event: ToolEvent, at now: Date, textOffset: Int? = nil) {
        guard Self.isShown(event.name) else { return }
        switch event.phase {
        case .started:
            if let id = event.callID, steps.contains(where: { $0.callID == id }) { return }
            steps.append(ToolStep(name: event.name, preview: event.preview, startedAt: now, callID: event.callID, textOffset: textOffset)); total += 1
            if steps.count > Self.limit { steps.removeFirst(steps.count - Self.limit) }
        case .progress:
            if let index = match(event), steps[index].preview == nil { steps[index].preview = event.preview }
        case .completed, .failed:
            guard let index = match(event) else { return }
            steps[index].finishedAt = now; steps[index].failed = event.phase == .failed
            if event.preview != nil, steps[index].preview == nil { steps[index].preview = event.preview }
        }
    }

    /// The running step an event belongs to: same call id, else the oldest running step of that tool, else the newest running one.
    private func match(_ event: ToolEvent) -> Int? {
        if let id = event.callID, let index = steps.lastIndex(where: { $0.callID == id && $0.isRunning }) { return index }
        return steps.firstIndex { $0.isRunning && $0.name == event.name } ?? steps.lastIndex { $0.isRunning }
    }

    /// The turn ended: every step still open ends with it.
    mutating func finish(at now: Date) {
        endedAt = now
        for index in steps.indices where steps[index].isRunning { steps[index].finishedAt = now }
    }

    var current: ToolStep? { steps.last { $0.isRunning } }

    /// P43: one burst of steps (a range of `steps`) for its own row; it counts only its own steps.
    func burst(_ range: Range<Int>) -> ToolActivity {
        let part = Array(steps[range.clamped(to: steps.indices)])
        return ToolActivity(steps: part, total: part.count, endedAt: part.contains(where: \.isRunning) ? nil : part.compactMap(\.finishedAt).max())
    }

    /// 1-based number of `step` among all `total` steps (older ones may have been dropped).
    func number(of step: ToolStep) -> Int {
        guard let index = steps.lastIndex(of: step) else { return total }
        return total - (steps.count - 1 - index)
    }
}

/// The words the chat and the sidebar use for activity (plain, simple copy).
enum ActivityCopy {
    private static let commandNames = ["terminal", "shell", "bash", "exec_command", "execute_code", "process"]

    static func lastCommand(in activity: ToolActivity) -> String? {
        activity.steps.last { commandNames.contains($0.name.lowercased()) && $0.preview != nil }?.preview
    }

    /// "Running a command", "Reading a file"; a tool without plain words is "Running <tool>".
    static func label(_ tool: String) -> String {
        let name = tool.lowercased()
        let plain: [(keys: [String], text: String)] = [
            (commandNames, "Running a command"),
            (["read_file", "search_files", "file_read", "list_files"], "Reading a file"),
            (["write_file", "patch", "edit_file", "file_write"], "Editing a file"),
            (["web_search", "search"], "Searching the web"),
            (["web_extract", "browser_navigate", "browser", "fetch"], "Reading a web page"),
            (["skills_list", "skill_view", "skill_manage"], "Reading its skills"),
            (["memory"], "Updating its memory"),
            (["todo"], "Updating its to-do list"),
            (["delegate_task"], "Handing off a task"),
            (["image_generate"], "Making an image"),
            (["send_message"], "Sending a message")
        ]
        if let match = plain.first(where: { $0.keys.contains(name) }) { return match.text }
        if name.hasPrefix("browser_") { return "Using the browser" }
        return "Running \(tool)"
    }

    /// "1 m 12 s", "45 s", "1 h 3 m".
    static func duration(_ seconds: TimeInterval, compact: Bool = false) -> String {
        let gap = compact ? "" : " "
        let total = max(0, Int(seconds))
        if total >= 3600 { return "\(total / 3600)\(gap)h \(total % 3600 / 60)\(gap)m" }
        if total >= 60 { return "\(total / 60)\(gap)m \(total % 60)\(gap)s" }
        return "\(total)\(gap)s"
    }

    /// What the agent's server says a live reply is waiting for, when that says more than the phase read from text
    /// and tool steps: always while the agent waits for the person, otherwise while no text arrives and no step runs
    /// (where the phase alone would say "Thinking…" for an agent that is still starting).
    static func agentStatus(_ status: HerdrTurnStatus?, phase: ChatActivityPhase) -> HerdrTurnStatus? {
        guard let status, status.isSendTransport || status == .reconnecting || status.needsPerson || status.isFailing || phase == .thinking else { return nil }
        return status
    }

    /// A live reply's phase, current action or completed step count, and elapsed time. `status`: what the agent's
    /// server reports (`agentStatus`), e.g. "Starting Codex… · the first reply takes longer · 14 s".
    static func liveLine(_ activity: ToolActivity?, since start: Date, lastText: Date? = nil, now: Date, status: HerdrTurnStatus? = nil) -> String {
        let elapsed = duration(now.timeIntervalSince(start))
        let phase = ChatActivityPhase.current(activity, lastText: lastText, now: now)
        if let status = agentStatus(status, phase: phase) {
            if status.isSendTransport { return status.line }
            let done = (activity?.total ?? 0) > 0 ? [steps(activity?.total ?? 0)] : []
            return ([status.line] + (status.note.map { [$0] } ?? []) + done + [elapsed]).joined(separator: " · ")
        }
        guard let activity, activity.total > 0 else { return "\(phase.label) · \(elapsed)" }
        if phase == .working, let step = activity.current {
            return "\(phase.label) · \(label(step.name)) · step \(activity.number(of: step)) · \(elapsed)"
        }
        return "\(phase.label) · \(steps(activity.total)) · \(elapsed)"
    }

    /// After the turn: "Worked for 4 m 52 s, 12 steps"; nil when the reply used no tools.
    static func summary(_ activity: ToolActivity?, since start: Date) -> String? {
        guard let activity, activity.total > 0 else { return nil }
        let end = activity.endedAt ?? activity.steps.compactMap(\.finishedAt).max() ?? start
        let began = min(start, activity.steps.first?.startedAt ?? start)
        return L10n.tr("Worked for %@, %@", duration(end.timeIntervalSince(began)), TurnPlan.stepsLabel(activity.total, locale: L10n.renderLocale))
    }

    /// While the standing bot says what it does, the chat only keeps count. It stays the same line when the work is done.
    static func runningLine(_ activity: ToolActivity?) -> String {
        guard let activity, activity.total > 0 else { return L10n.tr("Started") }
        return L10n.tr("%@ so far", TurnPlan.stepsLabel(activity.total, locale: L10n.renderLocale))
    }

    static func steps(_ count: Int) -> String { count == 1 ? "1 step" : "\(count) steps" }

    /// P29: the row opens whenever the reply has a step, streaming or not.
    static func canUnfold(_ activity: ToolActivity?) -> Bool { (activity?.total ?? 0) > 0 }

    /// P29: a streaming reply always has the row ("Thinking… · 12 s" before any step); a finished one only with steps.
    static func isRowShown(_ activity: ToolActivity?, streaming: Bool) -> Bool { streaming || canUnfold(activity) }

    /// P29: a step still open in a streaming reply runs (a spinner, no duration); after the turn none does.
    static func isRunning(_ step: ToolStep, streaming: Bool) -> Bool { streaming && step.isRunning }

    /// P29: the chevron's help, while streaming or after.
    static func toggleHelp(expanded: Bool, total: Int, streaming: Bool) -> String {
        if expanded { return "Hide steps" }
        if streaming { return total == 1 ? "Show the step so far" : "Show the steps so far" }
        return "Show what \(total == 1 ? "this step was" : "these steps were")"
    }

    /// The same phase as the chat footer, with a current tool's plain-language action and safe preview.
    static func sidebarLine(_ activity: ToolActivity?, lastText: Date?, now: Date, status: HerdrTurnStatus? = nil) -> String {
        let phase = ChatActivityPhase.current(activity, lastText: lastText, now: now)
        if let status = agentStatus(status, phase: phase) {
            if status.isFailing, let note = status.note { return "\(status.line) · \(note)" }
            return status.line
        }
        guard phase == .working, let step = activity?.current else { return phase.label }
        return "\(phase.label) · \(label(step.name))" + (step.preview.map { " · \($0)" } ?? "")
    }
}
