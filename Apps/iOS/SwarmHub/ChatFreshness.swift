import Foundation

/// What an open chat may show of its messages now.
enum ChatContent: Equatable {
    /// The server has not answered yet, and the messages kept on this phone may be old: show that they load.
    case loading
    /// The server confirmed the messages since the app came to the front, or the person was already reading them.
    case current
    /// The server does not answer: the messages kept on this phone, marked as saved earlier.
    case saved
}

/// One look at a chat, from opening it (or coming back to the app with it open) until leaving it.
struct ChatOpening: Equatable {
    /// The messages were on screen as current when the app came back to the front: they are refreshed in place.
    var reading = false
    /// The server takes too long, or failed twice in a row. One failure is common while a phone's network wakes up.
    private(set) var overdue = false
    private var failures = 0

    init(reading: Bool = false) { self.reading = reading }

    mutating func failed() {
        failures += 1
        if failures >= 2 { overdue = true }
    }

    mutating func waitedTooLong() { overdue = true }

    func content(confirmed: Bool, hasSavedMessages: Bool) -> ChatContent {
        if confirmed { return .current }
        if overdue { return hasSavedMessages ? .saved : .loading }
        return reading ? .current : .loading
    }
}

extension MobileStore {
    /// True when the server confirmed this chat's messages, and that the bot is still in this session, since the app
    /// came to the front.
    func isCurrent(_ botID: String) -> Bool {
        guard hasCurrentHistory(botID), let chat = chats[botID] else { return false }
        return knowsSessions || chat.liveFront == front
    }

    func hasCurrentHistory(_ botID: String) -> Bool { chats[botID]?.confirmedFront == front }

    /// True once the bot directory was read since the app came to the front: it names the session each bot is in.
    var knowsSessions: Bool { directoryFront == front }

    func chatContent(for botID: String) -> ChatContent {
        guard let opening = chatOpenings[botID] else {
            // The first frame of a chat that is just opening.
            return isCurrent(botID) && !isBehind(botID) ? .current : .loading
        }
        return opening.content(confirmed: isCurrent(botID), hasSavedMessages: chats[botID]?.hasServerMessages == true)
    }

    /// The bot list already knows a newer line than the chat read earlier in this run.
    func isBehind(_ botID: String) -> Bool {
        guard let chat = chats[botID], let last = bots.first(where: { $0.id == botID })?.last else { return false }
        return last.atMs > chat.newestServerAtMs
    }
}
