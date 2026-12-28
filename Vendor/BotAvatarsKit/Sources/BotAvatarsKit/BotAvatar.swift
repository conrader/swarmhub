import SwiftUI
#if !canImport(UIKit)
import AppKit
#endif

/// An animated bot avatar: one of eighteen glossy 3D shapes with a living
/// face, in one of three states. The SwiftUI port of the web `<BotAvatar>`:
/// the same rig, renderer and plastic material, drawn into a `Canvas`.
///
/// The view lays out `size` square; its canvas is 1.5× that and pulls
/// itself back, so a hop or a flip is never clipped while the layout stays
/// exactly `size`.
public struct BotAvatar: View {
    /// Body shape. Default `clover`.
    public var type: BotAvatarType = .clover
    /// Face kind. Defaults to the type's own.
    public var face: BotAvatarFace? = nil
    /// What the bot is doing: `default` (idle), `working` (hopping, spinning) or `sleeping`.
    public var state: BotAvatarState = .default
    /// Rendered size in points. Default 64.
    public var size: Double = 64
    /// Body colour. Defaults to the type's palette colour.
    public var color: BotColor? = nil
    /// Face ink. Defaults to dark, or light on a dark body.
    public var ink: BotColor? = nil
    /// Lightness of the body colour: 1 as the palette has it. Default 1.
    public var brightness: Double = 1
    /// Saturation of the body colour: 1 as the palette has it. Default 1.5.
    public var saturation: Double = 1.5
    /// Multiplier on every animation's speed. Default 1.
    public var speed: Double = 1
    /// Freeze every animation on its current frame.
    public var paused: Bool = false
    /// 0–1. Offsets the blink and glance timing. Defaults to a random value per instance.
    public var seed: Double? = nil
    /// How the body is lit. Default `plastic`.
    public var shading: BotAvatarShading = .plastic
    /// Strength of the shadow side, 0–2. Default 0.35.
    public var shadow: Double = 0.35
    /// Strength of the lit side, 0–2. Default 1.3.
    public var highlight: Double = 1.3
    /// Thickness of the body, 0.2–2. Default 0.65.
    public var depth: Double = 0.65
    /// Where the light comes from, in degrees clockwise from the top. Default 265.
    public var light: Double = 265
    /// Width of the lit rim in `crisp`, strength of the Fresnel rim in `plastic`, 0–2. Default 0.5.
    public var rim: Double = 0.5
    /// Reach of the soft shading in `smooth`, width of the highlight in `plastic`, 0.4–2.5. Default 1.55.
    public var spread: Double = 1.55
    /// Touch play: a tap makes the avatar hop and turn right round, and
    /// while a finger drags over it the eyes and head follow the finger (it
    /// stands in for the web's pointer). Default true.
    public var interactive: Bool = true
    /// The surface the avatar sits on; `nil` (auto) reads the colour scheme.
    /// Resolved but unused by the drawing, as on the web.
    public var theme: ColorScheme? = nil
    /// The whirl round a spin. Off by default.
    public var whirl: BotAvatarWhirl = .off
    /// The jump's numbers (an idle flip's and a tap's).
    public var jump: BotAvatarJumpConfig = .defaults
    // TORVLI: aim with the existing pointer-following rig; nil keeps pointer behaviour.
    public var gaze: BotAvatarGaze? = nil
    public var gazeTarget: BotAvatarGazeTarget? = nil // TORVLI: a moving target, asked on every frame.
    // TORVLI: changing a nonzero signal triggers the library's existing tap hop and turn.
    public var reaction: Int = 0

    @State private var model = BotAvatarModel()
    @Environment(\.displayScale) private var displayScale
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    public init(type: BotAvatarType = .clover, face: BotAvatarFace? = nil, state: BotAvatarState = .default, size: Double = 64, color: BotColor? = nil, ink: BotColor? = nil, brightness: Double = 1, saturation: Double = 1.5, speed: Double = 1, paused: Bool = false, seed: Double? = nil, shading: BotAvatarShading = .plastic, shadow: Double = 0.35, highlight: Double = 1.3, depth: Double = 0.65, light: Double = 265, rim: Double = 0.5, spread: Double = 1.55, interactive: Bool = true, theme: ColorScheme? = nil, whirl: BotAvatarWhirl = .off, jump: BotAvatarJumpConfig = .defaults, gaze: BotAvatarGaze? = nil, gazeTarget: BotAvatarGazeTarget? = nil, reaction: Int = 0) {
        self.type = type; self.face = face; self.state = state; self.size = size; self.color = color; self.ink = ink
        self.brightness = brightness; self.saturation = saturation; self.speed = speed; self.paused = paused; self.seed = seed
        self.shading = shading; self.shadow = shadow; self.highlight = highlight; self.depth = depth; self.light = light; self.rim = rim; self.spread = spread
        self.interactive = interactive; self.theme = theme; self.whirl = whirl; self.jump = jump
        self.gaze = gaze; self.gazeTarget = gazeTarget; self.reaction = reaction // TORVLI: content target and native tap signal.
    }

