import SwiftUI

/// The one sentence the bot of an open chat says over the message box, by the Mac's rules (`ChatStanding.status`).
struct ChatStandLine: Equatable {
    let text: String
    /// It works, needs the person or is at a plan: the sentence stands in a bubble.
    let speaks: Bool
    /// Since when the running turn goes on, where the phone knows it.
    let since: Date?

    /// `helpersOnly`: the bot's own agent is at no turn; it counts as working for its helpers.
    static func make(name: String, place: ListPlace, sleeping: Bool, plan: TurnPlan? = nil, helpersOnly: Bool = false,
                     since: Date? = nil, locale: String? = nil) -> ChatStandLine {
        let live = plan.flatMap { $0.isShownLive ? $0 : nil }
        let text: String
        if place != .needsYou, let live, live.isWaiting {
            text = live.waitingLabel(locale: locale)
        } else if place == .working, let intro = live?.intro, !intro.isEmpty {
            text = intro
        } else {
            text = switch place {
            case .needsYou: L10n.tr("%@ waits for you", name, locale: locale)
            case .working: L10n.tr(helpersOnly ? "Its helpers are working" : "Working", locale: locale)
            case .finished, .resting, .sleeping:
                L10n.tr(sleeping ? "%@ is asleep and wakes when you write" : "%@ is ready", name, locale: locale)
            }
        }
        return ChatStandLine(text: text, speaks: place == .needsYou || place == .working || live != nil,
                             since: place == .working && !helpersOnly ? since : nil)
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
        let line = ChatStandLine.make(name: bot.name, place: place, sleeping: bot.sleeping, plan: store.livePlan(of: bot.id),
                                      helpersOnly: !inTurn && store.helperRows(of: bot).contains(where: \.working),
                                      since: ChatStandLine.turnStart(in: chat.lines))
        HStack(alignment: .center, spacing: 8) {
            BotMark(botID: bot.id, avatar: store.avatar(of: bot), size: Self.size, working: activity != .idle,
                    pose: .of(isWaiting: place == .needsYou, isWorking: place == .working, isAsleep: place == .sleeping))
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: line.text).font(.caption).foregroundStyle(line.speaks ? .primary : .secondary)
                    .lineLimit(1).truncationMode(.tail)
                    .contentTransition(.opacity).animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: line.text)
                if let since = line.since {
                    TimelineView(.periodic(from: .now, by: 1)) { context in
                        Text(verbatim: ElapsedText.short(context.date.timeIntervalSince(since)))
                            .font(.caption2.monospacedDigit()).foregroundStyle(.secondary).fixedSize()
                    }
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
        .padding(.horizontal, 14).padding(.vertical, 3)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("chat.botStand")
    }
}
