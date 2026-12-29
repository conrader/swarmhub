import SwiftUI

/// The one sentence the bot of an open chat says over the message box, by the Mac's rules (`ChatStanding.status`).
struct ChatStandLine: Equatable {
    /// Safety bound so a delivered task that never enters `working` or replies never stays stuck on "Waking up…".
    static let wakingTimeout: TimeInterval = 120

    let text: String
    /// It works, needs the person or is at a plan: the sentence stands in a bubble.
    let speaks: Bool
    /// Since when the running turn goes on, where the phone knows it.
    let since: Date?
    /// True while a delivered message waits for the bot to enter working/busy.
    var waking: Bool = false

    /// `helpersOnly`: the bot's own agent is at no turn; it counts as working for its helpers.
    static func make(name: String, place: ListPlace, sleeping: Bool, plan: TurnPlan? = nil, helpersOnly: Bool = false,
                     since: Date? = nil, waking: Bool = false, locale: String? = nil) -> ChatStandLine {
        let live = plan.flatMap { $0.isShownLive ? $0 : nil }
        let showWaking = place != .needsYou && place != .working && waking && live?.isWaiting != true
        let text: String
        if place != .needsYou, let live, live.isWaiting {
            text = live.waitingLabel(locale: locale)
        } else if place == .working, let intro = live?.intro, !intro.isEmpty {
            text = intro
        } else if showWaking {
            text = L10n.tr("Waking up…", locale: locale)
        } else {
            text = switch place {
            case .needsYou: L10n.tr("%@ waits for you", name, locale: locale)
            case .working: L10n.tr(helpersOnly ? "Its helpers are working" : "Working", locale: locale)
            case .finished, .resting, .sleeping:
                L10n.tr(sleeping ? "%@ is asleep and wakes when you write" : "%@ is ready", name, locale: locale)
            }
        }
        return ChatStandLine(text: text, speaks: place == .needsYou || place == .working || showWaking || live != nil,
                             since: place == .working && !helpersOnly ? since : nil,
                             waking: showWaking)
    }

    /// Resolves delivered-awaiting-turn state from server `task_statuses` (cross-client) with a zero-gap
    /// fallback on the latest delivered outgoing message line, bounded by `wakingTimeout`.
    static func isWakingUp(
        botID: String,
        place: ListPlace,
        stopping: Bool,
        taskStatuses: [Workspace.TaskStatus]?,
        lines: [ChatLine],
        now: Date = .now,
        timeout: TimeInterval = wakingTimeout
    ) -> Bool {
        guard place != .needsYou, place != .working, !stopping else { return false }
        let lastNonSystem = lines.last(where: { $0.role != .system })
        // If a reply is already rendered after the latest person message, never show "Waking up…" over it.
        if let last = lastNonSystem, last.role != .person { return false }
        let allBotStatuses = taskStatuses?.filter {
            $0.bot.caseInsensitiveCompare(botID) == .orderedSame
        } ?? []
        if let last = lastNonSystem, let journalID = last.journalID,
           let status = allBotStatuses.first(where: { $0.taskId == journalID }) {
            return !status.final && status.isWaking(at: now, timeout: timeout)
        }
        if allBotStatuses.contains(where: { !$0.final && $0.isWaking(at: now, timeout: timeout) }) {
            return true
        }
        guard let last = lastNonSystem,
              last.role == .person,
              !last.pending else { return false }
        if let delivery = last.delivery {
            guard delivery == .accepted else { return false }
        }
        guard last.atMs > 0 else { return false }
        let elapsedMs = now.timeIntervalSince1970 * 1000 - Double(last.atMs)
        return elapsedMs >= 0 && elapsedMs < timeout * 1000
    }

    /// The person's newest message while nothing has answered it. After a reply, and for work nobody asked for in this
    /// chat, the phone does not know when the turn began and shows no time.
    static func turnStart(in lines: [ChatLine]) -> Date? {
        guard let line = lines.last(where: { $0.role != .system }), line.role == .person, line.delivery?.isFailure != true, line.atMs > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(line.atMs) / 1000)
    }
}

/// The bot of this chat on the message box, small: what it does now, and since when (the Mac's `ChatBotStand`).
struct ChatBotStand: View {
    static let size: CGFloat = 26
    let bot: Bot
    let chat: MobileStore.Chat
    @Environment(MobileStore.self) private var store
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let activity = store.activity(of: bot)
        let place = store.listSnapshot.rowsByBot[bot.id]?.place
            ?? ListPlace.of(need: activity == .waiting, works: activity == .working, unread: false, sleeping: bot.sleeping)
        let inTurn = BotListModel.AgentIndex(workspace: store.workspace).liveAgent(of: bot)?.isInTurn == true
        let helpersOnly = !inTurn && store.helperRows(of: bot).contains(where: \.working)
        let plan = store.livePlan(of: bot.id)
        let stopping = store.stoppingBots.contains(bot.id)
        let initialWaking = ChatStandLine.isWakingUp(
            botID: bot.id, place: place, stopping: stopping,
            taskStatuses: store.workspace?.taskStatuses, lines: chat.lines
        )
        let since = ChatStandLine.turnStart(in: chat.lines)
        TimelineView(.periodic(from: .now, by: (place == .working || initialWaking) ? 1 : 60)) { context in
            let waking = ChatStandLine.isWakingUp(
                botID: bot.id, place: place, stopping: stopping,
                taskStatuses: store.workspace?.taskStatuses, lines: chat.lines, now: context.date
            )
            let line = ChatStandLine.make(name: bot.name, place: place, sleeping: bot.sleeping, plan: plan,
                                          helpersOnly: helpersOnly, since: since, waking: waking)
            HStack(alignment: .center, spacing: 8) {
                BotMark(botID: bot.id, avatar: store.avatar(of: bot), size: Self.size, working: activity != .idle || waking,
                        pose: .of(isWaiting: place == .needsYou, isWorking: place == .working || waking, isAsleep: place == .sleeping && !waking))
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    if line.waking {
                        if reduceMotion {
                            Image(systemName: "clock").font(.caption2).foregroundStyle(.secondary).accessibilityHidden(true)
                        } else {
                            ProgressView().controlSize(.mini).accessibilityHidden(true)
                        }
                    }
                    Text(verbatim: line.text).font(.caption).foregroundStyle(line.speaks ? .primary : .secondary)
                        .lineLimit(1).truncationMode(.tail)
                        .contentTransition(.opacity).animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: line.text)
                    if let since = line.since {
                        Text(verbatim: ElapsedText.short(context.date.timeIntervalSince(since)))
                            .font(.caption2.monospacedDigit()).foregroundStyle(.secondary).fixedSize()
                    }
                }
                .padding(.horizontal, line.speaks ? 9 : 0).padding(.vertical, line.speaks ? 3 : 0)
                .background {
                    if line.speaks {
                        UnevenRoundedRectangle(topLeadingRadius: 9, bottomLeadingRadius: 3, bottomTrailingRadius: 9, topTrailingRadius: 9, style: .continuous)
                            .fill(place == .needsYou ? AnyShapeStyle(Color.orange.opacity(0.18)) : AnyShapeStyle(HierarchicalShapeStyle.quaternary.opacity(0.65)))
                    }
                }
                Spacer(minLength: 0)
            }
        }
        .padding(.horizontal, 14).padding(.vertical, 3)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("chat.botStand")
    }
}