    private var props: BotAvatarProps {
        BotAvatarProps(type: type, face: face, state: state, size: size, color: color, ink: ink, brightness: brightness, saturation: saturation, speed: speed, paused: paused, seed: seed, shading: shading, shadow: shadow, highlight: highlight, depth: depth, light: light, rim: rim, spread: spread, interactive: interactive, theme: theme ?? colorScheme, whirl: whirl, jump: jump, scale: min(2, displayScale), reduceMotion: reduceMotion, gaze: gaze, gazeTarget: gazeTarget, reaction: reaction)
    }

    public var body: some View {
        BotAvatarBody(model: model, props: props, label: "\(type.preset.label) bot, \(state.label)")
    }
}

/// The view proper: the canvas overlaid on a `size`-square frame, the
/// gestures and the prop sync.
private struct BotAvatarBody: View {
    let model: BotAvatarModel
    let props: BotAvatarProps
    let label: String
    @Environment(\.botAvatarStage) private var stage
    @State private var applyRevision = 0

    var body: some View {
        let size = props.size
        let full = size * BOT_AVATAR_OVERSCAN
        let needsGeometry = stage != nil || (props.interactive && props.gaze == nil)
        let pausedClock = props.paused || props.reduceMotion || !(props.speed > 0)
        Color.clear
            .frame(width: size, height: size)
            .overlay {
                /* on a stage the stage's canvas draws this avatar */
                if stage == nil {
                    #if !canImport(UIKit)
                    if pausedClock {
                        // Static/paused avatars never animate on clock ticks, so avoid NSHostingView overhead.
                        BotAvatarCanvas(model: model, applyRevision: applyRevision, readClock: false)
                            .frame(width: full, height: full)
                            .offset(y: -BOT_AVATAR_RISE * size)
                            .allowsHitTesting(false)
                    } else {
                        // TORVLI: (i) isolate each live avatar canvas in a sizing-neutral NSHostingView so
                        // BotAvatarClock ticks do not re-run parent Sidebar/Chat/Inspector layout every frame.
                        BotAvatarCanvasHost(model: model, props: props, applyRevision: applyRevision)
                            .frame(width: full, height: full)
                            .offset(y: -BOT_AVATAR_RISE * size)
                            .allowsHitTesting(false)
                    }
                    #else
                    BotAvatarCanvas(model: model, applyRevision: applyRevision, readClock: !pausedClock)
                        .frame(width: full, height: full)
                        .offset(y: -BOT_AVATAR_RISE * size)
                        .allowsHitTesting(false)
                    #endif
                }
            }
            // TORVLI: (g) attach GeometryReader only when needed (stage or interactive pointer-tracking without gaze) to avoid per-row scroll overhead.
            .background {
                if needsGeometry {
                    GeometryReader { g in
                        let global = g.frame(in: .global)
                        let local = stage.map { g.frame(in: .named($0.spaceName)) } ?? .zero
                        Color.clear
                            .onAppear { model.globalFrame = global; stage?.register(model, frame: local) }
                            .onChange(of: global) { _, f in model.globalFrame = f }
                            .onChange(of: local) { _, f in stage?.register(model, frame: f) }
                            .onDisappear { stage?.unregister(model) }
                    }
                }
            }
            // TORVLI: (g) attach tap/drag gestures only when interactive to avoid gesture arbitration on List rows during scroll.
            .modifier(BotAvatarInteractionModifier(interactive: props.interactive, paused: props.paused, model: model))
            .onChange(of: props, initial: true) { _, p in
                model.apply(p)
                applyRevision &+= 1
            }
            // TORVLI: (k) an avatar that has left takes its picture along.
            .onAppear { model.appear() }
            .onDisappear { model.disappear() }
            .accessibilityLabel(label)
            .accessibilityAddTraits(.isImage)
    }
}

