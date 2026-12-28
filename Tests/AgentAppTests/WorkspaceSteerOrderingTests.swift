import Foundation
import Testing
@testable import AgentApp

@MainActor struct WorkspaceSteerOrderingTests {
    private let serverID = HerdrServer.defaultID

    private func makeStore(url: URL? = nil) -> (AppStore, Bot, HerdrServer) {
        let store = AppStore(
            storeURL: url ?? temporaryStore(),
            autoStart: false,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        let bot = Bot(name: "Research", backend: .herdr)
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://127.0.0.1:9")
        store.saveHerdrServer(server, token: "fixture")
        store.bots = [bot]
        store.selectedBot = bot
        return (store, bot, server)
    }

    private func workspacePlaceholder(for user: ChatMessage, taskID: Int, bot: Bot, at date: Date) -> ChatMessage {
        let row = ChatMessage(
            role: .assistant,
            content: "",
            createdAt: date,
            metadata: [TurnKey.forUser: user.id.uuidString],
            turnState: .incomplete
        )
        let turn = HerdrClient.Turn(
            core: "core",
            address: "t1",
            createdMs: 1,
            after: taskID - 1,
            launched: false,
            personQueued: true,
            taskID: taskID
        )
        var receipt = HerdrDeliveryReceipt(server: serverID, turn: turn, text: user.content)
        receipt.botID = bot.id
        row.deliveryReceipt = receipt
        row.workspaceQuestion = user
        return row
    }

    private func acceptedSteer(
        _ text: String,
        taskID: Int?,
        bot: Bot,
        at date: Date,
        state: String = "server",
        origin: UUID? = nil,
        targetTask: Int? = nil,
        withStatus: Bool = true
    ) -> ChatMessage {
        var metadata: [String: String] = [
            SteerKey.steer: state,
            AppStore.Submission.server: serverID
        ]
        if let taskID {
            metadata[AppStore.herdrTaskIDKey] = AppStore.herdrTaskIDValue(serverID: serverID, taskID: taskID)
        }
        if let origin {
            metadata[TurnReplyText.origin] = origin.uuidString
        }
        if let targetTask {
            metadata[SteerKey.targetTask] = AppStore.herdrTaskIDValue(serverID: serverID, taskID: targetTask)
        }
        let msg = ChatMessage(role: .user, content: text, createdAt: date, metadata: metadata)
        if withStatus, let taskID {
            msg.workspaceStatus = HerdrClient.TaskStatus(
                bot: bot.id.uuidString.lowercased(),
                clientId: msg.id.uuidString,
                taskId: taskID,
                revision: "rev-\(taskID)",
                state: "steer_accepted",
                text: "Steer accepted.",
                final: false
            )
            msg.workspaceLine = "Steer accepted."
        }
        return msg
    }

    @Test func backToBackWorkspaceSteersStayBeforeCoveringReplyAcrossRestoreReconcileAndRestart() throws {
        let url = temporaryStore()
        let (store, bot, server) = makeStore(url: url)
        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let user = ChatMessage(
            role: .user,
            content: "Research topic",
            createdAt: t0,
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 64610)]
        )
        let placeholder = workspacePlaceholder(for: user, taskID: 64610, bot: bot, at: t0)
        let steer1 = acceptedSteer("Also check Q4", taskID: 64611, bot: bot, at: t0.addingTimeInterval(2), origin: placeholder.id, targetTask: 64610)
        let steer2 = acceptedSteer("Include sources", taskID: 64612, bot: bot, at: t0.addingTimeInterval(5.8), origin: placeholder.id, targetTask: 64610)
        bot.messages = [user, placeholder, steer1, steer2]

        let reply = HerdrClient.Item(
            id: 64613,
            kind: "reply",
            text: "Full research covering Q4 and sources.",
            replyToId: 64610,
            atMs: Int64((t0.timeIntervalSince1970 + 15) * 1000)
        )
        store.restoreSavedAnswer(reply, results: [], for: placeholder, in: bot, group: nil, serverID: serverID, journalCore: "core")

