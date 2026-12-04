import Foundation
import Testing
@testable import AgentApp

// The team history import finds the rows it already has from an index per page, not a scan per item
// (performance audit 2026-12-04, #12).

@MainActor @Suite struct TeamHistoryRowsTests {
    @Test func teamHistoryFindsRowsItHasWithoutScanning() {
        let entry = { (id: Int) in ChatMessage(role: .assistant, content: "Entry \(id)", metadata: ["herdrTeamEntry": "box:\(id)"]) }
        let bot = Bot(name: "Reader", messages: (0..<200).map(entry))
        bot.messages.insert(ChatMessage(role: .assistant, content: "Journal", metadata: ["herdrJournal": "box:j1 box:j2"]), at: 50)
        var index = TeamHistoryRows()
        func linear(_ entry: String, _ journal: String?) -> ChatMessage? {
            bot.messages.first { row in
                row.metadata["herdrTeamEntry"] == entry || journal.map { row.metadata["herdrJournal"]?.split(separator: " ").contains(Substring($0)) == true } == true
            }
        }
        for (entry, journal) in [("box:7", nil), ("box:199", "box:j2"), ("box:900", "box:j1"), ("box:900", nil), ("box:120", "box:j9"), ("box:10", "box:j2")] as [(String, String?)] {
            #expect(index.existing(in: bot, entry: entry, journal: journal) === linear(entry, journal))
        }
        #expect(index.builds == 1)

        let added = ChatMessage(role: .assistant, content: "New", metadata: ["herdrTeamEntry": "box:500", "herdrJournal": "box:j5"])
        let before = bot.historyRevision
        bot.messages.insert(added, at: 3)
        index.inserted(added, in: bot, revisionBefore: before)
        #expect(index.existing(in: bot, entry: "box:500", journal: nil) === added && index.existing(in: bot, entry: "box:501", journal: "box:j5") === added)
        #expect(index.builds == 1, "a row the import added itself joins the index")

        // Rows changed by anything else: the index is built again.
        bot.messages.append(entry(700))
        #expect(index.existing(in: bot, entry: "box:700", journal: nil) === bot.messages.last && index.builds == 2)
    }
}
