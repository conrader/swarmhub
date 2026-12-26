import AppKit
@preconcurrency import BotAvatarsKit
import SwiftUI

/// A bot's avatar wherever it appears. A mark (Grok's words) has no circle, disc, ring or shadow and is never clipped
/// (hops overshoot); a classic avatar keeps them. `motion` picks the context; the parent passes `isWorking`
/// (`AppStore.isWorking`) and, for list rows, `isHovered`. `probe` names the place for `--ui-smoke`.
struct BotAvatar: View {
    @Environment(\.storeRelay) private var envRelay
    let bot: Bot; var size: CGFloat = 38; var motion: AvatarMotionContext = .still
    var isWorking = false; var isHovered = false; var probe: String? = nil
    var facing: AvatarFacing = .sidebar; var isWaiting = false
    var isSelected = false
    /// No running session: eyes shut until the pointer is on it.
    var isAsleep = false
    /// A running helper: the avatar moves as working. No badge marks it (the terminal stays in the chat header and Details).
    var hasActiveCodingAgent = false
    /// The bot that holds its server's Browser Box (`AppStore.isBrowserBot`): a globe in the bottom-left corner.
    var isBrowserBot = false
    var mainBotLabel: String? = nil
    /// What the eyes follow while the avatar is alive (the bot on the message box follows the pointer).
    var gazeTarget: BotAvatarGazeTarget? = nil
    var body: some View {
        if let envRelay, envRelay.bot === bot {
            PooledObservedBotAvatar(relay: envRelay, bot: bot, size: size, motion: motion, isWorking: isWorking, isHovered: isHovered, probe: probe,
                                    facing: facing, isWaiting: isWaiting, isSelected: isSelected, isAsleep: isAsleep, hasActiveCodingAgent: hasActiveCodingAgent,
                                    isBrowserBot: isBrowserBot, mainBotLabel: mainBotLabel, gazeTarget: gazeTarget)
        } else {
            StandaloneObservedBotAvatar(bot: bot, size: size, motion: motion, isWorking: isWorking, isHovered: isHovered, probe: probe,
                                        facing: facing, isWaiting: isWaiting, isSelected: isSelected, isAsleep: isAsleep, hasActiveCodingAgent: hasActiveCodingAgent,
                                        isBrowserBot: isBrowserBot, mainBotLabel: mainBotLabel, gazeTarget: gazeTarget)
        }
    }

    /// What the bottom-left corner shows: only the browser bot's globe. A running helper no longer puts a terminal there.
    nonisolated static func cornerBadge(isBrowserBot: Bool, hasActiveCodingAgent: Bool) -> AvatarCornerBadge? {
        isBrowserBot ? .browser : nil
    }
}

private struct PooledObservedBotAvatar: View {
    @ObservedObject var relay: StoreRelay
    let bot: Bot
    let size: CGFloat; let motion: AvatarMotionContext; let isWorking: Bool; let isHovered: Bool
    let probe: String?; let facing: AvatarFacing; let isWaiting: Bool; let isSelected: Bool; let isAsleep: Bool
    let hasActiveCodingAgent: Bool; let isBrowserBot: Bool; let mainBotLabel: String?; let gazeTarget: BotAvatarGazeTarget?

    var body: some View {
        let _ = relay
        BotAvatarBody(bot: bot, look: bot.avatarLook, accentColor: bot.accentColor, size: size, motion: motion, isWorking: isWorking, isHovered: isHovered, probe: probe,
                      facing: facing, isWaiting: isWaiting, isSelected: isSelected, isAsleep: isAsleep, hasActiveCodingAgent: hasActiveCodingAgent,
                      isBrowserBot: isBrowserBot, mainBotLabel: mainBotLabel, gazeTarget: gazeTarget)
    }
}

private struct StandaloneObservedBotAvatar: View {
    @ObservedObject var bot: Bot
    let size: CGFloat; let motion: AvatarMotionContext; let isWorking: Bool; let isHovered: Bool
    let probe: String?; let facing: AvatarFacing; let isWaiting: Bool; let isSelected: Bool; let isAsleep: Bool
    let hasActiveCodingAgent: Bool; let isBrowserBot: Bool; let mainBotLabel: String?; let gazeTarget: BotAvatarGazeTarget?

    var body: some View {
        BotAvatarBody(bot: bot, look: bot.avatarLook, accentColor: bot.accentColor, size: size, motion: motion, isWorking: isWorking, isHovered: isHovered, probe: probe,
                      facing: facing, isWaiting: isWaiting, isSelected: isSelected, isAsleep: isAsleep, hasActiveCodingAgent: hasActiveCodingAgent,
                      isBrowserBot: isBrowserBot, mainBotLabel: mainBotLabel, gazeTarget: gazeTarget)
    }
}

