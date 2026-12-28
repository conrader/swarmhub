import Foundation

/// How many agents work on one server now: the bots at a turn of their own, and the helpers at a task
/// (the Mac's `AppStore.workingAgents(on:)`, the phone's `BotListModel.workingAgents`). The message box shows it beside the server's load.
public struct WorkingAgentCounts: Equatable, Sendable {
    public let bots: Int
    public let helpers: Int

    public init(bots: Int, helpers: Int) { self.bots = bots; self.helpers = helpers }

    public var total: Int { bots + helpers }

    /// "6 (2b · 4h)", or a plain "0" while nobody works.
    public func wideText(locale: String? = nil) -> String {
        guard total > 0 else { return narrowText }
        return SwarmHubL10n.tr("%lld (%lldb · %lldh)", Int64(total), Int64(bots), Int64(helpers), locale: locale)
    }

    /// The total alone. It leads the wide text too, so the number stays when the room for the rest goes.
    public var narrowText: String { String(total) }

    /// The tooltip and VoiceOver: "Working now: 2 bots, 4 helpers, 6 total".
    public func summary(locale: String? = nil) -> String {
        switch (bots, helpers) {
        case (1, 1):
            SwarmHubL10n.tr("Working now: 1 bot, 1 helper, 2 total", locale: locale)
        case (1, _):
            SwarmHubL10n.tr("Working now: 1 bot, %lld helpers, %lld total", Int64(helpers), Int64(total), locale: locale)
        case (_, 1):
            SwarmHubL10n.tr("Working now: %lld bots, 1 helper, %lld total", Int64(bots), Int64(total), locale: locale)
        default:
            SwarmHubL10n.tr("Working now: %lld bots, %lld helpers, %lld total", Int64(bots), Int64(helpers), Int64(total), locale: locale)
        }
    }

    /// The row in the usage popover: "Bots: 2 · Helpers: 4 · Total: 6".
    public func breakdown(locale: String? = nil) -> String {
        SwarmHubL10n.tr("Bots: %lld · Helpers: %lld · Total: %lld", Int64(bots), Int64(helpers), Int64(total), locale: locale)
    }
}
