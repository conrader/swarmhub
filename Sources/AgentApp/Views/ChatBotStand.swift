import SwiftUI

/// The bot of this chat, standing on the message box. While it works or needs the person it speaks: one sentence in its
/// own colour, and since when. It looks down while the
/// person writes, over to the list when another bot needs them, and at the pointer while that moves.
struct ChatBotStand: View {
    static let size: CGFloat = 54
    let store: AppStore
    @ObservedObject var bot: Bot
    let typing: Bool
    @Environment(\.activityNow) private var fixedNow
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.chatIsLow) private var low
    @State private var gaze = StandGaze()

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    private var content: some View {
        let box = store.herdrPolling.botBox(for: bot.id)
        let _ = (box.presenceRevision, box.helpersRevision)
        let chat = SidebarChat.bot(bot), works = store.isWorking(bot), sleeping = store.isSleeping(bot)
        let needsYou = store.need(of: chat) != nil
        let other = store.bots.contains { $0 !== bot && !$0.isHidden && store.herdrPrompts[$0.id] != nil }
        gaze.follows = PointerFollow.follows(AvatarPose.of(isWaiting: needsYou, isWorking: works, isAsleep: sleeping && !typing), typing: typing)
        return HStack(alignment: .bottom, spacing: 14) {
            BotAvatar(bot: bot, size: Self.size, motion: .focus, isWorking: works, probe: "stand",
                      facing: typing ? .down : other ? .left : .right, isWaiting: needsYou, isSelected: true, isAsleep: sleeping && !typing, gazeTarget: gaze.target)
                .background(StandGazeAnchor(gaze: gaze))
                .background(alignment: .bottom) {
                    Ellipse().fill(Color.black.opacity(0.18)).frame(width: 36, height: 4).blur(radius: 1.2).offset(y: -1).accessibilityHidden(true)
                }
            SidebarTicking { tick in
                let now = fixedNow ?? tick, facts = store.facts(for: chat, draft: "", now: now)
                let plan = box.livePlan ?? TurnPlan(box.liveSteps)
                let line = ChatStanding(facts).status(of: bot.name, sleeping: sleeping, plan: plan, lineMatters: facts.workingLineMatters)
                let speaks = works || needsYou || plan?.isShownLive == true
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(verbatim: line).font(.system(size: speaks ? 13 : 12)).foregroundStyle(speaks ? AppColor.text : AppColor.secondaryText)
                        .lineLimit(speaks && !low ? 2 : 1).truncationMode(.tail)
                        .contentTransition(.opacity).animation(Motion.fade.reduced(reduceMotion), value: line).help(line)
                    if works, let since = facts.workingSince {
                        Text(verbatim: ActivityCopy.duration(now.timeIntervalSince(since))).font(.system(size: 11).monospacedDigit())
                            .foregroundStyle(AppColor.secondaryText).fixedSize()
                    }
                }
                .padding(.horizontal, speaks ? 12 : 0).padding(.vertical, speaks ? 7 : 0)
                .background {
                    if speaks {
                        UnevenRoundedRectangle(topLeadingRadius: 13, bottomLeadingRadius: 4, bottomTrailingRadius: 13, topTrailingRadius: 13, style: .continuous)
                            .fill(bot.colours.words)
                            .transition(reduceMotion ? AnyTransition.opacity : .scale(scale: 0.85, anchor: .bottomLeading).combined(with: .opacity))
                    }
                }
                .animation(Motion.settle.reduced(reduceMotion), value: speaks)
            }.padding(.bottom, 12)
            Spacer(minLength: 0)
        }
        // The message box keeps ten points free above itself; the feet go down to its edge.
        .frame(height: Self.size + 2, alignment: .bottom).offset(y: 12).padding(.leading, 18).padding(.trailing, 12)
        .accessibilityElement(children: .combine).accessibilityIdentifier("chat.botStand")
    }
}
