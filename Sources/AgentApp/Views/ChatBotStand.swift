import SwiftUI

/// The bot of this chat, standing on the message box, with one sentence about what it does. It looks down while the
/// person writes, and over to the list when another bot needs them.
struct ChatBotStand: View {
    static let size: CGFloat = 54
    let store: AppStore
    @ObservedObject var bot: Bot
    let typing: Bool
    @Environment(\.activityNow) private var fixedNow
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    private var content: some View {
        let box = store.herdrPolling.botBox(for: bot.id)
        let _ = (box.presenceRevision, box.helpersRevision)
        let chat = SidebarChat.bot(bot), works = store.isWorking(bot), sleeping = store.isSleeping(bot)
        let needsYou = store.need(of: chat) != nil
        let other = store.bots.contains { $0 !== bot && !$0.isHidden && store.herdrPrompts[$0.id] != nil }
        return HStack(alignment: .bottom, spacing: 14) {
            BotAvatar(bot: bot, size: Self.size, motion: .focus, isWorking: works, probe: "stand",
                      facing: typing ? .down : other ? .left : .right, isWaiting: needsYou, isSelected: true, isAsleep: sleeping && !typing)
                .background(alignment: .bottom) {
                    Ellipse().fill(Color.black.opacity(0.18)).frame(width: 34, height: 5).blur(radius: 1.5).offset(y: 3).accessibilityHidden(true)
                }
            SidebarTicking { tick in
                let line = ChatStanding(store.facts(for: chat, draft: "", now: fixedNow ?? tick)).status(of: bot.name, sleeping: sleeping)
                Text(verbatim: line).font(.system(size: 12)).foregroundStyle(AppColor.secondaryText).lineLimit(1).truncationMode(.tail)
                    .contentTransition(.opacity).animation(Motion.fade.reduced(reduceMotion), value: line).help(line)
            }.padding(.bottom, 13)
            Spacer(minLength: 0)
        }
        .frame(height: Self.size + 4, alignment: .bottom).padding(.leading, 18).padding(.trailing, 12)
        .accessibilityElement(children: .combine).accessibilityIdentifier("chat.botStand")
    }
}