private struct BotAvatarBody: View {
    let bot: Bot
    let look: AvatarLook
    let accentColor: String?
    let size: CGFloat; let motion: AvatarMotionContext; let isWorking: Bool; let isHovered: Bool
    let probe: String?; let facing: AvatarFacing; let isWaiting: Bool; let isSelected: Bool; let isAsleep: Bool
    let hasActiveCodingAgent: Bool; let isBrowserBot: Bool; let mainBotLabel: String?; let gazeTarget: BotAvatarGazeTarget?
    @ObservedObject private var settings = AvatarMotionSettings.shared
    @ObservedObject private var activity = AvatarActivity.shared
    @ObservedObject private var reactions = AvatarReactions.shared
    @State private var isCelebrating = false
    /// Steps already finished when this view began to show the bot: they never hop again.
    @State private var seen: (bot: UUID, steps: Int)?
    /// Hops that come from the state itself: two when the bot begins to need the person, one with a turn at the end.
    @State private var ownHops = 0
    @State private var waited: Bool?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var mode: AvatarMotionMode {
        AvatarMotion.mode(look: look, context: motion, isWorking: isWorking || hasActiveCodingAgent, isHovered: isHovered,
                          reduceMotion: reduceMotion, preference: settings.effective, isWaiting: isWaiting, isCelebrating: isCelebrating,
                          isAsleep: isAsleep, canIdle: activity.canIdle)
    }

    private var pose: AvatarPose {
        AvatarPose.of(isWaiting: isWaiting, isWorking: isWorking || hasActiveCodingAgent, isAsleep: isAsleep && !isHovered)
    }

    var body: some View {
        let look = look, mode = mode
        let finished = reactions.steps(of: bot.id).finished
        let hops = seen.map { $0.bot == bot.id ? finished - $0.steps + ownHops : 0 } ?? 0
        Group {
            switch look {
            case .mark(let shape, let colour):
                AvatarMarkView(shape: shape, colour: colour, size: size, mode: mode, seed: bot.avatarSeed,
                               facing: facing, context: motion, calm: settings.effective == .calm, isSelected: isSelected, fillHex: bot.sampleAvatarHex(for: colour), pose: pose, hops: hops, gazeTarget: gazeTarget)
            case .classic(let name):
                AvatarImage(name: name)
                    .modifier(ClassicAvatarFrame(size: size, accent: AvatarLook.accent(accentColor), raised: AppColor.raised, separator: AppColor.separator))
            }
        }
        .overlay(alignment: .bottomLeading) {
            if BotAvatar.cornerBadge(isBrowserBot: isBrowserBot, hasActiveCodingAgent: hasActiveCodingAgent) == .browser {
                BrowserBotBadge(avatarSize: size)
                    .offset(x: -1, y: 1).allowsHitTesting(false)
                    .accessibilityIdentifier("avatar.browserBot")
            }
        }
        .overlay(alignment: .topLeading) {
            if let mainBotLabel {
                HerdrMainBotStar(label: mainBotLabel, size: min(14, max(10, size * 0.25)))
                    .padding(2).background(AppColor.raised, in: Circle())
                    .accessibilityIdentifier("avatar.mainBotStar")
            }
        }
        .onAppear { seen = (bot.id, finished); report(look, mode) }
        .task(id: isWaiting) {
            // Two hops on arrival, then still. A bot that already waited when it came on screen stays still.
            guard isWaiting, seen?.bot == bot.id, waited == false else { waited = isWaiting; return }
            waited = true
            ownHops += 1
            do { try await Task.sleep(for: .seconds(1)) } catch { return }
            ownHops += 1
        }
        .onChange(of: mode) { _, next in report(look, next) }
        .onChange(of: look) { _, next in report(next, mode) }
        .onChange(of: facing) { _, _ in report(look, mode) }
        .onChange(of: settings.effective) { _, _ in report(look, mode) }
        .onChange(of: isSelected) { _, _ in report(look, mode) }
        .task(id: "\(bot.id)|\(reactions.completions[bot.id]?.timeIntervalSinceReferenceDate ?? 0)") {
            isCelebrating = false
            guard motion != .still, let completed = reactions.completions[bot.id] else { return }
            let remaining = AvatarReactions.celebrationDuration - Date.now.timeIntervalSince(completed)
            guard remaining > 0 else { return }
            isCelebrating = true; ownHops += 1
            do { try await Task.sleep(for: .seconds(remaining)) } catch { return }
            isCelebrating = false
        }
        .onChange(of: bot.id) { old, _ in
            // The same view now shows another bot (ChatView keeps its identity across selections): drop the old fact.
            if let probe { UISmokeProbe.avatarFacts.removeValue(forKey: "\(probe)|\(old)") }
            seen = (bot.id, finished); ownHops = 0; waited = nil
            report(look, mode)
        }
        .onDisappear { if let probe { UISmokeProbe.avatarFacts.removeValue(forKey: "\(probe)|\(bot.id)") } }
    }

