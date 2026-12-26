import Foundation

/// Where a mark is shown. Message authors and pickers stay still; visible conversational marks stay alive.
enum AvatarMotionContext: String, Sendable { case still, list, focus, showcase }

/// Settings → Appearance → Avatar motion.
enum AvatarMotionPreference: String, CaseIterable, Identifiable, Sendable {
    case byContext, calm, off
    var id: String { rawValue }
    var title: String {
        switch self { case .byContext: "By context"; case .calm: "Calm everywhere"; case .off: "Off" }
    }
    var caption: String {
        switch self {
        case .byContext: "Gentle breathing and blinking while browsing, slower working motion, and occasional completion reactions. No random jumps."
        case .calm: "Slower animation everywhere, with breathing and blinks, and no completion reactions."
        case .off: "Marks never move."
        }
    }
}

/// Scenarios are selected from real activity; hover remains attentive without triggering a hop.
enum AvatarMotionMode: String, CaseIterable, Sendable { case still, idle, hovered, working, waiting, celebrating, asleep }

/// A bot's pose is its state. It is held even where nothing may move (Reduce Motion, a hidden window).
enum AvatarPose: String, CaseIterable, Sendable {
    /// Looks around a little, breathes and blinks.
    case resting
    /// Looks down at its work.
    case working
    /// Looks straight at the person.
    case needsYou
    /// Eyes shut.
    case asleep

    static func of(isWaiting: Bool, isWorking: Bool, isAsleep: Bool) -> AvatarPose {
        if isWaiting { return .needsYou }
        if isWorking { return .working }
        return isAsleep ? .asleep : .resting
    }

    /// Where the eyes go; a resting bot keeps the side its place asks for.
    func facing(_ place: AvatarFacing) -> AvatarFacing {
        switch self { case .working: .down; case .needsYou: .forward; case .resting, .asleep: place }
    }
}

/// The avatar's relationship to its content, independent of animation and pointer position.
enum AvatarFacing: String, CaseIterable, Sendable {
    case forward, left, right, down
    /// A bot's avatar in a list row (the Mac sidebar, the phone's bot list) looks towards the row's text.
    static let sidebar = AvatarFacing.right
}

enum AvatarMotion {
    /// Accessibility wins, then approval, work, completion and hover. Idle never needs a pointer.
    static func resolve(context: AvatarMotionContext, isWorking: Bool, isHovered: Bool, reduceMotion: Bool, preference: AvatarMotionPreference,
                        isWaiting: Bool = false, isCelebrating: Bool = false, isAsleep: Bool = false) -> AvatarMotionMode {
        if context == .still || reduceMotion || preference == .off { return .still }
        if isWaiting { return .waiting }
        if isWorking { return .working }
        if isCelebrating && preference != .calm { return .celebrating }
        if isHovered && (preference != .calm || isAsleep) { return .hovered }
        if isAsleep { return .asleep }
        return .idle
    }

    /// What a bot's avatar does: a classic avatar never moves, and nothing moves while marks may not idle (the app is
    /// in the background or its window hidden); otherwise `resolve`. The Mac's `BotAvatar` and the phone's list share it.
    static func mode(look: AvatarLook, context: AvatarMotionContext, isWorking: Bool, isHovered: Bool, reduceMotion: Bool,
                     preference: AvatarMotionPreference, isWaiting: Bool = false, isCelebrating: Bool = false, isAsleep: Bool = false, canIdle: Bool) -> AvatarMotionMode {
        if case .classic = look { return .still }
        let resolved = resolve(context: context, isWorking: isWorking, isHovered: isHovered, reduceMotion: reduceMotion,
                               preference: preference, isWaiting: isWaiting, isCelebrating: isCelebrating, isAsleep: isAsleep)
        return canIdle ? resolved : .still
    }
}

/// A successful reply's short reaction: `duration` long, at most one per bot within `cooldown`. Presentation only.
struct AvatarCompletions: Sendable {
    static let duration: TimeInterval = 2
    static let cooldown: TimeInterval = 15
    private var last: [String: Date] = [:]

    /// Records a completion for `bot`; false while the previous one is still within the cooldown.
    mutating func completed(_ bot: String, now: Date = .now) -> Bool {
        if let previous = last[bot], now.timeIntervalSince(previous) < Self.cooldown { return false }
        last[bot] = now
        return true
    }
}