// TORVLI: (g) conditionally attach hit-testing and tap/drag gestures only when interactive.
private struct BotAvatarInteractionModifier: ViewModifier {
    let interactive: Bool
    let paused: Bool
    let model: BotAvatarModel

    func body(content: Content) -> some View {
        if interactive {
            content
                .contentShape(Rectangle())
                .onTapGesture { if !paused { model.sim.poke() } }
                .simultaneousGesture(
                    DragGesture(minimumDistance: 0, coordinateSpace: .global)
                        .onChanged { v in BotAvatarPointer.shared.location = v.location }
                        .onEnded { _ in BotAvatarPointer.shared.location = nil }
                )
        } else {
            content
        }
    }
}

/// Everything the view hands its model, compared as a whole.
struct BotAvatarProps: Equatable {
    var type: BotAvatarType
    var face: BotAvatarFace?
    var state: BotAvatarState
    var size: Double
    var color: BotColor?
    var ink: BotColor?
    var brightness: Double
    var saturation: Double
    var speed: Double
    var paused: Bool
    var seed: Double?
    var shading: BotAvatarShading
    var shadow: Double
    var highlight: Double
    var depth: Double
    var light: Double
    var rim: Double
    var spread: Double
    var interactive: Bool
    var theme: ColorScheme
    var whirl: BotAvatarWhirl
    var jump: BotAvatarJumpConfig
    var scale: Double
    var reduceMotion: Bool
    var gaze: BotAvatarGaze? // TORVLI: part of the compared props.
    var gazeTarget: BotAvatarGazeTarget? // TORVLI: compared by identity.
    var reaction: Int // TORVLI: native tap signal.
}

// TORVLI: (l) set by the transition of a view that is on its way out.
private struct BotAvatarLeavesKey: EnvironmentKey { static let defaultValue = false }

public extension EnvironmentValues {
    /// The view around the avatar is being removed. `onDisappear` comes only when the removal has ended; an avatar that
    /// is an AppKit view takes its picture away as soon as this is true.
    var botAvatarLeaves: Bool {
        get { self[BotAvatarLeavesKey.self] }
        set { self[BotAvatarLeavesKey.self] = newValue }
    }
}

#if !canImport(UIKit)
// Pure AppKit NSView leaf for live avatars on macOS: zero child NSHostingView, zero SwiftUI ViewGraph,
// zero needsLayout propagation on BotAvatarClock ticks (display-only via CALayer / NSView.draw).
private struct BotAvatarCanvasHost: NSViewRepresentable {
    let model: BotAvatarModel
    let props: BotAvatarProps
    let applyRevision: Int
    @Environment(\.botAvatarLeaves) private var leaves

    final class BotAvatarNSView: NSView {
        weak var model: BotAvatarModel?
        private var onScreen = false
        // TORVLI: (l)
        var leaves = false { didSet { if leaves != oldValue { updateVisibility() } } }
        var props: BotAvatarProps
        var applyRevision: Int

        init(model: BotAvatarModel, props: BotAvatarProps, applyRevision: Int, leaves: Bool = false) {
            self.model = model
            self.leaves = leaves
            self.props = props
            self.applyRevision = applyRevision
            super.init(frame: .zero)
            wantsLayer = true
            layerContentsRedrawPolicy = .onSetNeedsDisplay
            layer?.backgroundColor = NSColor.clear.cgColor
            layer?.isOpaque = false
            if leaves {
                isHidden = true
            } else {
                attach(to: model)
            }
        }

        @available(*, unavailable) required init?(coder: NSCoder) { fatalError() }

        override var isFlipped: Bool { true }
        override var isOpaque: Bool { false }
        override var intrinsicContentSize: NSSize { NSSize(width: NSView.noIntrinsicMetric, height: NSView.noIntrinsicMetric) }
        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if window != nil && bounds.width > 0 && bounds.height > 0 {
                needsDisplay = true
            }
        }

        override func setFrameSize(_ newSize: NSSize) {
            let changed = newSize != frame.size
            super.setFrameSize(newSize)
            if changed && newSize.width > 0 && newSize.height > 0 {
                needsDisplay = true
            }
        }

