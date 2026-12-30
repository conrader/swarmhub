import SwiftUI

private struct ActivityNowKey: EnvironmentKey { static let defaultValue: Date? = nil }

extension EnvironmentValues {
    /// The time the live phase (Thinking, Typing, Working) is read at; nil in the app (the clock, refreshed every
    /// second). Tests fix it, so a slow render on a loaded Mac cannot outlast the Typing pause.
    var activityNow: Date? {
        get { self[ActivityNowKey.self] }
        set { self[ActivityNowKey.self] = newValue }
    }
}

/// P27 D9, P29: what a reply did, one row for the whole turn. While it streams: its Thinking, Typing or Working phase,
/// e.g. "Working… · Running a command · step 3 · 1 m 12 s" (refreshed every second); after it: "12 steps · 4 m 52 s".
/// A Herdr turn says what it is really waiting for where the phase alone would say "Thinking…" (`HerdrTurnStatus`):
/// "Starting Codex… · the first reply takes longer · 14 s", "Codex is working… · 8 s", or that the agent waits for
/// the person in its terminal.
/// A chevron opens the steps whenever there is one, streaming or not, and one view for both states keeps the row open
/// when the turn ends.
struct ActivityRow: View {
    @Environment(\.activityNow) private var fixedNow
    @Environment(\.botSaysItsWork) private var botSaysItsWork
    @ObservedObject private var visibility = AppVisibility.shared
    @ObservedObject var message: ChatMessage
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var expanded: Bool
    /// The burst of steps this row shows (nil = every step), whether it carries the live line while the reply streams,
    /// and a header-only live line after the reply's last text.
    let range: Range<Int>?; let live: Bool; let headerOnly: Bool
    init(message: ChatMessage, expanded: Bool = false, range: Range<Int>? = nil, live: Bool = true, headerOnly: Bool = false) {
        self.message = message; _expanded = State(initialValue: expanded); self.range = range; self.live = live; self.headerOnly = headerOnly
    }

    var showsRunSummary: Bool {
        guard message.turnState == .finished, !message.isStreaming, !headerOnly else { return false }
        return range == nil || range?.upperBound == message.activity?.steps.count
    }

    private var streaming: Bool { message.isStreaming && live }
    private var reconnects: Bool { message.metadata[TurnKey.reconnecting] != nil }
    /// The steps this row lists.
    private var shown: ToolActivity? {
        if headerOnly { return nil }
        guard let range, let activity = message.activity else { return message.activity }
        return activity.burst(range)
    }

    var body: some View {
        if headerOnly ? message.isStreaming && (!botSaysItsWork || reconnects) : range != nil || ActivityCopy.isRowShown(message.activity, streaming: message.isStreaming) {
            VStack(alignment: .leading, spacing: 0) {
                if streaming, !botSaysItsWork || reconnects {
                    if let fixedNow {
                        header(now: fixedNow)
                    } else {
                        TimelineView(.periodic(from: Date(timeIntervalSinceReferenceDate: 0), by: LiveTick.interval(inFront: visibility.anyWindowShown))) { context in
                            header(now: context.date)
                        }
                    }
                } else {
                    header(now: fixedNow ?? .now)
                }
                if expanded, let activity = message.activity, let shown, ActivityCopy.canUnfold(shown) {
                    Rectangle().fill(AppColor.separator.opacity(0.65)).frame(height: 0.5)
                    VStack(alignment: .leading, spacing: 5) {
                        if (range?.lowerBound ?? 0) == 0, activity.total > activity.steps.count { Text("Earlier \(activity.total - activity.steps.count) steps not kept").font(.caption2).foregroundStyle(AppColor.secondaryText) }
                        ForEach(Array(shown.steps.enumerated()), id: \.offset) { _, step in
                            StepLine(step: step, number: activity.number(of: step), running: ActivityCopy.isRunning(step, streaming: message.isStreaming))
                        }
                        if showsRunSummary, let summary = message.runSummary {
                            Text(summary.line).font(.caption).foregroundStyle(.secondary)
                        }
                    }.padding(.leading, 14).padding(.vertical, 6)
                }
            }
        }
    }

