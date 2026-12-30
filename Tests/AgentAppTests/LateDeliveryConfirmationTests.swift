import Foundation
import Testing
@testable import AgentApp

/// What the mock server answers now; it reads it off the main actor.
private final class ServedState: @unchecked Sendable {
    private let lock = NSLock()
    private var value: String
    init(_ value: String) { self.value = value }
    var current: String {
        get { lock.withLock { value } }
        set { lock.withLock { value = newValue } }
    }
}

/// #todo-8305: a busy agent took a card answer 73 s after it was handed over. The chat said "No reply received" for good,
/// and the bot on the message box "waits for you", while that answer ran and a follow-up was queued behind it.
@MainActor @Suite struct LateDeliveryConfirmationTests {
    private func fixture() -> (store: AppStore, bot: Bot) {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Quill", backend: .herdr)
        store.bots = [bot]
        return (store, bot)
    }

    private func exchange(_ text: String, task: Int, bot: Bot, server: String, delivery: HerdrMessageDelivery) -> (user: ChatMessage, reply: ChatMessage, receipt: HerdrDeliveryReceipt) {
        let user = ChatMessage(role: .user, content: text, metadata: [AppStore.herdrTaskIDKey: "\(server):\(task)",
                                                                      HerdrMessageDelivery.key: delivery.rawValue])
        let reply = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
        let turn = HerdrClient.Turn(core: "", address: "", createdMs: 0, after: task - 1, launched: false, personQueued: true, taskID: task)
        var receipt = HerdrDeliveryReceipt(server: server, turn: turn, text: text)
        receipt.botID = bot.id
        reply.deliveryReceipt = receipt
        return (user, reply, receipt)
    }

    private func standing(of bot: Bot, in store: AppStore) -> ChatStanding {
        ChatStanding(store.facts(for: .bot(bot), draft: "", now: Date(timeIntervalSince1970: 1_800_000_000)))
    }