        func attach(to model: BotAvatarModel?) {
            // TORVLI: (l) one avatar has one picture: a view that SwiftUI still holds for it gives way.
            if let former = model?.host as? BotAvatarNSView, former !== self { former.show(false) }
            model?.host = self
            model?.shouldAnimate = { [weak self] in
                guard let self, let window = self.window, window.isVisible, !window.isMiniaturized,
                      !self.isHiddenOrHasHiddenAncestor, !self.visibleRect.isEmpty else { return false }
                if window.screen != nil && !window.occlusionState.contains(.visible) { return false }
                return true
            }
            model?.onTickDisplay = { [weak self] in
                self?.requestTickRedraw()
            }
            model?.onScreenChange = { [weak self] onScreen in
                self?.show(onScreen)
            }
            show(model?.isOnScreen ?? false)
        }

        // TORVLI: (l) SwiftUI may make the next view before it dismantles this one. The model then answers to that one,
        // and its callbacks must stay.
        func detach() {
            if let model, model.host === self {
                model.shouldAnimate = nil
                model.onTickDisplay = nil
                model.onScreenChange = nil
                model.host = nil
            }
            model = nil
        }

        // TORVLI: (k) the layer keeps its last picture until the next draw, and an avatar that has left asks for none.
        // While SwiftUI still holds this view (a row that left a lazy list), a whole face stood there without its row.
        func show(_ shown: Bool) {
            onScreen = shown
            updateVisibility()
        }

        private func updateVisibility() {
            let shown = onScreen && !leaves
            guard isHidden == shown else { return }
            isHidden = !shown
            if shown { needsDisplay = true }
        }

        func requestTickRedraw() {
            guard let window, window.isVisible, !window.isMiniaturized,
                  !isHiddenOrHasHiddenAncestor, !visibleRect.isEmpty else { return }
            if window.screen != nil && !window.occlusionState.contains(.visible) { return }
            needsDisplay = true
        }

        override func draw(_ dirtyRect: NSRect) {
            guard let cg = NSGraphicsContext.current?.cgContext,
                  let model,
                  bounds.width > 0, bounds.height > 0 else { return }
            model.draw(cgContext: cg, size: bounds.size)
        }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: BotAvatarNSView, context: Context) -> CGSize? {
        let full = props.size * BOT_AVATAR_OVERSCAN
        return proposal.replacingUnspecifiedDimensions(by: CGSize(width: full, height: full))
    }

    func makeNSView(context: Context) -> BotAvatarNSView {
        BotAvatarNSView(model: model, props: props, applyRevision: applyRevision, leaves: leaves)
    }

    func updateNSView(_ view: BotAvatarNSView, context: Context) {
        view.leaves = leaves // TORVLI: (l)
        if leaves {
            if view.model !== model {
                view.detach()
                view.model = model
            }
            return
        }
        let currentHost = model.host as? BotAvatarNSView
        let shouldReclaim = view.model !== model || currentHost == nil || currentHost?.leaves == true
        if shouldReclaim {
            view.detach()
            view.model = model
            view.attach(to: model)
        }
        if shouldReclaim || view.props != props || view.applyRevision != applyRevision {
            view.props = props
            view.applyRevision = applyRevision
            view.needsDisplay = true
        }
    }

    static func dismantleNSView(_ view: BotAvatarNSView, coordinator: ()) {
        view.detach() // TORVLI: (l)
        view.show(false) // TORVLI: (k)
    }
}
#endif

/// The canvas: observes the shared clock and draws the model's pose.
private struct BotAvatarCanvas: View {
    let model: BotAvatarModel
    var applyRevision: Int = 0
    var readClock: Bool = true
    var body: some View {
        /* reading the clock's frame here makes the canvas redraw each tick */
        let frame = readClock ? BotAvatarClock.shared.frame : 0
        let _ = applyRevision
        #if !canImport(UIKit)
        // TORVLI: (i) synchronous CGDrawingLayer inside the isolated host avoids 20+ RBLayer Metal surface waits per frame.
        Canvas(opaque: false, colorMode: .nonLinear, rendersAsynchronously: false) { ctx, size in
            model.draw(&ctx, size: size, frame: frame)
        }
        #else
        // TORVLI: (g) rasterize off the main thread; draw state and caches are lock-protected.
        Canvas(opaque: false, colorMode: .nonLinear, rendersAsynchronously: true) { ctx, size in
            model.draw(&ctx, size: size, frame: frame)
        }
        #endif
    }
}

/// How far the pointer's pull reaches, in head widths.
private let REACH = 3.0

