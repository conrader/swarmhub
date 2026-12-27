import Foundation

/// A bot that has stood at a window in its terminal for an hour or longer: the mark on its row, and the terminal the
/// mark opens. The app presses nothing there: the person answers the window.
extension AppStore {
    /// The feed's reading for the server's bots, at every poll, so a mark comes when the hour is over and goes when the
    /// window does. An older server lists no windows and gets no marks.
    func applyBlockedWindows(_ windows: [HerdrBlockedWindow]?, on server: HerdrServer) {
        let listed = Dictionary((windows ?? []).map { ($0.bot.lowercased(), $0) }, uniquingKeysWith: { first, _ in first })
        let read = now()
        var stuck = herdrPolling.stuckWindows
        for bot in herdrBots(on: server) {
            stuck[bot.id] = listed[bot.id.uuidString.lowercased()].flatMap { HerdrStuckWindow($0, on: server, now: read) }
        }
        herdrPolling.setStuckWindows(stuck)
    }

    /// The window `bot` is stuck at on the server it is on now.
    func stuckWindow(of bot: Bot) -> HerdrStuckWindow? {
        guard let window = herdrPolling.botBox(for: bot.id).stuckWindow, window.server == herdrServer(for: bot).id else { return nil }
        return window
    }

    /// Opens the terminal the window is in, which need not be the bot's newest session.
    func openStuckWindow(of bot: Bot) {
        guard bots.contains(bot), let window = stuckWindow(of: bot) else { return }
        decisionTerminal = BotTerminalTarget(bot: bot, agent: window.agent)
    }
}