    private func report(_ look: AvatarLook, _ mode: AvatarMotionMode) {
        guard let probe else { return }
        UISmokeProbe.avatarFacts["\(probe)|\(bot.id)"] = AvatarFacts.facts(bot: bot, look: look, mode: mode, size: size, place: probe,
                                                                        facing: facing, context: motion, calm: settings.effective == .calm, isSelected: isSelected)
    }
}

/// Up to four member marks with no disc (Grok's arrangement is unobserved): one at full size, two on the diagonal at
/// 0.68, three or four in a 2×2 grid at 0.5, each with a thin halo in the row's background colour where they overlap.
/// Every member idles independently; the answering member reacts to work and approvals.
struct GroupAvatarStack: View {
    @EnvironmentObject private var store: AppStore
    let group: GroupChat; let members: [Bot]; var size: CGFloat = 28; var isHovered = false
    var halo: Color = AppColor.sidebar; var probe: String? = nil; var facing: AvatarFacing = .right
    var isSelected = false

    var body: some View {
        let shown = Array(members.prefix(4))
        let scale: CGFloat = shown.count <= 1 ? 1 : shown.count == 2 ? 0.68 : 0.5
        let small = size * scale
        ZStack(alignment: .topLeading) {
            if shown.isEmpty { Circle().fill(AppColor.raised).overlay(Image(systemName: "person.3").font(.system(size: size * 0.35))) }
            ForEach(Array(shown.enumerated()), id: \.element.id) { index, bot in
                BotAvatar(bot: bot, size: small, motion: .list, isWorking: store.isWorking(bot, in: group), isHovered: isHovered,
                          probe: probe.map { "\($0)#\(index)" }, facing: facing, isSelected: isSelected)
                    .shadow(color: shown.count > 1 ? halo : .clear, radius: 0.6).shadow(color: shown.count > 1 ? halo : .clear, radius: 0.6)
                    .offset(offset(index, count: shown.count, small: small))
            }
        }.frame(width: size, height: size, alignment: .topLeading)
    }

    private func offset(_ index: Int, count: Int, small: CGFloat) -> CGSize {
        if count == 2 { return index == 0 ? .zero : CGSize(width: size - small, height: size - small) }
        return CGSize(width: index.isMultiple(of: 2) ? 0 : size - small, height: index < 2 ? 0 : size - small)
    }
}

extension AppStore {
    /// The bot is answering in chat or has ongoing coding work.
    func isWorking(_ bot: Bot) -> Bool { isAnswering(bot) || hasActiveCodingAgent(bot) }
    /// The bot is answering right now, in any conversation. The smoke runner can simulate an active reply.
    func isAnswering(_ bot: Bot) -> Bool { UISmokeProbe.forcedWorking == bot.id || runningTurns.values.contains { $0.botID == bot.id && !$0.stopping } }
    /// The bot is answering in this group.
    func isWorking(_ bot: Bot, in group: GroupChat) -> Bool {
        UISmokeProbe.forcedWorking == bot.id || turn(in: group).map { $0.botID == bot.id && !$0.stopping } == true
    }

}

/// A mark that belongs to no bot yet (the Grok import preview): showcase context, idling gently by default.
struct ShowcaseMark: View {
    let mark: AvatarMark; let seed: String; var size: CGFloat = 30
    @ObservedObject private var settings = AvatarMotionSettings.shared
    @ObservedObject private var activity = AvatarActivity.shared
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let resolved = AvatarMotion.resolve(context: .showcase, isWorking: false, isHovered: false, reduceMotion: reduceMotion, preference: settings.effective)
        if case .mark(let shape, let colour) = AvatarLook.resolve(mark: mark, classic: .faceCoral, seed: seed) {
            AvatarMarkView(shape: shape, colour: colour, size: size, mode: activity.canIdle ? resolved : .still, seed: seed,
                           facing: .right, context: .showcase, calm: settings.effective == .calm)
        }
    }
}

/// An empty chat's welcome. The bot itself stands on the message box; only an archive, which has none, shows it here.
struct ChatWelcome: View {
    let bot: Bot
    var body: some View {
        BotStoreAware(bot: bot) { relay in
            let store = relay.store
            VStack(spacing: 10) {
                if bot.isReadOnlyArchive {
                    BotAvatar(bot: bot, size: 72, motion: .showcase, isWorking: store.isWorking(bot), probe: "showcase", facing: .down, isSelected: true)
                }
                Text("Say hello to \(bot.name)").font(.system(size: 17, weight: .semibold))
                    .accessibilityAddTraits(.isHeader)
                if bot.showsReleaseNotesExample && !bot.isDemo && bot.backend == .herdr {
                    Text("Write your own task or choose a draft to edit before sending.").font(.callout).foregroundStyle(.secondary)
                } else {
                    Text(store.createsHerdrBots(bot) ? "Ask for anything, or for a new bot to help." : "Ask for anything.").font(.callout).foregroundStyle(.secondary)
                }
            }.frame(maxWidth: .infinity).padding(.vertical, 36)
        }
    }
}

/// The badge in an avatar's bottom-left corner.
enum AvatarCornerBadge: Equatable { case browser }