    @Test func anUnconfirmedDeliveryIsReadAgainUntilTheWorkspaceCorrectsIt() async throws {
        let (store, bot) = fixture()
        let state = ServedState("unconfirmed")
        let path = "/api/bots/\(bot.id.uuidString.lowercased())/messages/41"
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case path: return (200, ["core": "c", "address": "h1", "created_ms": 42, "state": state.current])
            case "/api/history/c/h1/42":
                return (200, ["items": [["id": 41, "kind": "task", "state": state.current, "text": "Leave it as it is"]]])
            default: return (404, [:])
            }
        }
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        let answer = exchange("Leave it as it is", task: 41, bot: bot, server: server.id, delivery: .queued)
        bot.messages = [answer.user, answer.reply]

        #expect(await store.checkRecoveredReply(answer.receipt, bot: bot, row: answer.reply))
        #expect(HerdrMessageDelivery(answer.user) == .unconfirmed)
        #expect(answer.reply.deliveryReceipt == answer.receipt, "the app keeps reading")

        state.current = "sent"
        #expect(await store.checkRecoveredReply(answer.receipt, bot: bot, row: answer.reply))
        #expect(HerdrMessageDelivery(answer.user) == .sent)
        #expect(store.turns.herdrDeliveryNotices[bot.id] == nil)
    }

    @Test func anUnconfirmedDeliveryIsGivenUpAfterTheWindow() async throws {
        let (store, bot) = fixture()
        let path = "/api/bots/\(bot.id.uuidString.lowercased())/messages/41"
        let http = MockHTTPProtocol.serve { request in
            guard request.url?.path == path else { return (404, [:]) }
            return (200, ["core": "c", "address": "h1", "created_ms": 42, "state": "unconfirmed"])
        }
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        let answer = exchange("Leave it as it is", task: 41, bot: bot, server: server.id, delivery: .queued)
        bot.messages = [answer.user, answer.reply]
        let start = Date(timeIntervalSince1970: 1_800_000_000)
        store.now = { start }
        #expect(await store.checkRecoveredReply(answer.receipt, bot: bot, row: answer.reply))
        store.now = { start.addingTimeInterval(AppStore.lateConfirmationWindow) }
        #expect(await !store.checkRecoveredReply(answer.receipt, bot: bot, row: answer.reply))
        #expect(HerdrMessageDelivery(answer.user) == .unconfirmed && answer.reply.deliveryReceipt == nil)
    }

    @Test func aReplyLinkedToAnUnconfirmedTaskCounts() throws {
        let (_, bot) = fixture()
        let receipt = exchange("First", task: 41, bot: bot, server: "s", delivery: .queued).receipt
        func resolve(_ rows: String) throws -> HerdrDeliveryReceipt.Outcome {
            let decoder = JSONDecoder()
            decoder.keyDecodingStrategy = .convertFromSnakeCase
            return receipt.resolve(try decoder.decode([HerdrClient.Item].self, from: Data(rows.utf8)))
        }
        let task = #"{"id":41,"kind":"task","state":"unconfirmed","text":"First"}"#
        guard case .unresolved = try resolve("[\(task)]") else { Issue.record("Nothing confirms it"); return }
        guard case .answered(let reply, _) = try resolve(#"[\#(task),{"id":45,"kind":"reply","reply_to_id":41,"text":"Done"}]"#)
        else { Issue.record("The reply proves the delivery"); return }
        #expect(reply.id == 45)
    }

    @Test func aQueuedMessageStopsAnOlderFailureFromAskingForThePerson() {
        let (store, bot) = fixture()
        let old = ChatMessage(role: .user, content: "When is the first cut ready?")
        let failed = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: old.id.uuidString, TurnKey.why: "error"], turnState: .notSent)
        bot.messages = [old, failed]
        let stuck = standing(of: bot, in: store)
        #expect(stuck.place == .needsYou)
        #expect(stuck.status(of: bot.name, sleeping: false) == TurnKey.notSentLabel, "the bot asked nothing")

        let next = exchange("With the other voice", task: 42, bot: bot, server: store.herdrServer(for: bot).id, delivery: .queued)
        next.reply.checkingSavedReply = true
        bot.messages += [next.user, next.reply]
        #expect(store.hasMessageUnderway(bot) && store.need(of: .bot(bot)) == nil)
        #expect(standing(of: bot, in: store).place != .needsYou)
        #expect(store.needsAttention(bot), "Needs Attention still lists the message that was not sent")

        next.reply.deliveryReceipt = nil
        next.reply.checkingSavedReply = false
        #expect(!store.hasMessageUnderway(bot) && standing(of: bot, in: store).place == .needsYou)
    }

    @Test func onlyAQuestionSaysThatTheBotWaits() {
        let waits = L10n.tr("%@ waits for you", "Quill")
        let card = ChatStanding(ChatFacts(need: .card(.choice, title: "Which voice?", since: .distantPast)))
        #expect(card.status(of: "Quill", sleeping: false) == waits)
        let lost = ChatStanding(ChatFacts(need: .unfinished(detail: "Delivery unconfirmed", since: nil)))
        #expect(lost.status(of: "Quill", sleeping: false) == "Delivery unconfirmed")
    }

    /// "Add to this answer" is offered only where a running turn takes another message.
    @Test(arguments: [("agy_acp", false), ("claude_stream", false), ("codex_rpc", true), (nil, true)] as [(String?, Bool)])
    func aTurnThatTakesNoMessageOffersTheQueue(transport: String?, steers: Bool) async {
        let (store, bot) = fixture()
        let name = bot.herdrAgentName
        let http = MockHTTPProtocol.serve { request in
            guard request.url?.path == "/api/workspace" else { return (404, [:]) }
            var agent: [String: Any] = ["address": "h1", "created_ms": 1, "name": name, "state": "live", "ready": true,
                                        "status": ["state": "working"], "active_human_task": 41]
            if let transport { agent["turn_transport"] = transport }
            return (200, ["core": "c", "templates": [], "agents": [agent], "current_turn_steer": true, "task_statuses": [],
                          "helper_session_parents": [], "archived_helper_parents": []])
        }
        let server = HerdrServer(id: store.herdrServer(for: bot).id, name: "Test", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        await store.refreshHerdrHelpers(on: server.id)
        #expect(store.isWorking(bot) && store.canStop(in: bot))
        #expect((store.herdrPresence(for: bot)?.steerableSession != nil) == steers)
    }
}
