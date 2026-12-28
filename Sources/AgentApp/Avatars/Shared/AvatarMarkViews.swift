import Combine
import SwiftUI
@preconcurrency import BotAvatarsKit

/// One mark in one of two layers: an app-owned still drawing, or the kit's live view while it idles or works.
/// Both come from the same body, colour and size; on the phone switching cross-fades for 0.2 s
/// (none under Reduce Motion). On the Mac the live view is an AppKit view, and a fade keeps the outgoing one where the row
/// stood while the row moves on, a second face beside the first (#todo-7178). There one takes the other's place at once.
struct AvatarMarkView: View {
    let shape: String; let colour: AvatarColour; let size: CGFloat; let mode: AvatarMotionMode; let seed: String
    var facing: AvatarFacing = .forward; var context: AvatarMotionContext = .focus; var calm = false
    var isSelected = false
    var fillHex: String?
    var pose: AvatarPose = .resting
    /// Counts the hops asked for since the mark appeared; one more is exactly one hop, except while the bot works and hops anyway.
    var hops = 0
    /// What the eyes follow while the mark is alive; nil looks where the pose and the place say.
    var gazeTarget: BotAvatarGazeTarget?
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let type = AvatarKitMap.body(for: shape).type
        let hex = fillHex ?? colour.hex(dark: colorScheme == .dark)
        let facing = pose.facing(facing)
        ZStack {
            if mode == .still {
                AvatarStillMark(type: type, colourHex: hex, size: size, facing: facing, asleep: pose == .asleep).equatable().transition(Self.swap)
            } else {
                AvatarLiveMark(type: type, colourHex: hex, size: size, seed: AvatarKitMap.kitSeed(seed),
                               facing: facing, playback: AvatarMotion.playback(mode: mode, context: context, calm: calm, isSelected: isSelected, hops: hops), gazeTarget: gazeTarget).equatable().transition(Self.swap)
            }
        }
        .frame(width: size, height: size)
        #if os(macOS)
        // Without an animation of its own for the switch; the group still travels with the row's.
        .animation(nil, value: mode)
        .geometryGroup()
        #else
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: mode)
        #endif
    }

    #if os(macOS)
    private static let swap = AnyTransition.identity
    #else
    private static let swap = AnyTransition.opacity
    #endif
}

/// The still layer: the kit's public renderer drawn once at its rest pose, in a canvas `BOT_AVATAR_OVERSCAN`× the size
/// raised by `BOT_AVATAR_RISE` (as the kit lays out its own view). No clock, gestures or model; configured when the body
/// runs, and `Equatable` so a sidebar re-rendering on every streamed token does not redraw it.
struct AvatarStillMark: View, Equatable {
    let type: BotAvatarType; let colourHex: String; let size: CGFloat
    var facing: AvatarFacing = .forward
    var asleep = false

    static func config(type: BotAvatarType, colourHex: String) -> BotAvatarDrawConfig {
        var config = BotAvatarDrawConfig(type: type, color: BotColor(colourHex))
        config.shading = .flat
        config.rim = 0
        config.still = true
        return config
    }

    var body: some View {
        let config = Self.config(type: type, colourHex: colourHex)
        Color.clear.frame(width: size, height: size).overlay {
            Canvas(opaque: false, colorMode: .nonLinear, rendersAsynchronously: false) { context, canvas in
                drawBotAvatarFrame(&context, box: Double(canvas.width) / BOT_AVATAR_OVERSCAN, pose: asleep ? .rest(.sleeping) : facing.kitGaze.restPose(), cfg: config, state: BotAvatarRenderState())
            }
            .frame(width: size * BOT_AVATAR_OVERSCAN, height: size * BOT_AVATAR_OVERSCAN)
            .offset(y: -BOT_AVATAR_RISE * size)
            .allowsHitTesting(false)
        }
        .accessibilityHidden(true)
    }
}

/// Isolated pause signal for live header/inspector avatars in pooled hosts so hiding a slot
/// unsubscribes its avatars from `BotAvatarClock` without re-evaluating the surrounding view tree.
@MainActor final class AvatarPauseSignal: ObservableObject {
    @Published var isPaused: Bool

    init(isPaused: Bool = false) {
        self.isPaused = isPaused
    }
}

extension EnvironmentValues {
    @Entry var botAvatarPauseSignal: AvatarPauseSignal? = nil
}