@inline(__always) private func clamp(_ v: Double, _ lo: Double, _ hi: Double) -> Double { min(hi, max(lo, v.isFinite ? v : 1)) }

/// The state behind one avatar: its rig, its draw config and the material
/// caches. Plain class, not observed: the clock drives the redraws.
final class BotAvatarModel {
    let sim: BotAvatarSim
    var cfg: BotAvatarDrawConfig
    let render = BotAvatarRenderState()
    var props: BotAvatarProps? = nil
    var globalFrame = CGRect.zero
    private var running = false
    private var frozen = false
    private var restOnly = false
    private var lastDrawnFrame = -1
    private var tickFrame = 0
    private var accumulatedDt = 0.0
    private var hasDisplayedPose = false
    private var lastDisplayedPose = BotAvatarPose()
    var shouldAnimate: (() -> Bool)?
    var onTickDisplay: (() -> Void)?
    // TORVLI: (k) whether SwiftUI shows this avatar; the AppKit view that draws it follows.
    private(set) var isOnScreen = true
    var onScreenChange: ((Bool) -> Void)?
    // TORVLI: (l) the one view that draws this avatar and set the callbacks above.
    weak var host: AnyObject?
    // TORVLI: (h) lock-protected draw snapshot so rendersAsynchronously: true never races with main-thread apply/tick.
    private let drawLock = NSLock()
    private var hasDrawState = false
    private var drawPose = BotAvatarPose()
    private var drawCfg: BotAvatarDrawConfig
    private var drawRunning = false
    /// CPU seconds of the last tick and the last draw, for the demo.
    // TORVLI: (h) protect timing fields under drawLock so async Canvas draws have zero unsynchronized reads/writes.
    private var _lastTick = 0.0
    private var _lastDraw = 0.0
    var lastTick: Double {
        drawLock.lock()
        defer { drawLock.unlock() }
        return _lastTick
    }
    var lastDraw: Double {
        drawLock.lock()
        defer { drawLock.unlock() }
        return _lastDraw
    }

    init() {
        sim = BotAvatarSim(seed: Double.random(in: 0..<1))
        let initialCfg = BotAvatarDrawConfig(type: .clover)
        cfg = initialCfg
        drawCfg = initialCfg
    }

    func apply(_ p: BotAvatarProps) {
        let first = props == nil
        let old = props
        props = p
        let preset = p.type.preset
        let picked = p.color ?? preset.color
        let body = p.brightness == 1 && p.saturation == 1
            ? picked
            : picked.shade((min(2, max(0, p.brightness)) - 1) * 0.35, (min(2, max(0, p.saturation)) - 1) * 0.5)
        var c = BotAvatarDrawConfig(type: p.type, face: p.face, color: body, ink: p.ink)
        c.shading = p.shading
        c.shadow = clamp(p.shadow, 0, 2)
        c.highlight = clamp(p.highlight, 0, 2)
        c.depth = clamp(p.depth, 0.2, 2)
        c.light = p.light
        c.rim = clamp(p.rim, 0, 2)
        c.spread = clamp(p.spread, 0.4, 2.5)
        c.theme = p.theme
        c.scale = p.scale
        c.whirl = BotAvatarWhirl(strength: clamp(p.whirl.strength, 0, 2), size: clamp(p.whirl.size, 0.6, 1.6), width: clamp(p.whirl.width, 0.4, 2), length: clamp(p.whirl.length, 0.4, 1.6), tilt: clamp(p.whirl.tilt, 0.5, 1.8))
        frozen = p.paused || !(p.speed > 0)
        restOnly = p.reduceMotion
        c.still = frozen || restOnly
        cfg = c
        if first, let seed = p.seed {
            /* a given seed replaces the random one: rebuild the rig */
            sim.reseed(min(1, max(0, seed)), state: p.state)
        } else if old?.seed != p.seed, let seed = p.seed {
            sim.reseed(min(1, max(0, seed)), state: p.state)
        } else {
            sim.setState(p.state, immediate: first)
        }
        var j = p.jump
        j.time = max(0.2, j.time)
        j.spin = max(0, j.spin.rounded())
        j.squashTime = max(0.05, j.squashTime)
        j.clickSquashTime = max(0.05, j.clickSquashTime)
        sim.setJump(j)
        // TORVLI: reuse the existing tap event; never replace the rig's output pose.
        if !frozen && !restOnly && p.reaction != 0 && (old?.reaction != p.reaction || old?.seed != p.seed) { sim.poke() }
        /* plastic bakes its form per type; start that in the background now */
        if p.shading == .plastic && !c.still {
            warmBotAvatarPlastic(p.type, devicePx: p.size * p.scale, depth: c.depth)
        }
        if frozen || restOnly || !isOnScreen {
            stop()
        } else {
            if first || old?.seed != p.seed {
                // Stagger idle redraw phases across instances so rows never burst on the same frame.
                let interval = p.size <= 44 ? 0.125 : 0.083
                accumulatedDt = (p.seed ?? Double.random(in: 0..<1)) * interval
            }
            start()
            BotAvatarClock.shared.setHighFPS(ObjectIdentifier(self), p.state == .working || sim.isHighMotion)
        }
        hasDisplayedPose = false
        // TORVLI: (h) publish immutable pose/config snapshot for async Canvas draws.
        let snapshotPose = restOnly ? (p.gaze?.restPose(p.state) ?? BotAvatarPose.rest(p.state)) : sim.pose
        drawLock.lock()
        drawCfg = c
        drawPose = snapshotPose
        drawRunning = running
        hasDrawState = true
        drawLock.unlock()
    }

