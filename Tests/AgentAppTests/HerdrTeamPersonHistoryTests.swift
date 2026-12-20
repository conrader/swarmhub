import Foundation
import Testing
@testable import AgentApp

@MainActor @Suite struct HerdrTeamPersonHistoryTests {
    @Test func mobilePersonMessageImportsAsUserBeforeReplyAndLinksReplyToID() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Jarvis", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    [
                        "id": 10,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 40,
                        "text": "Check prod latency",
                        "at_ms": 1_700_000_001_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": "ios-msg-40"
                    ],
                    [
                        "id": 11,
                        "bot": botID,
                        "kind": "said",
                        "journal": 41,
                        "text": "Latency is normal across all nodes.",
                        "at_ms": 1_700_000_005_000,
                        "unread": true,
                        "notify": false,
                        "reply_to_id": 40
                    ]
                ]
                let initial = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems?.first(where: { $0.name == "after" })?.value == "0"
                return (200, ["items": initial ? entries : [], "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.selectedBot = nil

        await store.syncTeam(server)

        let historyReq = try #require(MockHTTPProtocol.recorded(http.host).first { $0.url?.path == "/api/bots/history" })
        #expect(historyReq.url?.query?.contains("include_person=1") == true)
        #expect(bot.messages.map(\.role) == [.user, .assistant])
        #expect(bot.messages.map(\.content) == ["Check prod latency", "Latency is normal across all nodes."])
        let user = bot.messages[0]
        let reply = bot.messages[1]
        #expect(user.metadata["herdrTeamEntry"] == "\(serverID):10")
        #expect(user.metadata["herdrJournal"] == nil)
        #expect(user.metadata[AppStore.herdrTaskIDKey] == "\(serverID):40")
        #expect(reply.replyToID == user.id)
        #expect(bot.unreadCount == 1)

        // Resetting the cursor must never duplicate either the mobile user message or the reply.
        store.defaults.removeObject(forKey: "herdrTeamCursor.\(serverID)")
        await store.syncTeam(server)
        #expect(bot.messages.map(\.id) == [user.id, reply.id])
    }

    @Test func lateMobilePersonMessageInsertsBeforeHigherJournalReply() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Jarvis", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID
        let replyTime = Date(timeIntervalSince1970: 1_700_000_050)
        // Simulate a locally-streamed reply (journal 41) already present before the person row (journal 40) syncs.
        let existingReply = ChatMessage(
            role: .assistant,
            content: "Already rendered reply",
            createdAt: replyTime,
            metadata: ["herdrJournal": "\(serverID):41"]
        )
        bot.messages = [existingReply]

        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    [
                        "id": 20,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 40,
                        "text": "Question from iPhone",
                        "at_ms": 1_700_000_040_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": "ios-late-40"
                    ]
                ]
                let initial = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems?.first(where: { $0.name == "after" })?.value == "0"
                return (200, ["items": initial ? entries : [], "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.selectedBot = nil
        store.now = { replyTime.addingTimeInterval(5) }

        await store.syncTeam(server)

        #expect(bot.messages.map(\.role) == [.user, .assistant])
        #expect(bot.messages.map(\.content) == ["Question from iPhone", "Already rendered reply"])
        #expect(bot.messages[0].transcriptDate <= existingReply.transcriptDate)
    }

    @Test func desktopSentUserMessagesDeduplicateByJournalClientIDAndInFlight() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Jarvis", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID
        let noon = Date(timeIntervalSince1970: 1_700_000_000)
        store.now = { noon }

        // 1. Confirmed desktop user message (matched by herdrTaskID / herdrJournal).
        let byJournal = ChatMessage(role: .user, content: "Confirmed desktop prompt", createdAt: noon)
        byJournal.confirmWorkspaceTask(50, server: serverID)

        // 2. In-flight desktop user message (no task ID yet; matched by client_message_id).
        let byClientID = ChatMessage(role: .user, content: "In-flight client ID prompt", createdAt: noon.addingTimeInterval(1))
        let byClientIDValue = byClientID.id.uuidString.lowercased()

        // 3. In-flight cold-launch / legacy user message (no task ID and server returned no client_message_id).
        let inFlight = ChatMessage(role: .user, content: "Cold launch prompt", createdAt: noon.addingTimeInterval(2))
        let streamingReply = ChatMessage(
            role: .assistant,
            content: "",
            createdAt: noon.addingTimeInterval(2),
            isStreaming: true,
            metadata: [TurnKey.forUser: inFlight.id.uuidString]
        )

        // 4. Older unstamped desktop message with identical text "ok" — must NOT swallow mobile "ok" with a different client_message_id.
        let olderLocal = ChatMessage(role: .user, content: "ok", createdAt: noon.addingTimeInterval(-600))

        bot.messages = [olderLocal, byJournal, byClientID, inFlight, streamingReply]
        let turn = store.beginTurn(in: bot, bot: bot, assistant: streamingReply)
        defer { store.endTurn(turn.token) }

        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    [
                        "id": 100,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 50,
                        "text": "Confirmed desktop prompt",
                        "at_ms": 1_700_000_000_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": "different-or-legacy"
                    ],
                    [
                        "id": 101,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 51,
                        "text": "In-flight client ID prompt",
                        "at_ms": 1_700_000_001_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": byClientIDValue
                    ],
                    [
                        "id": 102,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 52,
                        "text": "Cold launch prompt",
                        "at_ms": 1_700_000_002_000,
                        "unread": false,
                        "notify": false
                    ],
                    [
                        "id": 103,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 53,
                        "text": "ok",
                        "at_ms": 1_700_000_003_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": "ios-distinct-ok-uuid"
                    ]
                ]
                let initial = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems?.first(where: { $0.name == "after" })?.value == "0"
                return (200, ["items": initial ? entries : [], "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.selectedBot = nil

        await store.syncTeam(server)

        let users = bot.messages.filter { $0.role == .user }
        #expect(users.count == 5, "3 desktop messages deduplicate in place; 1 mobile 'ok' imports cleanly")
        #expect(byJournal.metadata["herdrTeamEntry"] == "\(serverID):100")
        #expect(byJournal.metadata["herdrJournal"] == nil)
        #expect(byJournal.metadata[AppStore.herdrTaskIDKey] == "\(serverID):50")
        #expect(byClientID.metadata["herdrTeamEntry"] == "\(serverID):101")
        #expect(byClientID.metadata["herdrJournal"] == nil)
        #expect(byClientID.metadata[AppStore.herdrTaskIDKey] == "\(serverID):51")
        #expect(inFlight.metadata["herdrTeamEntry"] == "\(serverID):102")
        #expect(inFlight.metadata["herdrJournal"] == nil)
        #expect(inFlight.metadata[AppStore.herdrTaskIDKey] == "\(serverID):52")
        #expect(olderLocal.metadata["herdrTeamEntry"] == nil)
        let mobileOK = try #require(users.first { $0.metadata["herdrTeamEntry"] == "\(serverID):103" })
        #expect(mobileOK !== olderLocal && mobileOK.content == "ok")
    }

    @Test func mobilePersonMessageBumpsSidebarRecencyAndSupportsAttachmentsOnly() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let older = Bot(name: "Older", backend: .herdr)
        let newer = Bot(name: "Newer", backend: .herdr)
        let t1 = Date(timeIntervalSince1970: 1_700_000_100)
        let t2 = Date(timeIntervalSince1970: 1_700_000_200)
        let t3 = Date(timeIntervalSince1970: 1_700_000_300)
        older.messages = [ChatMessage(role: .assistant, content: "Earlier", createdAt: t1)]
        newer.messages = [ChatMessage(role: .assistant, content: "More recent", createdAt: t2)]
        store.bots = [older, newer]
        store.selectedBot = nil
        #expect(store.sidebarChats.map(\.id) == [newer.id, older.id])

        let olderID = older.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    [
                        "id": 200,
                        "bot": olderID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 90,
                        "text": "",
                        "files": ["invoice.pdf"],
                        "at_ms": 1_700_000_300_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": "ios-file-only-90"
                    ]
                ]
                let initial = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems?.first(where: { $0.name == "after" })?.value == "0"
                return (200, ["items": initial ? entries : [], "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.now = { t3 }

        await store.syncTeam(server)

        #expect(older.messages.last?.role == .user)
        #expect(older.messages.last?.content == "Attached file: invoice.pdf")
        #expect(older.messages.last?.metadata["herdrFiles"] == "invoice.pdf")
        #expect(store.sidebarChats.map(\.id) == [older.id, newer.id], "mobile person message bumps sidebar recency even before bot replies")
        #expect(!AppStore.isHiddenTeamHistory(kind: "person", code: "person_message", text: "Prepared a session handoff at noon"))
        #expect(AppStore.herdrTeamHistoryTone(kind: "person", code: "person_message", text: "It was not sent: test") == nil)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "person", code: "person_message", text: "hello", notify: true, isWarningTone: false) == nil)
    }

    @Test func nonPersonHistorySharingUserJournalIDIsNotSwallowedOrAppliedToUserBubble() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Jarvis", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID
        let t0 = Date(timeIntervalSince1970: 1_700_001_000)

        // Include both a newly confirmed user row (herdrTaskID only) and a legacy persisted user row with herdrJournal.
        let confirmedUser = ChatMessage(role: .user, content: "Run deploy", createdAt: t0)
        confirmedUser.confirmWorkspaceTask(60, server: serverID)
        #expect(confirmedUser.metadata["herdrJournal"] == nil)
        #expect(confirmedUser.metadata[AppStore.herdrTaskIDKey] == "\(serverID):60")

        let legacyUser = ChatMessage(
            role: .user,
            content: "Legacy task",
            createdAt: t0.addingTimeInterval(10),
            metadata: ["herdrJournal": "\(serverID):61", AppStore.herdrTaskIDKey: "\(serverID):61"]
        )
        bot.messages = [confirmedUser, legacyUser]

        // Direct TeamHistoryRows check: non-user lookup must ignore .user rows even if they carry legacy herdrJournal.
        var index = TeamHistoryRows()
        #expect(index.existing(in: bot, entry: "\(serverID):300", journal: "\(serverID):60") == nil)
        #expect(index.existing(in: bot, entry: "\(serverID):301", journal: "\(serverID):61") == nil)
        #expect(index.existingPerson(in: bot, entry: "\(serverID):299", journal: "\(serverID):60", clientMessageId: nil) === confirmedUser)
        #expect(index.existingPerson(in: bot, entry: "\(serverID):298", journal: "\(serverID):61", clientMessageId: nil) === legacyUser)

        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    [
                        "id": 300,
                        "bot": botID,
                        "kind": "notice",
                        "code": "not_sent",
                        "journal": 60,
                        "text": "Deploy notice on journal 60",
                        "at_ms": 1_700_001_005_000,
                        "unread": false,
                        "notify": false
                    ],
                    [
                        "id": 301,
                        "bot": botID,
                        "kind": "said",
                        "journal": 61,
                        "text": "Reply sharing legacy journal 61",
                        "at_ms": 1_700_001_015_000,
                        "unread": true,
                        "notify": false
                    ]
                ]
                let initial = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems?.first(where: { $0.name == "after" })?.value == "0"
                return (200, ["items": initial ? entries : [], "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.selectedBot = nil
        store.now = { t0.addingTimeInterval(20) }

        await store.syncTeam(server)

        #expect(bot.messages.contains { $0.role == .system && $0.content == "Deploy notice on journal 60" })
        #expect(bot.messages.contains { $0.role == .assistant && $0.content == "Reply sharing legacy journal 61" })
        #expect(confirmedUser.metadata["herdrTeamEntry"] == nil)
        #expect(legacyUser.metadata["herdrTeamEntry"] == nil)
        #expect(confirmedUser.content == "Run deploy")
        #expect(legacyUser.content == "Legacy task")
    }

    @Test func unstampedFallbackEnforcesTimeWindowOnSteersAndMatchesClosestToItemTimestamp() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Jarvis", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID
        let nowTime = Date(timeIntervalSince1970: 1_700_010_000)
        store.now = { nowTime }

        // 1. Old unstamped steer from 1 hour ago must NOT swallow a new server person message with identical text.
        let oldSteer = ChatMessage(
            role: .user,
            content: "status?",
            createdAt: nowTime.addingTimeInterval(-3600),
            metadata: [SteerKey.steer: "delivered"]
        )
        // 2. Fresh in-flight local user bubble must NOT be hijacked by replayed old server history from 1 hour ago.
        let freshInFlight = ChatMessage(role: .user, content: "ping", createdAt: nowTime.addingTimeInterval(-2))
        let streamingReply = ChatMessage(
            role: .assistant,
            content: "",
            createdAt: nowTime.addingTimeInterval(-2),
            isStreaming: true,
            metadata: [TurnKey.forUser: freshInFlight.id.uuidString]
        )
        // 3. Two recent unstamped local bubbles with identical text: item.atMs should match the closest one, not .first.
        let earlierRecent = ChatMessage(role: .user, content: "continue", createdAt: nowTime.addingTimeInterval(-120))
        let closerRecent = ChatMessage(role: .user, content: "continue", createdAt: nowTime.addingTimeInterval(-10))

        bot.messages = [oldSteer, earlierRecent, closerRecent, freshInFlight, streamingReply]
        let turn = store.beginTurn(in: bot, bot: bot, assistant: streamingReply)
        defer { store.endTurn(turn.token) }

        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    [
                        "id": 401,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 71,
                        "text": "status?",
                        "at_ms": Int(nowTime.timeIntervalSince1970 * 1000),
                        "unread": false,
                        "notify": false
                    ],
                    [
                        "id": 402,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 72,
                        "text": "ping",
                        "at_ms": Int(nowTime.addingTimeInterval(-3600).timeIntervalSince1970 * 1000),
                        "unread": false,
                        "notify": false
                    ],
                    [
                        "id": 403,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 73,
                        "text": "continue",
                        "at_ms": Int(nowTime.addingTimeInterval(-8).timeIntervalSince1970 * 1000),
                        "unread": false,
                        "notify": false
                    ]
                ]
                let initial = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems?.first(where: { $0.name == "after" })?.value == "0"
                return (200, ["items": initial ? entries : [], "more": false])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.selectedBot = nil

        await store.syncTeam(server)

        // Old steer untouched; new "status?" imported as its own user row.
        #expect(oldSteer.metadata["herdrTeamEntry"] == nil)
        let importedStatus = try #require(bot.messages.first { $0.metadata["herdrTeamEntry"] == "\(serverID):401" })
        #expect(importedStatus !== oldSteer && importedStatus.role == .user)

        // Fresh in-flight bubble untouched; replayed old "ping" imported as its own user row.
        #expect(freshInFlight.metadata["herdrTeamEntry"] == nil)
        let replayedPing = try #require(bot.messages.first { $0.metadata["herdrTeamEntry"] == "\(serverID):402" })
        #expect(replayedPing !== freshInFlight && replayedPing.role == .user)

        // Closest recent "continue" stamped instead of the earlier one.
        #expect(earlierRecent.metadata["herdrTeamEntry"] == nil)
        #expect(closerRecent.metadata["herdrTeamEntry"] == "\(serverID):403")
        #expect(closerRecent.metadata[AppStore.herdrTaskIDKey] == "\(serverID):73")
    }

    @Test func lateUserMessageSharingJournalIDInsertsBeforeImportedAndLocalNonUserRows() {
        let t0 = Date(timeIntervalSince1970: 1_700_020_000)

        // Case 1: Imported bot reply/notice already present with an earlier entry ID and the SAME journal ID.
        let importedNotice = ChatMessage(
            role: .system,
            content: "Notice for journal 80",
            createdAt: t0.addingTimeInterval(2),
            metadata: [
                "herdrTeamEntry": "srv:10",
                "herdrJournal": "srv:80",
                "herdrHistoryPlaced": String(t0.addingTimeInterval(2).timeIntervalSince1970)
            ]
        )
        var importedRows = [importedNotice]
        let lateUserForImported = ChatMessage(
            role: .user,
            content: "User prompt 80",
            createdAt: t0,
            metadata: ["herdrTeamEntry": "srv:15", AppStore.herdrTaskIDKey: "srv:80"]
        )
        TranscriptHistory.insert(
            lateUserForImported,
            into: &importedRows,
            server: "srv",
            entry: 15,
            followup: false,
            journal: 80,
            receivedAt: t0.addingTimeInterval(10)
        )
        #expect(importedRows.map(\.content) == ["User prompt 80", "Notice for journal 80"])
        #expect(lateUserForImported.transcriptDate <= importedNotice.transcriptDate)

        // Case 2: Locally streamed assistant reply without herdrTeamEntry sharing the SAME journal ID.
        let localReply = ChatMessage(
            role: .assistant,
            content: "Streamed reply for journal 81",
            createdAt: t0.addingTimeInterval(5),
            metadata: ["herdrJournal": "srv:81"]
        )
        var localRows = [localReply]
        let lateUserForLocal = ChatMessage(
            role: .user,
            content: "User prompt 81",
            createdAt: t0,
            metadata: ["herdrTeamEntry": "srv:20", AppStore.herdrTaskIDKey: "srv:81"]
        )
        TranscriptHistory.insert(
            lateUserForLocal,
            into: &localRows,
            server: "srv",
            entry: 20,
            followup: false,
            journal: 81,
            receivedAt: t0.addingTimeInterval(10)
        )
        #expect(localRows.map(\.content) == ["User prompt 81", "Streamed reply for journal 81"])
        #expect(lateUserForLocal.transcriptDate <= localReply.transcriptDate)
    }
}
