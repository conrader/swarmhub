import Foundation

/// What a helper's small avatar says about it, on the Mac and the iPhone. The face is its bot's; this is the ring
/// around it or the badge on its corner.
enum HelperMark: String, CaseIterable, Sendable {
    case working, answered, needsYou, failed, ended
    /// Starting or finishing: the face alone.
    case idle

    /// A helper as the workspace lists it. A live one that works, waits or failed says that before its earlier answer.
    static func helper(isLive: Bool, status: String?, answered: Bool) -> HelperMark {
        guard isLive else { return answered ? .answered : .ended }
        switch status {
        case "working": return .working
        case "blocked": return .needsYou
        case "error": return .failed
        default: return answered ? .answered : .idle
        }
    }

    /// A session that a helper started in its own program.
    static func thread(state: String) -> HelperMark {
        switch state {
        case "working": .working
        case "answered": .answered
        case "error": .failed
        default: .ended
        }
    }

    /// The badge on the face's bottom-right corner. Each has its own symbol, so that colour is never the only sign.
    var badge: String? {
        switch self {
        case .answered: "checkmark.circle.fill"
        case .needsYou: "exclamationmark.circle.fill"
        case .failed: "xmark.octagon.fill"
        case .ended: "stop.circle.fill"
        case .working, .idle: nil
        }
    }

    /// The face holds its bot's pose for the same state: eyes down at work, on the person when it needs them, shut at the end.
    var pose: AvatarPose { AvatarPose.of(isWaiting: self == .needsYou, isWorking: self == .working, isAsleep: self == .ended) }

    /// Seconds for one turn of the working ring; nil while nothing may move, when the same ring stands still.
    static func turn(preference: AvatarMotionPreference, reduceMotion: Bool, canMove: Bool) -> TimeInterval? {
        guard canMove, !reduceMotion else { return nil }
        switch preference {
        case .byContext: return 8
        case .calm: return 16
        case .off: return nil
        }
    }
}
