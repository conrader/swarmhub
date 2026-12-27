import Foundation

/// The window or prompt a bot's own session stands at and cannot get past, as the history feed the app polls lists it
/// (`blocked_windows`; `HerdrWorkspace/src/bots/desk.rs`): since when, and the terminal it is open in. Foundation only.
struct HerdrBlockedWindow: Decodable, Sendable, Equatable {
    let bot: String
    let sinceMs: Int64
    let terminal: HerdrClient.AgentRef
}

/// A window a bot has stood at for so long that nobody seems to have seen it: the bot's row carries a mark.
struct HerdrStuckWindow: Sendable, Equatable {
    static let threshold: TimeInterval = 3600
    /// The server the terminal is on: a bot that moved since has nothing to open there.
    let server: String
    let agent: HerdrClient.AgentRef
    let since: Date

    /// nil while the window has been there for less than `threshold`.
    init?(_ window: HerdrBlockedWindow, on server: HerdrServer, now: Date) {
        let since = Date(timeIntervalSince1970: Double(window.sinceMs) / 1000)
        guard now.timeIntervalSince(since) >= Self.threshold else { return nil }
        self.server = server.id
        agent = window.terminal
        self.since = since
    }
}
