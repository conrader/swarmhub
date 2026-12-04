import Foundation

/// The team history import's lookup of rows a chat already has, by history entry and journal id, built once per chat
/// for a page instead of scanning the chat for every item. A chat whose rows changed since is indexed again, except
/// for a row the import inserted itself (`inserted`), which joins the index.
struct TeamHistoryRows {
    private struct Rows {
        var revision: Int
        /// The first row with each entry, and the first holding each journal id.
        var entries: [String: ChatMessage] = [:], journals: [String: ChatMessage] = [:]

        mutating func add(_ row: ChatMessage) {
            if let entry = row.metadata["herdrTeamEntry"], entries[entry] == nil { entries[entry] = row }
            for id in row.metadata["herdrJournal"]?.split(separator: " ") ?? [] where journals[String(id)] == nil { journals[String(id)] = row }
        }
    }

    private var chats: [ObjectIdentifier: (bot: Bot, rows: Rows)] = [:]
    /// How often a chat was indexed (tests read it).
    private(set) var builds = 0

    private mutating func rows(of bot: Bot) -> Rows {
        if let kept = chats[ObjectIdentifier(bot)], kept.bot === bot, kept.rows.revision == bot.historyRevision { return kept.rows }
        builds += 1
        var rows = Rows(revision: bot.historyRevision)
        for row in bot.messages { rows.add(row) }
        chats[ObjectIdentifier(bot)] = (bot, rows)
        return rows
    }

    /// The first row of the chat with this entry or holding this journal id.
    mutating func existing(in bot: Bot, entry: String, journal: String?) -> ChatMessage? {
        let rows = rows(of: bot)
        let byEntry = rows.entries[entry], byJournal = journal.flatMap { rows.journals[$0] }
        if let byEntry, let byJournal, byEntry !== byJournal {
            // Both found, on different rows: the earlier one, as a scan from the start would find.
            return bot.messages.first { $0 === byEntry || $0 === byJournal }
        }
        return byEntry ?? byJournal
    }

    /// The import inserted `row`, found by neither its entry nor its journal id; the chat had `revisionBefore`.
    mutating func inserted(_ row: ChatMessage, in bot: Bot, revisionBefore: Int) {
        guard var kept = chats[ObjectIdentifier(bot)], kept.bot === bot, kept.rows.revision == revisionBefore else { return }
        kept.rows.add(row)
        kept.rows.revision = bot.historyRevision
        chats[ObjectIdentifier(bot)] = kept
    }
}
