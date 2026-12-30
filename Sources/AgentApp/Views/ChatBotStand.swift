import SwiftUI

/// The bot of this chat, standing on the message box. While it works or needs the person it speaks: one sentence in its
/// own colour, and since when. It looks down while the
/// person writes, over to the list when another bot needs them, and at the pointer while that moves.
struct ChatBotStand: View {
    static let size: CGFloat = 26
    /// All the room the stand adds above the message box.
    static let height = size + 2
    /// The message box keeps ten points free above itself; the feet go down to its edge. What that leaves free at the
    /// top is the room for a hop.
    static let drop: CGFloat = 11
    let store: AppStore
    @ObservedObject var bot: Bot
    let typing: Bool
    @Environment(\.activityNow) private var fixedNow
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var gaze = StandGaze()

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    private var content: some View {
        let box = store.herdrPolling.botBox(for: bot.id)
        let _ = (box.presenceRevision, box.helpersRevision)
        let chat = SidebarChat.bot(bot), works = store.isWorking(bot), sleeping = store.isSleeping(bot)
        let needsYou = store.need(of: chat) != nil
        let other = store.bots.contains { $0 !== bot && !$0.isHidden && store.herdrPrompts[$0.id] != nil }
        gaze.follows = PointerFollow.follows(AvatarPose.of(isWaiting: needsYou, isWorking: works, isAsleep: sleeping && !typing), typing: typing)
        return HStack(alignment: .bottom, spacing: 9) {
            BotAvatar(bot: bot, size: Self.size, motion: .focus, isWorking: works, probe: "stand",
                      facing: typing ? .down : other ? .left : .right, isWaiting: needsYou, isSelected: true, isAsleep: sleeping && !typing, gazeTarget: gaze.target)
                .background(StandGazeAnchor(gaze: gaze))
                .background(alignment: .bottom) {
                    Ellipse().fill(Color.black.opacity(0.18)).frame(width: 18, height: 2).blur(radius: 0.6).offset(y: -0.5).accessibilityHidden(true)
                }
            SidebarTicking { tick in
                let now = fixedNow ?? tick, facts = store.facts(for: chat, draft: "", now: now)
                let plan = box.livePlan ?? TurnPlan(box.liveSteps)
                let waking = !works && !needsYou && store.isWakingUp(bot, now: now)
                let queued = !works && !needsYou && !waking && store.isDeliveryPending(bot)
                let atMessage = !works && !needsYou && !waking && !queued && store.isAtNewestMessage(bot)
                let standing = ChatStanding(facts)
                let line = standing.status(of: bot.name, sleeping: sleeping, plan: plan, lineMatters: facts.workingLineMatters, waking: waking, queued: queued,
                                           atMessage: atMessage)
                let speaks = works || needsYou || waking || queued || atMessage || plan?.isShownLive == true
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    if waking || queued || atMessage, !works, !needsYou, plan?.isWaiting != true {
                        if queued || reduceMotion {
                            Image(systemName: "clock").font(.system(size: 10)).foregroundStyle(AppColor.secondaryText).accessibilityHidden(true)
                        } else {
                            ProgressView().controlSize(.mini).accessibilityHidden(true)
                        }
                    }
                    // One line, so that the stand keeps its height; the whole sentence is in the tooltip.
                    Text(verbatim: line).font(.system(size: 12)).foregroundStyle(speaks ? AppColor.text : AppColor.secondaryText)
                        .lineLimit(1).truncationMode(.tail)
                        .contentTransition(.opacity).animation(Motion.fade.reduced(reduceMotion), value: line)
                        .help(HoverHelp.standing(line, place: standing.place, sentence: standing.sentence, waking: waking && line == L10n.tr("Waking up…"),
                                                  queued: queued && line == L10n.tr("Message queued…")))
                    if works, let since = facts.workingSince {
                        Text(verbatim: ActivityCopy.duration(now.timeIntervalSince(since))).font(.system(size: 11).monospacedDigit())
                            .foregroundStyle(AppColor.secondaryText).fixedSize()
                            .help(HoverHelp.chatTime(.working, moment: since.hoverMoment))
                    }
                }
                .padding(.horizontal, speaks ? 9 : 0).padding(.vertical, speaks ? 3 : 0)
                .background {
                    if speaks {
                        UnevenRoundedRectangle(topLeadingRadius: 9, bottomLeadingRadius: 3, bottomTrailingRadius: 9, topTrailingRadius: 9, style: .continuous)
                            .fill(bot.colours.words)
                            .transition(reduceMotion ? AnyTransition.opacity : .scale(scale: 0.85, anchor: .bottomLeading).combined(with: .opacity))
                    }
                }
                .animation(Motion.settle.reduced(reduceMotion), value: speaks)
            }.padding(.bottom, 5)
            Spacer(minLength: 0)
        }
        .frame(height: Self.height, alignment: .bottom).offset(y: Self.drop).padding(.leading, 18).padding(.trailing, 12)
        .accessibilityElement(children: .combine).accessibilityIdentifier("chat.botStand")
    }
}
