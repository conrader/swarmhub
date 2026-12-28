import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// What the served roster says; the mock server reads it off the main actor.
private final class LeftOverCommand: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false
    var runs: Bool {
        get { lock.withLock { value } }
        set { lock.withLock { value = newValue } }
    }
}

/// The list and the bot on the message box said "Its helpers are working", for up to a day, while Details said "No
/// active helpers." (#todo-6682). The words also stood for the bot's own agent, a helper counted for as long as its
/// terminal was open, and an agent counted for as long as a command its finished turn left behind ran.
@MainActor @Suite struct HelpersWorkingStatusTests {
    private let parent = HerdrClient.AgentRef(address: "t1", createdMs: 1)
    private let helpersLine = L10n.tr("Its helpers are working")

    private func fixture() -> (store: AppStore, bot: Bot) {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Oskar", backend: .herdr)
        store.bots = [bot]
        store.helperRosters[store.herdrServer(for: bot).id] = .available(unattributed: 0)
        store.herdrHelperReads[HerdrHelperParent(botID: bot.id)] = .polled
        return (store, bot)
    }

    private func standing(of bot: Bot, in store: AppStore) -> ChatStanding {
        ChatStanding(store.facts(for: .bot(bot), draft: "", now: Date(timeIntervalSince1970: 1_800_000_000)))
    }

    /// What Details shows under Active helpers for this bot.
    private func details(of bot: Bot, in store: AppStore) -> HerdrHelperOverview {
        HerdrActiveHelpersSection.scopedOverview(store.herdrHelperOverview, for: bot, on: store.herdrServer(for: bot))
    }

    private func show(_ helpers: [HerdrClient.Helper], of bot: Bot, in store: AppStore) {
        store.herdrLive(.helpers(.init(core: "c", parent: parent, helpers: helpers)), botID: bot.id)
    }

    /// The screenshot: another bot's message keeps the bot's own agent busy, and it has no helpers.
    @Test func theBotsOwnTurnIsNotCalledItsHelpers() {
        let (store, bot) = fixture()
        let agent = HerdrClient.Agent(address: "t1", name: bot.herdrAgentName, state: "live", createdMs: 1, template: nil,
                                      status: .init(state: "working"))
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: store.herdrServer(for: bot), agent: agent)

