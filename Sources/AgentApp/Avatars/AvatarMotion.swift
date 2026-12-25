import AppKit
import Combine
import SwiftUI

/// The persisted preference (the app's UserDefaults), observed by every mark; `probeOverride` lets `--ui-smoke` try
/// Calm without touching the saved choice.
@MainActor final class AvatarMotionSettings: ObservableObject {
    static let shared = AvatarMotionSettings()
    static let key = "avatarMotion"
    private let defaults: UserDefaults

    @Published var preference: AvatarMotionPreference { didSet { defaults.set(preference.rawValue, forKey: Self.key) } }
    @Published var probeOverride: AvatarMotionPreference?
    var effective: AvatarMotionPreference { probeOverride ?? preference }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        preference = defaults.string(forKey: Self.key).flatMap(AvatarMotionPreference.init(rawValue:)) ?? .byContext
    }
}

/// Whether marks may animate: the app is active and a main window is visible, not occluded or minimised.
/// All scenarios draw still in the background so the shared clock can stop.
@MainActor final class AvatarActivity: ObservableObject {
    static let shared = AvatarActivity()
    @Published private(set) var canIdle = true
    private var overrideCanIdle: Bool?
    private var observers: [NSObjectProtocol] = []

    private init() {
        let names: [Notification.Name] = [NSApplication.didBecomeActiveNotification, NSApplication.didResignActiveNotification,
                                          NSWindow.didChangeOcclusionStateNotification, NSWindow.didMiniaturizeNotification,
                                          NSWindow.didDeminiaturizeNotification]
        observers = names.map { name in
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { _ in
                MainActor.assumeIsolated { AvatarActivity.shared.update() }
            }
        }
        update()
    }

    func setCanIdleOverride(_ overrideValue: Bool?) {
        overrideCanIdle = overrideValue
        update()
    }

    func update() {
        if let overrideCanIdle {
            if overrideCanIdle != canIdle { canIdle = overrideCanIdle }
            return
        }
        guard let app = NSApp else { canIdle = true; return }
        let visible = app.windows.contains { $0.isVisible && $0.canBecomeMain && $0.occlusionState.contains(.visible) && !$0.isMiniaturized }
        let next = app.isActive && visible
        if next != canIdle { canIdle = next }
    }
}

/// Successful replies publish a short-lived, presentation-only reaction. Never saved to the bot or store.
@MainActor final class AvatarReactions: ObservableObject {
    static let shared = AvatarReactions()
    static let celebrationDuration = AvatarCompletions.duration
    static let completionCooldown = AvatarCompletions.cooldown
    @Published private(set) var completions: [UUID: Date] = [:]
    private var rule = AvatarCompletions()
    /// One counter for each bot, so a finished step draws only that bot again.
    @Observable @MainActor final class Steps { fileprivate(set) var finished = 0 }
    private var steps: [UUID: Steps] = [:]

    func steps(of bot: UUID) -> Steps {
        if let known = steps[bot] { return known }
        let made = Steps(); steps[bot] = made
        return made
    }

    /// One finished step is one hop.
    func stepFinished(_ bot: UUID) { steps(of: bot).finished += 1 }

    func completed(_ bot: Bot, now: Date = .now) {
        if rule.completed(bot.id.uuidString.lowercased(), now: now) { completions[bot.id] = now }
    }
}