/// The live layer: Libraries.dev's original animation rig, flat shading and a content gaze target.
/// While one exists the shared clock runs; it stops when the last one leaves.
struct AvatarLiveMark: View, Equatable {
    /// How many live views are on screen (the Mac's `--ui-smoke` reads it).
    @MainActor static var liveViews = 0
    @Environment(\.botAvatarPauseSignal) private var pauseSignal
    let type: BotAvatarType; let colourHex: String; let size: CGFloat; let seed: Double
    let facing: AvatarFacing; let playback: AvatarPlayback; var gazeTarget: BotAvatarGazeTarget?

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.type == rhs.type && lhs.colourHex == rhs.colourHex && lhs.size == rhs.size
            && lhs.seed == rhs.seed && lhs.facing == rhs.facing && lhs.playback == rhs.playback && lhs.gazeTarget == rhs.gazeTarget
    }

    var body: some View {
        Group {
            if let pauseSignal {
                PausedAvatarLiveMark(pauseSignal: pauseSignal, type: type, colourHex: colourHex, size: size, seed: seed, facing: facing, playback: playback, gazeTarget: gazeTarget)
            } else {
                RenderAvatarLiveMark(paused: false, type: type, colourHex: colourHex, size: size, seed: seed, facing: facing, playback: playback, gazeTarget: gazeTarget)
            }
        }
        .onAppear { Self.liveViews += 1 }
        .onDisappear { Self.liveViews -= 1 }
    }
}

private struct PausedAvatarLiveMark: View {
    @ObservedObject var pauseSignal: AvatarPauseSignal
    let type: BotAvatarType; let colourHex: String; let size: CGFloat; let seed: Double
    let facing: AvatarFacing; let playback: AvatarPlayback; var gazeTarget: BotAvatarGazeTarget?

    var body: some View {
        RenderAvatarLiveMark(paused: pauseSignal.isPaused, type: type, colourHex: colourHex, size: size, seed: seed, facing: facing, playback: playback, gazeTarget: gazeTarget)
    }
}

private struct RenderAvatarLiveMark: View {
    let paused: Bool
    let type: BotAvatarType; let colourHex: String; let size: CGFloat; let seed: Double
    let facing: AvatarFacing; let playback: AvatarPlayback; var gazeTarget: BotAvatarGazeTarget?

    var body: some View {
        BotAvatarsKit.BotAvatar(type: type, state: playback.state, size: Double(size), color: BotColor(colourHex),
                                brightness: 1, saturation: 1, speed: playback.speed, paused: paused, seed: seed, shading: .flat, rim: 0,
                                interactive: false, jump: playback.jump, gaze: facing.kitGaze, gazeTarget: gazeTarget, reaction: playback.reaction)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }
}

extension AvatarFacing {
    var kitGaze: BotAvatarGaze {
        switch self { case .forward: .forward; case .left: .left; case .right: .right; case .down: .down }
    }
}

/// Selects the library's ready-made states, gaze and tap gesture.
struct AvatarPlayback: Equatable {
    let state: BotAvatarState; let jump: BotAvatarJumpConfig; let speed: Double; let reaction: Int; let scenario: String
}

extension AvatarMotion {
    /// A step's hop is small and straight; the jump at the end of a job is the only one with a turn.
    static let hop = BotAvatarJumpConfig(height: 10, time: 0.46, spin: 0, lean: 0, every: 0)
    static let turn = BotAvatarJumpConfig(every: 0)
    /// A working mark already hops as high as its canvas allows, so a step that finishes meanwhile adds nothing to it.
    static let noExtraHop = BotAvatarJumpConfig(height: 0, time: 0.2, stretch: 0, squash: 0, clickSquashTime: 0.05, spin: 0, lean: 0, every: 0)

    static func playback(mode: AvatarMotionMode, context: AvatarMotionContext, calm: Bool, isSelected: Bool = false, hops: Int = 0) -> AvatarPlayback {
        let state: BotAvatarState, jump: BotAvatarJumpConfig
        // Only the kit's working state keeps hopping by itself, so the loop lasts exactly as long as the work.
        switch mode {
        case .working: state = .working; jump = noExtraHop
        case .celebrating: state = .default; jump = turn
        case .asleep: state = .sleeping; jump = hop
        case .still, .idle, .hovered, .waiting: state = .default; jump = hop
        }
        let scenario: String, speed: Double
        switch mode {
        case .still, .idle:
            scenario = context == .list ? "idle" : "focused"
            speed = isSelected || context == .focus ? 0.6 : 0.55
        case .hovered: scenario = "attentive"; speed = 0.6
        case .working: scenario = "working"; speed = 0.5
        case .waiting: scenario = "waiting"; speed = 0.55
        case .celebrating: scenario = "completion"; speed = 1
        case .asleep: scenario = "asleep"; speed = 0.5
        }
        // Outside work nothing jumps by itself: `every` is 0, and one more in `hops` is one hop.
        return AvatarPlayback(state: state, jump: jump,
                              speed: calm ? 0.35 : speed, reaction: calm ? 0 : hops, scenario: scenario)
    }
}
