import Foundation
import Testing
@testable import AgentApp

/// Sessions that run without a terminal (`interactive: false`), and the rows that say why a Claude turn failed.
@MainActor @Suite struct StructuredSessionTests {
    private static let error = "Claude Code ended this turn with an error (overloaded_error): Overloaded"

    private func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(type, from: Data(json.utf8))
    }

    private func agent(_ extra: String = "", state: String = "idle") throws -> HerdrClient.Agent {
        try decode(HerdrClient.Agent.self, #"{"address":"t1","created_ms":5,"name":"x","state":"live","template":"claude","status":{"state":"\#(state)"}\#(extra)}"#)
    }

    @Test func anAgentSaysWhetherItHasATerminal() throws {
        let stream = try agent(#","turn_transport":"claude_stream","interactive":false"#)
        #expect(stream.turnTransport == "claude_stream" && stream.interactive == false && !stream.hasTerminal)
        #expect(stream.transportLabel == "Claude stream (background)")

        let pty = try agent(#","interactive":true"#)
        #expect(pty.hasTerminal && pty.turnTransport == nil)

        let older = try agent()
        #expect(older.interactive == nil && older.turnTransport == nil && older.hasTerminal, "an older server's sessions all have a terminal")
    }

    @Test func readingsAndPresenceFollowTheSession() throws {
        let stream = try agent(#","turn_transport":"claude_stream","interactive":false"#), older = try agent()
        func reading(_ agent: HerdrClient.Agent?) -> HerdrAgentReading {
            HerdrAgentReading(templates: [], ownTemplate: nil, sharedTemplate: nil, ownModel: nil, offered: [], agent: agent)
        }
        #expect(!reading(stream).hasTerminal && reading(older).hasTerminal && reading(nil).hasTerminal)

        let bot = Bot(name: "Jarvis", backend: .herdr)
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = store.herdrServer(for: bot)
        let background = HerdrAgentPresence(server: server, agent: stream), terminal = HerdrAgentPresence(server: server, agent: older)
        #expect(!background.hasTerminal && terminal.hasTerminal && HerdrAgentPresence(server: server, agent: nil).hasTerminal)
        #expect(!background.structurallyEquals(terminal))
    }

    @Test func theActivityViewNamesTheStateAndShowsTheNewestMessages() throws {
        let working = try agent(state: "working"), idle = try agent(), failed = try agent(state: "error")
        #expect(StructuredSessionActivity.statusLine(working, ended: false) == "Working")
        #expect(StructuredSessionActivity.statusLine(idle, ended: false) == "Idle")
        #expect(StructuredSessionActivity.statusLine(failed, ended: false) == "Stopped with an error")
        #expect(StructuredSessionActivity.statusLine(working, ended: true) == "Ended")

        let log = HerdrClient.HelperLog(tasks: [.init(id: 1, kind: "task", text: "a"), .init(id: 3, kind: "task", text: "b")],
                                        replies: [.init(id: 2, kind: "reply", text: "one"), .init(id: 4, kind: "reply", text: " ")])
        #expect(StructuredSessionActivity.recent(log, limit: 2).map(\.id) == [2, 3], "an empty row is left out")
    }

    @Test func theRenewNoteSaysWhatHappenedToTheSession() throws {
        let stream = try agent(#","turn_transport":"claude_stream","interactive":false"#)
        func note(_ agent: HerdrClient.Agent?, core: String = "c1") -> String {
            var after = HerdrAgentReading(templates: [], ownTemplate: nil, sharedTemplate: nil, ownModel: nil, offered: [], agent: agent)
            after.core = core
            return HerdrAgentControls.renewedNote(model: "Opus", session: stream.ref, core: "c1", after: after)
        }
        let waits = HerdrAgentControls.renewNote(model: "Opus")
        #expect(note(stream) == waits, "the kept session renews with the next message")
        #expect(note(stream, core: "c2") != waits && note(nil) != waits && note(nil) != note(stream, core: "c2"))
        #expect(HerdrAgentControls.renewedNote(model: "Opus", session: stream.ref, core: "c1", after: nil) != waits, "nothing is promised unread")
    }

    @Test func aClaudeErrorRowIsToldApartFromAReply() throws {
        let row = try decode(HerdrClient.Item.self, #"{"id":2,"kind":"reply","text":"x","state":"received","detail":"Claude Code error"}"#)
        #expect(row.isClaudeError)
        #expect(!HerdrClient.Item(id: 2, kind: "reply", text: "x").isClaudeError)
        #expect(!HerdrClient.Item(id: 2, kind: "task", text: "x", detail: "Claude Code error").isClaudeError)

        var failed = HerdrTurnFollower(after: 0)
        #expect(!failed.endedInClaudeError)
        failed.take(rows: [.init(id: 1, kind: "task", text: "a", state: "sent"), row])
        #expect(failed.endedInClaudeError && failed.judgeSaved(now: .now) == .reply("x"))
        failed.take(rows: [.init(id: 3, kind: "reply", text: "an answer")])
        #expect(!failed.endedInClaudeError, "a turn that also answered is a reply")
    }

    @Test func theJournalMarksErrorRowsNewAndKnown() throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Jarvis", backend: .herdr)
        store.bots = [bot]
        let server = store.herdrServer(for: bot)
        // The bots' feed brought this one without its kind.
        bot.messages = [ChatMessage(role: .assistant, content: Self.error, createdAt: Date(timeIntervalSince1970: 1_700_000_002),
                                    metadata: ["herdrJournal": "\(server.id):2"], turnState: .finished)]
        let items: [HerdrClient.Item] = [
            .init(id: 1, kind: "task", text: "First", state: "sent", isUserMessage: true, atMs: 1_700_000_001_000),
            .init(id: 2, kind: "reply", text: Self.error, detail: HerdrClient.Item.claudeErrorDetail, replyToId: 1, atMs: 1_700_000_002_000),
            .init(id: 3, kind: "task", text: "Second", state: "sent", isUserMessage: true, atMs: 1_700_000_003_000),
            .init(id: 4, kind: "reply", text: Self.error, detail: HerdrClient.Item.claudeErrorDetail, replyToId: 3, atMs: 1_700_000_004_000),
            .init(id: 5, kind: "task", text: "Third", state: "sent", isUserMessage: true, atMs: 1_700_000_005_000),
            .init(id: 6, kind: "reply", text: "Done.", replyToId: 5, atMs: 1_700_000_006_000)
        ]
        let session = HerdrClient.BotJournalSession(core: "c", address: "t1", createdMs: 5)
        #expect(store.mergeJournalTail(items, session: session, reachesStart: true, into: bot, server: server))
        func row(_ id: Int) -> ChatMessage? { bot.messages.first { $0.metadata["herdrJournal"] == "\(server.id):\(id)" } }
        #expect(row(2)?.isClaudeError == true && row(4)?.isClaudeError == true && row(6)?.isClaudeError == false)
        #expect(bot.messages.filter { $0.role == .assistant }.count == 3)
    }

    @Test func onlyTheFailedPartOfASplitReplyIsMarked() {
        let first = ChatMessage(role: .assistant, content: "Working on it.", metadata: [TurnKey.part: "1"])
        let last = ChatMessage(role: .assistant, content: Self.error, metadata: [TurnKey.part: "2"])
        #expect(!first.markClaudeError() && !first.isClaudeError)
        #expect(last.markClaudeError() && last.isClaudeError && !last.markClaudeError())
    }
}
