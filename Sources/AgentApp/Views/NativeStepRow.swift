import SwiftUI

struct NativeStepRow: View {
    typealias Step = HerdrClient.ThreadActivity.Details.Step
    let step: Step
    let runtime: HerdrClient.ChildRuntime
    let command: String?
    let sessionWorking: Bool

    var body: some View {
        let running = sessionWorking && Self.isRunning(step.state)
        let parts = Self.parts(step, runtime: runtime, command: command, running: running)
        let style = Self.status(step.state)
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: style.0).font(.caption2).foregroundStyle(style.1)
                .frame(width: 14).help(step.state ?? "Status unavailable")
            HelperStepContent(label: parts.label, detail: parts.detail, start: step.startedMs, end: step.completedMs,
                              duration: step.durationMs, running: running)
        }.accessibilityElement(children: .combine)
            .accessibilityValue(step.state ?? "Status unavailable")
    }

    nonisolated private static let prefixTools: Set<String> = [
        "Bash", "Read", "Edit", "Write", "Grep", "Glob",
        "run_command", "run_shell_command", "exec_command", "shell_command", "local_shell",
        "apply_patch", "read_file", "write_file", "edit_file", "grep_search", "list_directory", "search_file_content"
    ]

    nonisolated static func parts(_ step: Step, runtime: HerdrClient.ChildRuntime, command: String?, running: Bool) -> (label: String, detail: String?) {
        let text = step.text
        let commandLabel = running ? "Running command" : "Command"
        if !text.isEmpty && (step.tool.map { HerdrBackend.toolName($0) == "bash" } == true || text == command) {
            return (commandLabel, text)
        }
        if runtime == .opencode, let split = text.range(of: " · ") {
            return (String(text[..<split.lowerBound]), String(text[split.upperBound...]))
        }
        if let space = text.firstIndex(of: " ") {
            let tool = String(text[..<space])
            if Self.prefixTools.contains(tool) {
                let normalized = HerdrBackend.toolName(tool)
                let label = normalized == "bash" ? commandLabel : ActivityCopy.label(normalized)
                return (label, String(text[text.index(after: space)...]))
            }
        }
        return (text, nil)
    }

    static func isRunning(_ state: String?) -> Bool {
        ["running", "working", "inprogress", "executing"].contains(state?.lowercased())
    }

    static func status(_ state: String?) -> (String, Color) {
        switch state?.lowercased() {
        case "finished", "completed", "success", "succeeded": ("checkmark.circle", AppColor.secondaryText)
        case "running", "working", "inprogress", "executing": ("circle.dotted", .accentColor)
        case "failed", "error", "declined": ("xmark.circle", AppColor.failure)
        case "cancelled", "canceled", "interrupted", "stopped": ("stop.circle", .secondary)
        default: ("circle", .secondary)
        }
    }
}

/// Keep short steps on one line like the preview. Long commands wrap beneath the label in a narrow chat.
struct HelperStepContent: View {
    let label: String
    let detail: String?
    let start: Int64?
    let end: Int64?
    var duration: Int64? = nil
    let running: Bool

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .firstTextBaseline, spacing: 6) { title; detailText }
                .fixedSize(horizontal: true, vertical: false)
            VStack(alignment: .leading, spacing: 2) { title; detailText }
        }
    }

    private var title: some View {
        HStack(spacing: 5) {
            Text(verbatim: label).font(.caption.weight(.medium)).textSelection(.enabled)
            HelperStepDuration(start: start, end: end, duration: duration, running: running)
        }
    }

    @ViewBuilder private var detailText: some View {
        if let detail, !detail.isEmpty {
            Text(verbatim: detail).font(.caption.monospaced()).foregroundStyle(.secondary).textSelection(.enabled)
        }
    }
}

/// A command can finish between polls, arrive without a start event, or outlive its last snapshot.
struct HelperStepDuration: View {
    let start: Int64?
    let end: Int64?
    var duration: Int64? = nil
    let running: Bool

    nonisolated static func milliseconds(start: Int64?, end: Int64?, duration: Int64?, now: Int64?) -> Int64? {
        if let duration, duration >= 0 { return duration }
        guard let start, start > 0, let stop = end ?? now, stop >= start else { return nil }
        return stop - start
    }

    var body: some View {
        if running, let start, start > 0, end == nil, duration == nil {
            LiveDurationText(
                font: .monospacedDigitSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular),
                alignment: .left
            ) { now in
                guard let ms = Self.milliseconds(start: start, end: end, duration: duration, now: Int64(now.timeIntervalSince1970 * 1000)) else { return nil }
                return "· " + ActivityCopy.duration(Double(ms) / 1000, compact: true)
            }.help(HoverHelp.stepTime(running: true))
        } else {
            caption(now: nil)
        }
    }

    @ViewBuilder private func caption(now: Int64?) -> some View {
        if let ms = Self.milliseconds(start: start, end: end, duration: duration, now: now) {
            Text("· " + ActivityCopy.duration(Double(ms) / 1000, compact: true))
                .font(.caption).monospacedDigit().foregroundStyle(.secondary)
                .help(HoverHelp.stepTime(running: false))
        }
    }
}