    // TORVLI: (k) a lazy list can bring a row back with the props it had, so its clock starts again here.
    func appear() {
        setOnScreen(true)
        if props != nil && !frozen && !restOnly { start() }
    }
    func disappear() {
        stop()
        setOnScreen(false)
    }
    private func setOnScreen(_ onScreen: Bool) {
        guard isOnScreen != onScreen else { return }
        isOnScreen = onScreen
        onScreenChange?(onScreen)
    }

    private func start() {
        if running { return }
        running = true
        drawLock.lock()
        drawRunning = true
        drawLock.unlock()
        let high = props?.state == .working || sim.isHighMotion
        BotAvatarClock.shared.subscribe(ObjectIdentifier(self), highFPS: high) { [weak self] dt in self?.tick(dt) }
    }
    func stop() {
        if !running { return }
        running = false
        drawLock.lock()
        drawRunning = false
        drawLock.unlock()
        BotAvatarClock.shared.unsubscribe(ObjectIdentifier(self))
    }

    private static func poseSignificantlyChanged(_ a: BotAvatarPose, _ b: BotAvatarPose, size: Double) -> Bool {
        let scale = max(0.25, size / 100.0)
        if abs(a.yaw - b.yaw) > 0.01 / scale { return true }
        if abs(a.pitch - b.pitch) > 0.01 / scale { return true }
        if abs(a.roll - b.roll) > 0.01 / scale { return true }
        if abs(a.y - b.y) * scale > 0.2 { return true }
        if abs(a.x - b.x) * scale > 0.2 { return true }
        if abs(a.sx - b.sx) > 0.006 || abs(a.sy - b.sy) > 0.006 { return true }
        if abs(a.blinkL - b.blinkL) > 0.03 || abs(a.blinkR - b.blinkR) > 0.03 { return true }
        if abs(a.lookX - b.lookX) * scale > 0.15 || abs(a.lookY - b.lookY) * scale > 0.15 { return true }
        if abs(a.laugh - b.laugh) > 0.03 || abs(a.whirl - b.whirl) > 0.02 { return true }
        if abs(a.w[0] - b.w[0]) > 0.02 || abs(a.w[1] - b.w[1]) > 0.02 || abs(a.w[2] - b.w[2]) > 0.02 { return true }
        return false
    }