    @ViewBuilder private func header(now: Date) -> some View {
        if ActivityCopy.canUnfold(shown) {
            Button { withAnimation(reduceMotion ? nil : .easeOut(duration: 0.15)) { expanded.toggle() } } label: {
                HStack(spacing: 5) {
                    Image(systemName: "chevron.right")
                        .font(.system(size: 9, weight: .semibold))
                        .rotationEffect(.degrees(expanded ? 90 : 0))
                        .frame(width: 10)
                        .accessibilityHidden(true)
                    status(now: now)
                }
                .font(.caption).foregroundStyle(AppColor.secondaryText)
                .lineLimit(1)
                .frame(maxWidth: .infinity, minHeight: 24, alignment: .leading)
                .contentShape(Rectangle())
            }.buttonStyle(.plain)
            .accessibilityValue(expanded ? "Expanded" : "Collapsed")
            .help(ActivityCopy.toggleHelp(expanded: expanded, total: shown?.total ?? 0, streaming: streaming))
        } else {
            HStack(spacing: 5) { status(now: now) }
                .font(.caption).foregroundStyle(AppColor.secondaryText)
                .lineLimit(1).frame(minHeight: 22)
        }
    }

    @ViewBuilder private func status(now: Date) -> some View {
        let activity = message.activity
        if streaming, reconnects {
            // uxfix1: a dropped connection is this small state, never an alert.
            ProgressView().controlSize(.mini)
            Text(TurnErrorCopy.reconnecting).accessibilityIdentifier("reply.reconnecting")
        } else if streaming, botSaysItsWork {
            // Nothing turns or counts beside the text being read.
            Text(ActivityCopy.runningLine(shown)).monospacedDigit().layoutPriority(1).accessibilityIdentifier("reply.status")
        } else if streaming {
            // What the agent's server says the turn is waiting for: starting, working, or waiting for the person.
            let reported = message.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:))
            let phase = ChatActivityPhase.current(activity, lastText: message.lastTextAt, now: now)
            let said = ActivityCopy.agentStatus(reported, phase: phase)
            if said?.needsPerson == true {
                Image(systemName: "terminal").foregroundStyle(.secondary).accessibilityHidden(true)
            } else if said?.isFailing == true {
                Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(AppColor.caution).accessibilityHidden(true)
            } else { ProgressView().controlSize(.mini) }
            let acceptedAt = message.metadata[TurnKey.acceptedAt].flatMap(TimeInterval.init).map(Date.init(timeIntervalSinceReferenceDate:))
            Text(ActivityCopy.liveLine(activity, since: acceptedAt ?? message.createdAt, lastText: message.lastTextAt, now: now, status: reported)).monospacedDigit().layoutPriority(1)
                .accessibilityIdentifier("reply.status")
        } else if let shown, let summary = ActivityCopy.summary(shown, since: range == nil ? message.createdAt : shown.steps.first?.startedAt ?? message.createdAt) {
            Text(summary).monospacedDigit().layoutPriority(1)
            if shown.steps.contains(where: \.failed) { Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(AppColor.caution) }
        }
    }
}

private struct StepLine: View {
    let step: ToolStep; let number: Int; let running: Bool
    var body: some View { line }
    private var line: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text("\(number)").font(.caption2).foregroundStyle(AppColor.secondaryText).frame(minWidth: 16, alignment: .trailing).monospacedDigit()
            if running {
                ProgressView().controlSize(.mini).frame(width: 12.5, height: 11).alignmentGuide(.firstTextBaseline) { $0[.bottom] - 1 }
            } else {
                Image(systemName: step.failed ? "xmark.circle.fill" : "checkmark.circle").font(.caption2).foregroundStyle(step.failed ? AppColor.failure : AppColor.secondaryText)
            }
            Text(ActivityCopy.label(step.name)).font(.caption).help(step.name)
            if let preview = step.preview {
                Text(verbatim: preview).font(.caption.monospaced()).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            }
            if !running, let end = step.finishedAt { Text(ActivityCopy.duration(end.timeIntervalSince(step.startedAt))).font(.caption2).foregroundStyle(AppColor.secondaryText).monospacedDigit().help(HoverHelp.stepTime(running: false)) }
        }
    }
}
