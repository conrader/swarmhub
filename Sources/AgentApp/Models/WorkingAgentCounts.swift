import Foundation

/// How many agents work on one server now: the bots at a turn of their own, and the helpers at a task
/// (`AppStore.workingAgents(on:)`). The message box shows it beside the server's load.
struct WorkingAgentCounts: Equatable, Sendable {
    let bots: Int
    let helpers: Int

    var total: Int { bots + helpers }

    /// "6 (2b · 4h)", or a plain "0" while nobody works.
    func wideText(locale: String? = nil) -> String {
        guard total > 0 else { return narrowText }
        return L10n.tr("%lld (%lldb · %lldh)", Int64(total), Int64(bots), Int64(helpers), locale: locale)
    }

    /// The total alone. It leads the wide text too, so the number stays when the room for the rest goes.
    var narrowText: String { String(total) }

    /// The tooltip and VoiceOver: "Working now: 2 bots, 4 helpers, 6 total".
    func summary(locale: String? = nil) -> String {
        switch (bots, helpers) {
        case (1, 1):
            L10n.tr("Working now: 1 bot, 1 helper, 2 total", locale: locale)
        case (1, _):
            L10n.tr("Working now: 1 bot, %lld helpers, %lld total", Int64(helpers), Int64(total), locale: locale)
        case (_, 1):
            L10n.tr("Working now: %lld bots, 1 helper, %lld total", Int64(bots), Int64(total), locale: locale)
        default:
            L10n.tr("Working now: %lld bots, %lld helpers, %lld total", Int64(bots), Int64(helpers), Int64(total), locale: locale)
        }
    }

    /// The row in the usage popover: "Bots: 2 · Helpers: 4 · Total: 6".
    func breakdown(locale: String? = nil) -> String {
        L10n.tr("Bots: %lld · Helpers: %lld · Total: %lld", Int64(bots), Int64(helpers), Int64(total), locale: locale)
    }
}
