import Foundation

/// Every visible string of the group panel's simple part. Same rules as `SimpleCopy`: plain words, "agents", never
/// "bots". The detail behind "Advanced" keeps its own words in `GroupRoutingDetails`.
enum InspectorCopy {
    static var advanced: String { L10n.tr("Advanced") }

    // Groups
    static var members: String { L10n.tr("Members") }
    static var groupName: String { L10n.tr("Group name") }
    static var rename: String { L10n.tr("Rename") }
    static func inThisChat(_ count: Int) -> String { L10n.tr("%lld in this chat", count) }
    static var owner: String { L10n.tr("Owner") }
    static var remove: String { L10n.tr("Remove") }
    static func removeHelp(_ name: String) -> String { L10n.tr("Remove %@ from the group", name) }
    static var addAgent: String { L10n.tr("Add bot") }
    static var mute: String { L10n.tr("Mute notifications") }
    static var close: String { L10n.tr("Close") }

    /// Static strings plus the functions with sample arguments; checked by the tests.
    static var all: [String] { [advanced, members, groupName, rename, inThisChat(3), owner, remove, removeHelp("Ada"), addAgent, mute, close] }
}