    private func tick(_ dt: Double) {
        guard let p = props else { return }
        if let shouldAnimate, !shouldAnimate() {
            accumulatedDt = 0
            return
        }
        let pointerActive = p.interactive && BotAvatarPointer.shared.location != nil && globalFrame.width > 0
        let highMotion = p.state == .working || sim.isHighMotion || pointerActive
        let stepDt: Double
        if highMotion {
            stepDt = dt + accumulatedDt
            accumulatedDt = 0
        } else {
            let idleInterval = p.size <= 44 ? 0.125 : 0.083
            accumulatedDt += dt
            guard accumulatedDt >= idleInterval else { return }
            stepDt = accumulatedDt
            accumulatedDt = 0
        }
        let t0 = CFAbsoluteTimeGetCurrent()
        // TORVLI: a content target uses the same smoothed head/eye controls as a pointer.
        // A moving target comes first; while it has nothing to look at, the content target holds.
        if let look = p.gazeTarget?.aim() {
            sim.setPointer(x: look.x, y: look.y, strength: 1)
        } else if let gaze = p.gaze {
            gaze.apply(to: sim)
        } else if pointerActive, let ptr = BotAvatarPointer.shared.location {
            let box = globalFrame.width
            let dx = (ptr.x - globalFrame.midX) / box
            let dy = (ptr.y - globalFrame.midY) / box
            let d = (dx * dx + dy * dy).squareRoot()
            /* full pull up close, gone by REACH */
            let strength = d < 1 ? 1 : d > REACH ? 0 : 1 - (d - 1) / (REACH - 1)
            sim.setPointer(x: dx / max(1, d), y: dy / max(1, d), strength: strength)
        } else {
            sim.setPointer(x: 0, y: 0, strength: 0)
        }
        var remaining = stepDt * p.speed
        if remaining <= 0.05 {
            sim.update(remaining)
        } else {
            while remaining > 0 {
                let chunk = min(0.05, remaining)
                sim.update(chunk)
                remaining -= chunk
            }
        }
        let nowHigh = p.state == .working || sim.isHighMotion || pointerActive
        BotAvatarClock.shared.setHighFPS(ObjectIdentifier(self), nowHigh)
        let newPose = sim.pose
        let needsRedraw = !restOnly && (!hasDisplayedPose || highMotion || Self.poseSignificantlyChanged(newPose, lastDisplayedPose, size: p.size))
        if needsRedraw {
            lastDisplayedPose = newPose
            hasDisplayedPose = true
            drawLock.lock()
            drawPose = newPose
            tickFrame &+= 1
            drawLock.unlock()
        }
        let cost = CFAbsoluteTimeGetCurrent() - t0
        drawLock.lock()
        _lastTick = cost
        drawLock.unlock()
        BotAvatarClock.shared.recordTick(cost)
        if needsRedraw {
            onTickDisplay?()
        }
    }

    #if !canImport(UIKit)
    func draw(cgContext: CGContext, size: CGSize) {
        drawLock.lock()
        guard hasDrawState else { drawLock.unlock(); return }
        let pose = drawPose
        let cfg = drawCfg
        let frame = tickFrame
        let countDraw = drawRunning && frame != lastDrawnFrame
        lastDrawnFrame = frame
        drawLock.unlock()
        let t0 = CFAbsoluteTimeGetCurrent()
        let box = size.width / BOT_AVATAR_OVERSCAN
        drawBotAvatarFrame(cgContext, box: box, pose: pose, cfg: cfg, state: render)
        let cost = CFAbsoluteTimeGetCurrent() - t0
        drawLock.lock()
        _lastDraw = cost
        drawLock.unlock()
        if countDraw {
            BotAvatarClock.shared.recordDraw(cost)
        }
    }
    #endif

    func draw(_ ctx: inout GraphicsContext, size: CGSize, frame: Int) {
        drawLock.lock()
        guard hasDrawState else { drawLock.unlock(); return }
        let pose = drawPose
        let cfg = drawCfg
        let countDraw = drawRunning && frame != lastDrawnFrame
        lastDrawnFrame = frame
        drawLock.unlock()
        let t0 = CFAbsoluteTimeGetCurrent()
        let box = size.width / BOT_AVATAR_OVERSCAN
        drawBotAvatarFrame(&ctx, box: box, pose: pose, cfg: cfg, state: render)
        let cost = CFAbsoluteTimeGetCurrent() - t0
        drawLock.lock()
        _lastDraw = cost
        drawLock.unlock()
        if countDraw {
            BotAvatarClock.shared.recordDraw(cost)
        }
    }
}

/* ── the pointer over a larger surface ─────────────────────────────── */

private struct BotAvatarPointerModifier: ViewModifier {
    func body(content: Content) -> some View {
        content.simultaneousGesture(
            DragGesture(minimumDistance: 0, coordinateSpace: .global)
                .onChanged { v in BotAvatarPointer.shared.location = v.location }
                .onEnded { _ in BotAvatarPointer.shared.location = nil }
        )
    }
}

public extension View {
    /// While a finger drags over this view, every `interactive` avatar
    /// within three head widths of it follows the finger — the web's
    /// pointer play over a whole page.
    func botAvatarPointer() -> some View { modifier(BotAvatarPointerModifier()) }
}