        // Main assertion: both steers appear BEFORE the reply that covers them,
        // their "Steer accepted." status is retired, and their receipts are marked read.
        #expect(bot.messages.map(\.id) == [user.id, steer1.id, steer2.id, placeholder.id])
        #expect(placeholder.content == "Full research covering Q4 and sources.")
        #expect(steer1.workspaceStatusLine == nil && steer2.workspaceStatusLine == nil)
        #expect(steer1.metadata[OutgoingMessageReceipt.readKey] == "1")
        #expect(steer2.metadata[OutgoingMessageReceipt.readKey] == "1")

        // Repeated journal reconcile must not reorder or duplicate rows.
        let session = HerdrClient.BotJournalSession(core: "core", address: "t1", createdMs: 1)
        let items: [HerdrClient.Item] = [
            .init(id: 64610, kind: "task", text: "Research topic", isUserMessage: true, clientMessageId: user.id.uuidString, atMs: Int64(t0.timeIntervalSince1970 * 1000)),
            .init(id: 64611, kind: "task", text: "Also check Q4", detail: "steer", isUserMessage: true, clientMessageId: steer1.id.uuidString, atMs: Int64((t0.timeIntervalSince1970 + 2) * 1000)),
            .init(id: 64612, kind: "task", text: "Include sources", detail: "steer", isUserMessage: true, clientMessageId: steer2.id.uuidString, atMs: Int64((t0.timeIntervalSince1970 + 5.8) * 1000)),
            reply
        ]
        #expect(!store.mergeJournalTail(items, session: session, reachesStart: true, into: bot, server: server))
        #expect(!store.mergeJournalTail(items, session: session, reachesStart: true, into: bot, server: server))
        #expect(bot.messages.map(\.id) == [user.id, steer1.id, steer2.id, placeholder.id])

        // Save, restart, reconcile again, and confirm stale server steer_accepted does not resurrect.
        store.save()
        let reopened = AppStore(storeURL: url, autoStart: false, keyStore: store.keyStore, defaults: store.defaults)
        let savedBot = try #require(reopened.bots.first { $0.id == bot.id })
        #expect(savedBot.messages.map(\.id) == [user.id, steer1.id, steer2.id, placeholder.id])
        #expect(!reopened.mergeJournalTail(items, session: session, reachesStart: true, into: savedBot, server: server))
        #expect(savedBot.messages.map(\.id) == [user.id, steer1.id, steer2.id, placeholder.id])