        #expect(details(of: bot, in: store).confirmedEmpty)
        #expect(!store.hasWorkingHelper(bot) && store.isWorking(bot), "the bot itself works")
        let shown = standing(of: bot, in: store)
        #expect(shown.place == .working && shown.sentence == L10n.tr("Working"))
    }

    /// A helper whose terminal is still open, but which works no more, keeps nothing in Working.
    @Test func aHelperThatStoppedWorkingDoesNotKeepTheBotWorking() {
        let (store, bot) = fixture()
        let stale: [(status: String, openTask: Bool?)] = [("done", false), ("idle", false), ("blocked", nil), ("error", nil), ("done", nil)]
        for (status, openTask) in stale {
            show([.init(address: "h1", createdMs: 2, name: "Scout", openTask: openTask, state: "live",
                        status: .init(state: status), answered: false)], of: bot, in: store)
            #expect(details(of: bot, in: store).confirmedEmpty, "\(status)")
            #expect(!store.hasWorkingHelper(bot) && !store.isWorking(bot), "\(status)")
            #expect(!store.activeCodingBotIDs().contains(bot.id), "\(status)")
            let shown = standing(of: bot, in: store)
            #expect(shown.place == .resting && shown.sentence != helpersLine, "\(status)")
            #expect(store.herdrHasUnansweredHelpers(bot), "a model switch or a move still waits for its answer")
        }
    }

    /// While a helper works every surface says so, and all of them stop with its answer.
    @Test func aWorkingHelperShowsEverywhereUntilItAnswers() {
        let (store, bot) = fixture()
        var helper = HerdrClient.Helper(address: "h1", createdMs: 2, name: "Scout", openTask: true, state: "live",
                                        status: .init(state: "working"), answered: false)
        show([helper], of: bot, in: store)
        #expect(details(of: bot, in: store).rows.map(\.helper.name) == ["Scout"])
        #expect(store.hasWorkingHelper(bot))
        #expect(standing(of: bot, in: store).place == .working && standing(of: bot, in: store).sentence == helpersLine)

        helper.answered = true
        helper.openTask = false
        show([helper], of: bot, in: store)
        #expect(details(of: bot, in: store).confirmedEmpty)
        #expect(!store.hasWorkingHelper(bot) && standing(of: bot, in: store).place == .resting)
    }

    /// #todo-7091: CarSpeak rested while the row under it said that its sub-agent worked. The place and the row follow
    /// the same listing, also while the server does not answer, and both let go when the sub-agent has ended.
    @Test func aBotNeverRestsOverASubAgentDrawnAsWorking() {
        let (store, bot) = fixture()
        let root = HerdrHelperParent(botID: bot.id)
        func listing(_ state: String, completedMs: Int64? = nil) -> HerdrClient.Helpers {
            let thread = HerdrClient.NativeThread(id: "sub", parent: "session", runtime: .claude, name: "general-purpose", model: nil,
                                                  createdMs: 1, completedMs: completedMs, state: state, task: "Look around", reply: "")
            return .init(core: "c", parent: parent, helpers: [], claudeThreads: [thread])
        }
        func drawnAsWorking() -> Bool { store.sessionRows(under: root, for: bot).contains(where: \.isWorking) }

        store.herdrLive(.helpers(listing("working")), botID: bot.id)
        #expect(drawnAsWorking() && store.hasWorkingHelper(bot) && standing(of: bot, in: store).place == .working)

        store.herdrLive(.helpers(nil), botID: bot.id)
        #expect(store.herdrHelperReads[root] == .unavailable && drawnAsWorking(), "a failed read keeps the last rows")
        #expect(store.hasWorkingHelper(bot) && standing(of: bot, in: store).place == .working)
        #expect(standing(of: bot, in: store).sentence == helpersLine)

        for state in ["answered", "finished", "stopped"] {
            store.herdrLive(.helpers(listing("working")), botID: bot.id)
            store.herdrLive(.helpers(listing(state, completedMs: 2)), botID: bot.id)
            #expect(!drawnAsWorking() && !store.hasWorkingHelper(bot), "\(state)")
            #expect(standing(of: bot, in: store).place == .resting, "\(state)")
        }
    }

    /// Core says `working` for as long as a command of a finished turn runs. The workspace marks that, and the bot
    /// leaves Working at the next poll, Stop and "Add to this answer" with it. A new turn brings them back.
    @Test func aLeftOverBackgroundCommandDoesNotKeepTheBotWorking() async {
        let (store, bot) = fixture()
        let name = bot.herdrAgentName
        let command = LeftOverCommand()
        let http = MockHTTPProtocol.serve { request in
            guard request.url?.path == "/api/workspace" else { return (404, [:]) }
            var agent: [String: Any] = ["address": "t1", "created_ms": 1, "name": name, "state": "live", "ready": true,
                                        "status": ["state": "working"]]
            if command.runs { agent["background_only"] = true }
            return (200, ["core": "c", "templates": [], "agents": [agent], "current_turn_steer": true, "task_statuses": [],
                          "helper_session_parents": [], "archived_helper_parents": []])
        }
        let server = HerdrServer(id: store.herdrServer(for: bot).id, name: "Test", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }

        for (leftOver, works) in [(false, true), (true, false), (false, true)] {
            command.runs = leftOver
            await store.refreshHerdrHelpers(on: server.id)
            #expect(store.herdrTerminalSession(for: bot) == parent, "the session stays")
            #expect(store.isWorking(bot) == works && store.canStop(in: bot) == works)
            #expect((store.herdrPresence(for: bot)?.steerableSession != nil) == works)
            #expect(standing(of: bot, in: store).place == (works ? .working : .resting))
        }
    }

    /// #todo-6702: a script is listed under its bot, and changes nothing else about it.
    @Test func aBackgroundCommandIsListedAndIsNotAHelper() async {
        let (store, bot) = fixture()
        let name = bot.herdrAgentName
        let scripts = LeftOverCommand()
        let http = MockHTTPProtocol.serve { request in
            guard request.url?.path == "/api/workspace" else { return (404, [:]) }
            var agent: [String: Any] = ["address": "t1", "created_ms": 1, "name": name, "state": "live", "ready": true,
                                        "status": ["state": "working"], "background_only": true]
            if scripts.runs { agent["background_commands"] = [["id": "b1", "command": "npm run dev", "summary": "Dev server", "started_ms": 1_000], ["id": "b2", "command": ""]] }
            return (200, ["core": "c", "templates": [], "agents": [agent], "helper_session_parents": [], "archived_helper_parents": []])
        }
        let server = HerdrServer(id: store.herdrServer(for: bot).id, name: "Test", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }

        for runs in [true, false] {
            scripts.runs = runs
            let before = store.herdrPolling.botBox(for: bot.id).presenceRevision
            await store.refreshHerdrHelpers(on: server.id)
            let commands = store.backgroundCommands(of: bot)
            #expect(commands.map(\.command) == (runs ? ["npm run dev", ""] : []))
            #expect(commands.map(\.label) == (runs ? ["Dev server", L10n.tr("Background command")] : []))
            #expect(store.herdrPolling.botBox(for: bot.id).presenceRevision != before, "the sidebar draws the change")
            #expect(!store.hasWorkingHelper(bot) && !store.isWorking(bot) && !store.canStop(in: bot))
            #expect(details(of: bot, in: store).rows.isEmpty && store.sidebarRoots(for: bot).isEmpty)
            #expect(standing(of: bot, in: store).place == .resting && standing(of: bot, in: store).sentence != helpersLine)
            #expect(commands.first?.elapsed(at: Date(timeIntervalSince1970: 61)) == (runs ? 60 : nil))
            #expect(commands.last?.elapsed(at: Date()) == nil, "nobody saw it start")
        }
    }

    /// #todo-7026: a row says what the script does, and the tooltip keeps the command. An older server sends no summary.
    @Test func aBackgroundCommandReadsAsWhatItDoes() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let commands = try decoder.decode([HerdrClient.BackgroundCommand].self, from: Data(#"""
            [{"id":"b1","command":"ssh -o BatchMode=yes mini-m4 ./release-preflight.sh","summary":"Check the release on the Mac mini"},
             {"id":"b2","command":"ssh -o BatchMode=yes mini-m4 ./release-preflight.sh","started_ms":7},
             {"id":"b3","command":""}]
            """#.utf8))
        let command = "ssh -o BatchMode=yes mini-m4 ./release-preflight.sh", unknown = L10n.tr("Background command")
        #expect(commands.map(\.label) == ["Check the release on the Mac mini", "Running release-preflight.sh on mini-m4", unknown])
        #expect(commands.map(\.tooltip) == ["Check the release on the Mac mini\n\n" + command,
                                            "Running release-preflight.sh on mini-m4\n\n" + command, unknown])
    }

    @Test func aBackgroundCommandTakesUpToTwoLines() {
        func height(_ summary: String) -> CGFloat {
            let command = HerdrClient.BackgroundCommand(id: "b1", command: "make", startedMs: 1_000, summary: summary)
            return NSHostingView(rootView: SidebarCommandRow(command: command).frame(width: 236)).fittingSize.height
        }
        let sentence = "Check the release on the Mac mini before it goes out"
        let one = height("Dev server"), two = height(sentence)
        #expect(abs(one - SidebarCommandRow.height) < 2 && two > one + 6, "\(one) \(two)")
        #expect(height(Array(repeating: sentence, count: 6).joined(separator: ", ")) == two, "never a third line")
    }

    @Test func foldedRowsAreCountedByWhatTheyAre() {
        #expect(SidebarSessionCount.text(sessions: 1, working: 0, commands: 0) == "1 session")
        #expect(SidebarSessionCount.text(sessions: 2, working: 1, commands: 1) == "2 sessions, 1 working, 1 background command")
        #expect(SidebarSessionCount.text(sessions: 0, working: 0, commands: 2) == "2 background commands")
    }
}
