import Foundation
import QuartzCore
import Observation
#if !canImport(UIKit)
import AppKit // TORVLI: (a) NSScreen.displayLink
#endif

/// One frame loop for every avatar on screen (the web's ticker): a
/// CADisplayLink that advances each subscribed avatar's rig and then bumps
/// `frame`, which every avatar's canvas observes, so the whole screen
/// redraws in one pass. The link stops while nobody is subscribed.
@Observable
public final class BotAvatarClock {
    public static let shared = BotAvatarClock()

    /// Bumped once per display frame; a view that reads it redraws each frame.
    public private(set) var frame = 0
    /// Seconds between the last two frames.
    @ObservationIgnored public private(set) var dt = 0.0
    /// Frames per second over the last second, for the demo.
    @ObservationIgnored public private(set) var fps = 0.0

    @ObservationIgnored private var link: CADisplayLink?
    // TORVLI: (c) whether the display link is running (a live avatar exists).
    public var isRunning: Bool { link != nil }
    // TORVLI: (i) number of active avatar clock subscribers (exposed for headless tests).
    public var subscriberCount: Int { subs.count }
    @ObservationIgnored private var last: CFTimeInterval = 0
    @ObservationIgnored private var subs: [ObjectIdentifier: (Double) -> Void] = [:]
    @ObservationIgnored private var highFPSSubs: Set<ObjectIdentifier> = []
    @ObservationIgnored private var fpsCount = 0
    @ObservationIgnored private var fpsSince: CFTimeInterval = 0
    @ObservationIgnored private var proxy: LinkProxy?

    private init() {}

    /// Called before each frame with the seconds since the last one.
    func subscribe(_ id: ObjectIdentifier, highFPS: Bool = false, _ tick: @escaping (Double) -> Void) {
        subs[id] = tick
        if highFPS { highFPSSubs.insert(id) } else { highFPSSubs.remove(id) }
        start()
        updatePreferredFrameRate()
    }
    func setHighFPS(_ id: ObjectIdentifier, _ highFPS: Bool) {
        let changed = highFPS ? highFPSSubs.insert(id).inserted : (highFPSSubs.remove(id) != nil)
        if changed { updatePreferredFrameRate() }
    }
    func unsubscribe(_ id: ObjectIdentifier) {
        subs.removeValue(forKey: id)
        let changed = highFPSSubs.remove(id) != nil
        if subs.isEmpty { stop() } else if changed { updatePreferredFrameRate() }
    }

    private func updatePreferredFrameRate() {
        guard let link else { return }
        #if canImport(UIKit)
        link.preferredFrameRateRange = highFPSSubs.isEmpty
            ? CAFrameRateRange(minimum: 10, maximum: 15, preferred: 12)
            : CAFrameRateRange(minimum: 20, maximum: 30, preferred: 30)
        #else
        link.preferredFrameRateRange = highFPSSubs.isEmpty
            ? CAFrameRateRange(minimum: 8, maximum: 15, preferred: 10)
            : CAFrameRateRange(minimum: 15, maximum: 30, preferred: 24)
        #endif
    }

    private func start() {
        if link != nil { return }
        let proxy = LinkProxy { [weak self] link in self?.step(link) }
        #if canImport(UIKit)
        let l = CADisplayLink(target: proxy, selector: #selector(LinkProxy.fire(_:)))
        #else
        // TORVLI: (a) macOS has no CADisplayLink(target:selector:); take the screen's link (macOS 14), none → do not start.
        guard let l = (NSScreen.main ?? NSScreen.screens.first)?.displayLink(target: proxy, selector: #selector(LinkProxy.fire(_:))) else { return }
        #endif
        self.proxy = proxy
        link = l
        updatePreferredFrameRate()
        l.add(to: .main, forMode: .common)
        last = 0
    }
    private func stop() {
        link?.invalidate()
        link = nil
        proxy = nil
    }

    private func step(_ link: CADisplayLink) {
        let now = link.timestamp
        let dt = last > 0 ? min(0.1, now - last) : 0
        last = now
        self.dt = dt
        fpsCount += 1
        if fpsSince == 0 { fpsSince = now }
        if now - fpsSince >= 1 {
            fps = Double(fpsCount) / (now - fpsSince)
            fpsCount = 0
            fpsSince = now
        }
        for tick in subs.values { tick(dt) }
        frame &+= 1
    }

    // TORVLI: (i) advance one animation frame deterministically in tests without waiting on a display link.
    public func advanceFrameForTesting(dt: Double = 1.0 / 24.0) {
        self.dt = dt
        for tick in subs.values { tick(dt) }
        frame &+= 1
    }

    /// Frame-cost bookkeeping for the demo: CPU seconds spent in the rigs
    /// and in canvas recording this frame, and how many avatars drew.
    // TORVLI: (h) lock-protected so async Canvas draws can safely record stats alongside main-thread ticks.
    @ObservationIgnored private let statsLock = NSLock()
    @ObservationIgnored private var _stats = BotAvatarStats()
    public var stats: BotAvatarStats {
        get { statsLock.lock(); defer { statsLock.unlock() }; return _stats }
        set { statsLock.lock(); defer { statsLock.unlock() }; _stats = newValue }
    }
    func recordTick(_ cost: Double) {
        statsLock.lock()
        _stats.tickSeconds += cost
        _stats.ticks += 1
        statsLock.unlock()
    }
    func recordDraw(_ cost: Double) {
        statsLock.lock()
        _stats.drawSeconds += cost
        _stats.draws += 1
        statsLock.unlock()
    }
}

/// CPU time the avatars took, accumulated by the views; read and reset by whoever measures.
public struct BotAvatarStats {
    public var tickSeconds = 0.0
    public var drawSeconds = 0.0
    public var draws = 0
    public var ticks = 0
    public mutating func reset() { self = BotAvatarStats() }
}

private final class LinkProxy: NSObject {
    let fn: (CADisplayLink) -> Void
    init(_ fn: @escaping (CADisplayLink) -> Void) { self.fn = fn }
    @objc func fire(_ link: CADisplayLink) { fn(link) }
}

/// The pointer the avatars follow, in the global coordinate space (the
/// web's page pointer): nil while no finger is down. A `BotAvatar` sets it
/// from its own drag while `interactive`; `.botAvatarPointer()` on a larger
/// view sets it from a drag anywhere over that view.
public final class BotAvatarPointer {
    public static let shared = BotAvatarPointer()
    public var location: CGPoint? = nil
    private init() {}
}