        let savedSteer1 = savedBot.messages[1]
        savedSteer1.projectWorkspaceStatus(
            HerdrClient.TaskStatus(
                bot: savedBot.id.uuidString.lowercased(),
                clientId: savedSteer1.id.uuidString,
                taskId: 64611,
                revision: "stale-rev",
                state: "steer_accepted",
                text: "Steer accepted.",
                final: false
            ),
            task: 64611,
            bot: savedBot.id,
            server: serverID,
            started: .now
        )
        #expect(savedSteer1.workspaceStatusLine == nil)
    }

    @Test func teamFeedPlaceholderDeliveryRepositionsReplyAfterCoveredSteers() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Research", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let user = ChatMessage(
            role: .user,
            content: "Research topic",
            createdAt: t0,
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 64610)]
        )
        let placeholder = workspacePlaceholder(for: user, taskID: 64610, bot: bot, at: t0)
        let steer1 = acceptedSteer("Steer one", taskID: 64611, bot: bot, at: t0.addingTimeInterval(2), origin: placeholder.id, targetTask: 64610)
        let steer2 = acceptedSteer("Steer two", taskID: 64612, bot: bot, at: t0.addingTimeInterval(4), origin: placeholder.id, targetTask: 64610)
        bot.messages = [user, placeholder, steer1, steer2]

        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "core", "agents": [], "templates": []])
            case "/api/bots":
                return (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [[
                    "id": 10,
                    "bot": botID,
                    "kind": "said",
                    "code": "person_reply",
                    "journal": 64613,
                    "reply_to_id": 64610,
                    "text": "Combined team feed answer.",
                    "at_ms": Int64((t0.timeIntervalSince1970 + 15) * 1000),
                    "unread": false,
                    "notify": false
                ]]
                let after = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "after" })?.value.flatMap(Int.init) ?? 0
                let slice = entries.filter { ($0["id"] as? Int ?? 0) > after }
                return (200, ["items": slice, "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]

        await store.syncTeam(server)

        #expect(bot.messages.map(\.id) == [user.id, steer1.id, steer2.id, placeholder.id])
        #expect(placeholder.content == "Combined team feed answer.")
        #expect(steer1.workspaceStatusLine == nil && steer2.workspaceStatusLine == nil)
        #expect(steer1.metadata[OutgoingMessageReceipt.readKey] == "1")
        #expect(steer2.metadata[OutgoingMessageReceipt.readKey] == "1")
    }

    @Test func unlinkedReplyAndInterveningUserTaskPreserveJournalOrder() {
        let (store, bot, server) = makeStore()
        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let session = HerdrClient.BotJournalSession(core: "core", address: "t1", createdMs: 1)

        // 1. Unlinked reply (replyToId == nil) inserted via mergeJournalTail appears after steers and retires them.
        let steerA = acceptedSteer("Routine steer", taskID: 70001, bot: bot, at: t0)
        bot.messages = [steerA]
        let unlinkedReply = HerdrClient.Item(
            id: 70002,
            kind: "reply",
            text: "Unlinked answer.",
            replyToId: nil,
            atMs: Int64((t0.timeIntervalSince1970 + 10) * 1000)
        )
        #expect(store.mergeJournalTail([unlinkedReply], session: session, reachesStart: true, into: bot, server: server))
        #expect(bot.messages.map(\.content) == ["Routine steer", "Unlinked answer."])
        #expect(steerA.workspaceStatusLine == nil && steerA.metadata[OutgoingMessageReceipt.readKey] == "1")

        // 2. Intervening non-steer user task preceding the reply in the journal:
        //    keep journal order between user messages, with the reply below both steer and later user message.
        let user1 = ChatMessage(
            role: .user,
            content: "Task 1",
            createdAt: t0.addingTimeInterval(20),
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 70010)]
        )
        let placeholder = workspacePlaceholder(for: user1, taskID: 70010, bot: bot, at: t0.addingTimeInterval(20))
        let steer1 = acceptedSteer("Mid-turn steer", taskID: 70011, bot: bot, at: t0.addingTimeInterval(22), origin: placeholder.id, targetTask: 70010)
        let user2 = ChatMessage(
            role: .user,
            content: "Second user question",
            createdAt: t0.addingTimeInterval(25),
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 70012)]
        )
        bot.messages = [user1, placeholder, steer1, user2]

        let coveringReply = HerdrClient.Item(
            id: 70013,
            kind: "reply",
            text: "Reply covering all.",
            replyToId: 70010,
            atMs: Int64((t0.timeIntervalSince1970 + 30) * 1000)
        )
        store.restoreSavedAnswer(coveringReply, results: [], for: placeholder, in: bot, group: nil, serverID: serverID, journalCore: "core")

        #expect(bot.messages.map(\.id) == [user1.id, steer1.id, user2.id, placeholder.id])
        #expect(steer1.metadata[OutgoingMessageReceipt.readKey] == "1")
        #expect(user2.metadata[OutgoingMessageReceipt.readKey] == nil)

        // Repeated journal reconcile stays stable with no duplicates or reordering.
        let tail: [HerdrClient.Item] = [
            .init(id: 70010, kind: "task", text: "Task 1", isUserMessage: true, clientMessageId: user1.id.uuidString, atMs: Int64((t0.timeIntervalSince1970 + 20) * 1000)),
            .init(id: 70011, kind: "task", text: "Mid-turn steer", detail: "steer", isUserMessage: true, clientMessageId: steer1.id.uuidString, atMs: Int64((t0.timeIntervalSince1970 + 22) * 1000)),
            .init(id: 70012, kind: "task", text: "Second user question", isUserMessage: true, clientMessageId: user2.id.uuidString, atMs: Int64((t0.timeIntervalSince1970 + 25) * 1000)),
            coveringReply
        ]
        #expect(!store.mergeJournalTail(tail, session: session, reachesStart: true, into: bot, server: server))
        #expect(bot.messages.map(\.id) == [user1.id, steer1.id, user2.id, placeholder.id])
    }

    @Test func steerWithoutTaskIDOrFromLaterTurnOrAfterFinishedReplyIsNotCovered() {
        let (store, bot, server) = makeStore()
        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let session = HerdrClient.BotJournalSession(core: "core", address: "t1", createdMs: 1)

        // 1. Accepted steer without a task ID (or from another server) must NOT be covered.
        let unnumberedServer = acceptedSteer("No task id", taskID: nil, bot: bot, at: t0, state: "server", withStatus: false)
        #expect(!AppStore.steerCoveredByReply(unnumberedServer, replyID: 102, serverID: serverID))

        let otherServerSteer = ChatMessage(
            role: .user,
            content: "Other server",
            createdAt: t0,
            metadata: [SteerKey.steer: "server", AppStore.herdrTaskIDKey: "other-server:50"]
        )
        #expect(!AppStore.steerCoveredByReply(otherServerSteer, replyID: 102, serverID: serverID))

        // Roster-only steer_accepted uses workspaceStatus.taskId for ordering.
        let rosterLater = acceptedSteer("Later roster steer", taskID: nil, bot: bot, at: t0, state: "sent", withStatus: false)
        rosterLater.workspaceStatus = HerdrClient.TaskStatus(
            bot: bot.id.uuidString.lowercased(), clientId: rosterLater.id.uuidString,
            taskId: 105, revision: "r1", state: "steer_accepted", text: "Steer accepted.", final: false
        )
        #expect(!AppStore.steerCoveredByReply(rosterLater, replyID: 102, serverID: serverID))

        let rosterEarlier = acceptedSteer("Earlier roster steer", taskID: nil, bot: bot, at: t0, state: "sent", withStatus: false)
        rosterEarlier.workspaceStatus = HerdrClient.TaskStatus(
            bot: bot.id.uuidString.lowercased(), clientId: rosterEarlier.id.uuidString,
            taskId: 101, revision: "r2", state: "steer_accepted", text: "Steer accepted.", final: false
        )
        #expect(AppStore.steerCoveredByReply(rosterEarlier, replyID: 102, serverID: serverID))

        // 2. Steer belonging to a later turn (taskID > replyID, different targetTask, or different origin) is NOT covered.
        let laterTurnSteer = acceptedSteer("Next turn steer", taskID: 105, bot: bot, at: t0)
        #expect(!AppStore.steerCoveredByReply(laterTurnSteer, replyID: 102, serverID: serverID))

        let wrongTargetSteer = acceptedSteer("Other task steer", taskID: 101, bot: bot, at: t0, targetTask: 200)
        #expect(!AppStore.steerCoveredByReply(wrongTargetSteer, replyID: 102, serverID: serverID, replyToTaskIDs: [100]))

        // 3. Steer accepted AFTER the reply's text was already finished (even if taskID < replyID) must NOT move reply or mark steer read.
        let finishedReply = ChatMessage(
            role: .assistant,
            content: "Already finished.",
            createdAt: t0,
            metadata: ["herdrJournal": "\(serverID):102", AppStore.Submission.journalCore: "core"],
            turnState: .finished
        )
        finishedReply.lastTextAt = t0.addingTimeInterval(5)
        let lateSteer = acceptedSteer("Late steer after done", taskID: 101, bot: bot, at: t0.addingTimeInterval(6))
        lateSteer.metadata[SteerKey.afterVisibleReply] = finishedReply.id.uuidString
        bot.messages = [finishedReply, lateSteer]

        let journalReply = HerdrClient.Item(
            id: 102,
            kind: "reply",
            text: "Already finished.",
            atMs: Int64((t0.timeIntervalSince1970 + 5) * 1000)
        )
        #expect(!store.mergeJournalTail([journalReply], session: session, reachesStart: true, into: bot, server: server))
        #expect(bot.messages.map(\.id) == [finishedReply.id, lateSteer.id])
        #expect(lateSteer.metadata[OutgoingMessageReceipt.readKey] == nil)
        #expect(lateSteer.workspaceStatusLine == "Steer accepted.")

        // 4. Incomplete row in restoreSavedAnswer that ALREADY contains the full reply text stays above the steer.
        let user = ChatMessage(role: .user, content: "Q", createdAt: t0)
        let alreadyFull = workspacePlaceholder(for: user, taskID: 100, bot: bot, at: t0)
        alreadyFull.content = "Already finished."
        let steerAfterFull = acceptedSteer("Too late", taskID: 101, bot: bot, at: t0.addingTimeInterval(6), origin: alreadyFull.id, targetTask: 100)
        bot.messages = [user, alreadyFull, steerAfterFull]
        store.restoreSavedAnswer(journalReply, results: [], for: alreadyFull, in: bot, group: nil, serverID: serverID, journalCore: "core")
        #expect(bot.messages.map(\.id) == [user.id, alreadyFull.id, steerAfterFull.id])
        #expect(steerAfterFull.metadata[OutgoingMessageReceipt.readKey] == nil)
    }

    @Test func textAlreadyShownBeforeSteerStaysAboveItAcrossReconcile() {
        let (store, bot, server) = makeStore()
        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let user = ChatMessage(
            role: .user,
            content: "Investigate",
            createdAt: t0,
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 200)]
        )
        let part1 = ChatMessage(
            role: .assistant,
            content: "Initial findings before steer.",
            createdAt: t0,
            metadata: [
                TurnKey.forUser: user.id.uuidString,
                TurnKey.part: "1",
                "herdrJournal": "\(serverID):202",
                AppStore.Submission.journalCore: "core"
            ],
            turnState: .finished
        )
        part1.replyToID = user.id
        part1.metadata[TurnReplyText.origin] = part1.id.uuidString
        let steer = acceptedSteer("Also check latency", taskID: 201, bot: bot, at: t0.addingTimeInterval(3), origin: part1.id, targetTask: 200)
        steer.metadata[SteerKey.afterVisibleReply] = part1.id.uuidString
        steer.retireWorkspaceStatus()
        steer.markReceiptRead()
        let part2 = ChatMessage(
            role: .assistant,
            content: "Latency looks good.",
            createdAt: t0.addingTimeInterval(8),
            metadata: [
                TurnKey.forUser: user.id.uuidString,
                TurnKey.part: "2",
                TurnReplyText.origin: part1.id.uuidString
            ],
            turnState: .finished
        )
        bot.messages = [user, part1, steer, part2]

        let session = HerdrClient.BotJournalSession(core: "core", address: "t1", createdMs: 1)
        let reply = HerdrClient.Item(
            id: 202,
            kind: "reply",
            text: "Initial findings before steer.\n\nLatency looks good.",
            replyToId: 200,
            atMs: Int64((t0.timeIntervalSince1970 + 8) * 1000)
        )
        #expect(!store.mergeJournalTail([reply], session: session, reachesStart: true, into: bot, server: server))
        #expect(bot.messages.map(\.id) == [user.id, part1.id, steer.id, part2.id])
        #expect(bot.messages.map(\.content) == ["Investigate", "Initial findings before steer.", "Also check latency", "Latency looks good."])
    }

    /// Every failure that can pass goes to the bot's queue under the same ID, never to "Not delivered".
    /// `status` 0 is a steer whose answer never arrives.
    @Test(arguments: [(408, true), (409, true), (429, true), (500, true), (502, true), (503, true), (504, true), (0, true),
                      (408, false), (409, false), (429, false)])
    func failedWorkspaceSteerGoesToTheQueueWithTheSameID(status: Int, knowsBothAsOne: Bool) async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Research", backend: .herdr)
        let enqueuePath = "/api/bots/\(bot.id.uuidString.lowercased())/messages"
        let http = steerFixture(for: bot, status: status, knowsBothAsOne: knowsBothAsOne)
        let server = attach(store, bot: bot, http: http)
        let user = ChatMessage(role: .user, content: "Do not lose this")
        let target = WorkspaceSteerTarget(session: .init(address: "t1", createdMs: 1), task: 300)

        #expect(store.sendWorkspaceSteer(user, bot: bot, session: target))
        try await waitUntil(timeout: .seconds(10)) { user.metadata[AppStore.herdrTaskIDKey] != nil }

        let queued = MockHTTPProtocol.recorded(http.host).filter { $0.url?.path == enqueuePath }
        #expect(queued.count == 1)
        let data = try #require(queued.first?.bodyData)
        let body = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(body["client_message_id"] as? String == user.id.uuidString)
        #expect(body["text"] as? String == "Do not lose this")
        #expect(user.metadata[AppStore.herdrTaskIDKey] == AppStore.herdrTaskIDValue(serverID: server.id, taskID: 302))
        #expect(user.metadata[SteerKey.steer] == nil)
        #expect(!store.canSendAsNextMessage(user, in: bot))
        #expect(SteerCopy.caption(user) == nil)
    }

    /// An older server would type both copies, so a steer it may have taken is not sent again.
    @Test func lostSteerAnswerFromAnOlderServerStaysUnconfirmed() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Research", backend: .herdr)
        let http = steerFixture(for: bot, status: 503, knowsBothAsOne: false)
        _ = attach(store, bot: bot, http: http)
        let user = ChatMessage(role: .user, content: "Maybe there")

        #expect(store.sendWorkspaceSteer(user, bot: bot, session: .init(session: .init(address: "t1", createdMs: 1), task: 300)))
        try await waitUntil(timeout: .seconds(10)) { user.metadata[SteerKey.steer] == "uncertain" }
        #expect(!MockHTTPProtocol.recorded(http.host).contains { $0.url?.path.hasSuffix("/messages") == true })
    }

    private func steerFixture(for bot: Bot, status: Int, knowsBothAsOne: Bool) -> (host: String, session: URLSession) {
        let agentName = bot.herdrAgentName, enqueuePath = "/api/bots/\(bot.id.uuidString.lowercased())/messages"
        let http = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            if path == "/api/workspace" {
                return (200, [
                    "core": "core", "current_turn_steer": true, "bot_message_queue": true,
                    "steer_queue_fallback": knowsBothAsOne, "task_statuses": [], "templates": [],
                    "agents": [["address": "t1", "name": agentName, "state": "live", "created_ms": 1,
                                "active_human_task": 300, "status": ["state": "working"]]]
                ])
            }
            // A 2xx without a receipt is what a lost answer looks like to the client.
            if path == "/api/agents/t1/1/steer" { return status == 0 ? (200, [:]) : (status, ["error": "Busy"]) }
            if path == enqueuePath { return (202, ["queued": true, "task_id": 302]) }
            if path.hasPrefix(enqueuePath + "/") {
                return (200, ["core": "core", "address": "t1", "created_ms": 1, "state": "pending"])
            }
            return (404, [:])
        }
        return (http.host, http.session)
    }

    private func attach(_ store: AppStore, bot: Bot, http: (host: String, session: URLSession)) -> HerdrServer {
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.botQueueCores[server] = "core"
        store.defaults.set([bot.id.uuidString.lowercased()], forKey: "herdrTeamMembers.\(server.id)")
        return server
    }

    @Test func failedAndQueuedFallbackWorkspaceSteersLeaveNoStaleAnchors() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Research", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let agentName = bot.herdrAgentName
        let enqueuePath = "/api/bots/\(botID)/messages"
        let steerPath = "/api/agents/t1/1/steer"
        let steerStatus = LockedValue(400)
        let http = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            if path == "/api/workspace" {
                return (200, [
                    "core": "core",
                    "current_turn_steer": true,
                    "bot_message_queue": true,
                    "task_statuses": [],
                    "templates": [],
                    "agents": [[
                        "address": "t1",
                        "name": agentName,
                        "state": "live",
                        "created_ms": 1,
                        "active_human_task": 300,
                        "status": ["state": "working"]
                    ]]
                ])
            }
            if path == steerPath {
                return (steerStatus.current, ["error": steerStatus.current == 409 ? "The intended turn is no longer available." : "Rejected"])
            }
            if path == enqueuePath {
                return (202, ["queued": true, "task_id": 302])
            }
            if path.hasPrefix(enqueuePath + "/") {
                return (200, ["core": "core", "address": "t1", "created_ms": 1, "state": "pending"])
            }
            return (404, [:])
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.botQueueCores[server] = "core"
        store.defaults.set([botID], forKey: "herdrTeamMembers.\(server.id)")

        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let user = ChatMessage(
            role: .user,
            content: "Task 300",
            createdAt: t0,
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 300)]
        )
        let placeholder = workspacePlaceholder(for: user, taskID: 300, bot: bot, at: t0)
        bot.messages = [user, placeholder]
        let target = WorkspaceSteerTarget(session: .init(address: "t1", createdMs: 1), task: 300)

        // 1. Failed steer (HTTP 400): leaves no stale origin/targetTask/afterVisibleReply/turns.steers anchors.
        let failedSteer = ChatMessage(role: .user, content: "Will fail", createdAt: t0.addingTimeInterval(1))
        #expect(store.sendWorkspaceSteer(failedSteer, bot: bot, session: target))
        try await waitUntil(timeout: .seconds(10)) { failedSteer.metadata[SteerKey.steer] == "failed" }
        #expect(failedSteer.metadata[TurnReplyText.origin] == nil)
        #expect(failedSteer.metadata[SteerKey.targetTask] == nil)
        #expect(failedSteer.metadata[SteerKey.afterVisibleReply] == nil)
        #expect(store.turns.steers.isEmpty)

        // 2. Queued-fallback steer (HTTP 409): clears all steer anchor metadata before enqueuing.
        _ = steerStatus.swap(409)
        let fallbackSteer = ChatMessage(role: .user, content: "Will queue", createdAt: t0.addingTimeInterval(2))
        #expect(store.sendWorkspaceSteer(fallbackSteer, bot: bot, session: target))
        try await waitUntil(timeout: .seconds(10)) {
            MockHTTPProtocol.recorded(http.host).contains(where: { $0.url?.path == enqueuePath })
        }
        #expect(fallbackSteer.metadata[SteerKey.steer] == nil)
        #expect(fallbackSteer.metadata[TurnReplyText.origin] == nil)
        #expect(fallbackSteer.metadata[SteerKey.targetTask] == nil)
        #expect(fallbackSteer.metadata[SteerKey.afterVisibleReply] == nil)
        #expect(store.turns.steers.isEmpty)

        // Reply 301 for task 300 must stay ABOVE both the failed steer and the queued-fallback message.
        let reply301 = HerdrClient.Item(id: 301, kind: "reply", text: "Answer 300", replyToId: 300)
        store.restoreSavedAnswer(reply301, results: [], for: placeholder, in: bot, group: nil, serverID: serverID, journalCore: "core")
        let replyIndex = try #require(bot.messages.firstIndex { $0 === placeholder })
        let failedIndex = try #require(bot.messages.firstIndex { $0 === failedSteer })
        let fallbackIndex = try #require(bot.messages.firstIndex { $0 === fallbackSteer })
        #expect(replyIndex < failedIndex)
        #expect(replyIndex < fallbackIndex)
    }
}
