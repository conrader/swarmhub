import Foundation
import Testing
@testable import AgentApp

@MainActor @Suite struct DesktopMobileHistorySyncTests {
    @Test func personReplyWithArtifactsDeduplicatesLiveMacAndSyncsMobileAcrossRestart() async throws {
        let storeURL = temporaryStore()
        let defaults = isolatedDefaults()
        let store = AppStore(storeURL: storeURL, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        let bot = Bot(name: "Jarvis", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID

        // Turn 1 was sent & streamed live on this Mac (already has user bubble + assistant bubble stamped with herdrJournal 101).
        let liveUser = ChatMessage(role: .user, content: "Check disk space", createdAt: Date(timeIntervalSince1970: 1_700_000_001))
        liveUser.confirmWorkspaceTask(100, server: serverID)
        let liveReply = ChatMessage(
            role: .assistant,
            content: "Disk usage is 42%.",
            createdAt: Date(timeIntervalSince1970: 1_700_000_003),
            metadata: ["herdrJournal": "\(serverID):101", TurnKey.forUser: liveUser.id.uuidString],
            turnState: .finished
        )
        bot.messages = [liveUser, liveReply]
        let liveUserID = liveUser.id.uuidString

        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c1", "agents": [], "templates": []])
            case "/api/bots":
                return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let entries: [[String: Any]] = [
                    // Turn 1 (already on this Mac): must NOT duplicate either user or assistant, but should merge artifact 102.
                    [
                        "id": 10,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 100,
                        "text": "Check disk space",
                        "at_ms": 1_700_000_001_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": liveUserID
                    ],
                    [
                        "id": 11,
                        "bot": botID,
                        "kind": "said",
                        "code": "person_reply",
                        "journal": 101,
                        "text": "Disk usage is 42%.",
                        "at_ms": 1_700_000_003_000,
                        "unread": true,
                        "notify": false,
                        "reply_to_id": 100,
                        "publications": [
                            ["id": 102, "kind": "file", "title": "disk-report.txt"]
                        ]
                    ],
                    // Turn 2 (sent from iOS mobile while desktop missed it): must import prompt + reply + artifact cleanly.
                    [
                        "id": 12,
                        "bot": botID,
                        "kind": "person",
                        "code": "person_message",
                        "journal": 110,
                        "text": "Generate the weekly summary",
                        "at_ms": 1_700_000_010_000,
                        "unread": false,
                        "notify": false,
                        "client_message_id": "ios-mobile-110"
                    ],
                    [
                        "id": 13,
                        "bot": botID,
                        "kind": "said",
                        "code": "person_reply",
                        "journal": 111,
                        "text": "Weekly summary attached.",
                        "at_ms": 1_700_000_015_000,
                        "unread": true,
                        "notify": false,
                        "reply_to_id": 110,
                        "publications": [
                            ["id": 112, "kind": "file", "title": "summary.pdf"],
                            ["id": 113, "kind": "page", "title": "Weekly Summary", "page_id": 7, "revision": 2]
                        ]
                    ]
                ]
                let after = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "after" })?.value.flatMap(Int.init) ?? 0
                let slice = entries.filter { ($0["id"] as? Int ?? 0) > after }
                return (200, ["items": slice, "more": false, "max_id": 13])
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

        // Exactly 4 messages: live user + live reply (no duplicate!), mobile user + mobile reply.
        #expect(bot.messages.map(\.role) == [.user, .assistant, .user, .assistant])
        #expect(bot.messages.map(\.content) == [
            "Check disk space",
            "Disk usage is 42%.",
            "Generate the weekly summary",
            "Weekly summary attached."
        ])
        #expect(bot.messages[1] === liveReply)
        #expect(liveReply.publishedResults?.items.map(\.title) == ["disk-report.txt"])
        #expect(bot.messages[3].replyToID == bot.messages[2].id)
        #expect(bot.messages[3].publishedResults?.items.map(\.title) == ["summary.pdf", "Weekly Summary"])
        #expect(bot.unreadCount == 1, "only the missed mobile reply increments unread")

        // Simulate app restart loading persisted store.json and re-syncing from cursor 0: still zero duplicates.
        await store.saveNowAsync()
        let restarted = AppStore(storeURL: storeURL, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        restarted.saveHerdrServer(server, token: "fixture")
        restarted.herdrClientSetup = { $0.session = http.session }
        restarted.defaults.removeObject(forKey: "herdrTeamCursor.\(serverID)")
        await restarted.syncTeam(server)

        let reloadedBot = try #require(restarted.bots.first { $0.id == bot.id })
        #expect(reloadedBot.messages.map(\.content) == [
            "Check disk space",
            "Disk usage is 42%.",
            "Generate the weekly summary",
            "Weekly summary attached."
        ])
    }

    @Test func cursorHoldsWhenServerBotNotYetImportedAndResetsOnServerCursorRegression() async throws {
        let defaults = isolatedDefaults()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        let knownBot = Bot(name: "Jarvis", backend: .herdr)
        let knownID = knownBot.id.uuidString.lowercased()
        let knownAgentName = knownBot.herdrAgentName
        let missingUUID = UUID()
        let missingID = missingUUID.uuidString.lowercased()
        let removedID = UUID().uuidString.lowercased()
        let serverID = HerdrServer.defaultID

        let allowDirectoryImport = LockedValue<Bool>(false)
        let serverMaxID = LockedValue<Int>(20)
        let resetFeed = LockedValue<Bool>(false)

        let http = MockHTTPProtocol.serve { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"):
                return (200, ["core": "c1", "agents": [], "templates": []])
            case ("GET", "/api/bots"):
                if !allowDirectoryImport.current {
                    return (503, ["error": "transient unavailable"])
                }
                return (200, ["bots": [
                    [
                        "id": knownID, "name": "Jarvis", "agent_name": knownAgentName,
                        "template": "t", "model": "m", "instructions": "", "projects": [],
                        "main": true, "takes_messages": true, "takes_initiative": true,
                        "notifications": true, "revision": 1
                    ],
                    [
                        "id": missingID, "name": "NewMobileBot", "agent_name": "newmobilebot-123456",
                        "template": "t", "model": "m", "instructions": "From mobile", "projects": [],
                        "main": false, "takes_messages": true, "takes_initiative": true,
                        "notifications": true, "revision": 1
                    ]
                ]])
            case ("POST", "/api/bots"):
                if !allowDirectoryImport.current {
                    return (503, ["error": "transient unavailable"])
                }
                return (200, ["bots": [
                    [
                        "id": knownID, "name": "Jarvis", "agent_name": knownAgentName,
                        "template": "t", "model": "m", "instructions": "", "projects": [],
                        "main": true, "takes_messages": true, "takes_initiative": true,
                        "notifications": true, "revision": 1
                    ],
                    [
                        "id": missingID, "name": "NewMobileBot", "agent_name": "newmobilebot-123456",
                        "template": "t", "model": "m", "instructions": "From mobile", "projects": [],
                        "main": false, "takes_messages": true, "takes_initiative": true,
                        "notifications": true, "revision": 1
                    ]
                ]])
            case ("GET", "/api/bots/history"):
                let after = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "after" })?.value.flatMap(Int.init) ?? 0
                if resetFeed.current {
                    let entries: [[String: Any]] = [
                        ["id": 5, "bot": knownID, "kind": "said", "code": "person_reply", "journal": 500, "text": "Fresh after DB reset", "at_ms": 1_700_000_500_000, "unread": true, "notify": false]
                    ]
                    return (200, [
                        "items": entries.filter { ($0["id"] as? Int ?? 0) > after },
                        "more": false,
                        "max_id": 5,
                        "bot_revisions": [knownID: 1, missingID: 1]
                    ])
                }
                let entries: [[String: Any]] = [
                    // Item 10 belongs to a bot removed on server (absent from bot_revisions) -> must NOT wedge cursor.
                    ["id": 10, "bot": removedID, "kind": "said", "journal": 10, "text": "Deleted bot", "at_ms": 1_700_000_010_000, "unread": false, "notify": false],
                    // Item 15 belongs to an active server bot not imported locally yet -> MUST hold cursor before 15!
                    ["id": 15, "bot": missingID, "kind": "said", "code": "person_reply", "journal": 15, "text": "Missed while bot not imported", "at_ms": 1_700_000_015_000, "unread": true, "notify": false],
                    // Item 20 belongs to knownBot -> still imports immediately, and deduplicates on next pass.
                    ["id": 20, "bot": knownID, "kind": "said", "code": "person_reply", "journal": 20, "text": "Known bot update", "at_ms": 1_700_000_020_000, "unread": true, "notify": false]
                ]
                return (200, [
                    "items": entries.filter { ($0["id"] as? Int ?? 0) > after },
                    "more": false,
                    "max_id": serverMaxID.current,
                    "bot_revisions": [knownID: 1, missingID: 1]
                ])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [knownBot]
        store.selectedBot = nil

        // First sync: GET /api/bots fails transiently, so missingID cannot be imported yet.
        // Cursor must advance past removedID (10), hold before missingID (15), while still importing knownBot (20).
        await store.syncTeam(server)
        #expect(knownBot.messages.map(\.content) == ["Known bot update"])
        #expect(store.defaults.integer(forKey: "herdrTeamCursor.\(serverID)") == 10, "cursor must hold before unimported active bot item 15")

        // Second sync: GET /api/bots succeeds, imports missingID, and delivers item 15 without duplicating item 20.
        _ = allowDirectoryImport.swap(true)
        await store.syncTeam(server)
        let imported = try #require(store.bots.first { $0.id == missingUUID })
        #expect(imported.messages.map(\.content) == ["Missed while bot not imported"])
        #expect(knownBot.messages.map(\.content) == ["Known bot update"])
        #expect(store.defaults.integer(forKey: "herdrTeamCursor.\(serverID)") == 20)

        // Third sync: server DB was reset so max_id (5) < stored cursor (20).
        // Desktop must reset cursor to 0 and fetch the new item 5 cleanly.
        _ = resetFeed.swap(true)
        await store.syncTeam(server)
        #expect(knownBot.messages.map(\.content) == ["Known bot update", "Fresh after DB reset"])
        #expect(store.defaults.integer(forKey: "herdrTeamCursor.\(serverID)") == 5)
    }

    @Test func renamedBotReconcilesAuthoritativeJournalViaBotEndpointAndLegacyFallback() async throws {
        let storeURL = temporaryStore()
        let defaults = isolatedDefaults()
        let store = AppStore(storeURL: storeURL, autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        // Renamed bot: local/server agent_name is runstage-542eaa, while live journal session uses deapi-studio-542eaa.
        let runStage = Bot(name: "RunStage", backend: .herdr, herdrAgentName: "runstage-542eaa")
        let botID = runStage.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID

        let legacyMode = LockedValue<Bool>(false)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/bots/\(botID)/journal":
                if legacyMode.current {
                    return (404, [:])
                }
                return (200, [
                    "session": ["core": "core-m1", "address": "t7r2", "created_ms": 9000],
                    "items": [
                        [
                            "id": 200, "kind": "task", "state": "sent",
                            "text": "[SwarmHub message #200]\nRender mobile hero video",
                            "at_ms": 1_700_001_000_000, "is_user_message": true,
                            "client_message_id": "ios-rs-200"
                        ],
                        [
                            "id": 201, "kind": "artifact", "state": "saved",
                            "text": "", "detail": "hero-preview.mp4", "at_ms": 1_700_001_005_000
                        ],
                        [
                            "id": 202, "kind": "reply", "state": "received",
                            "text": "Rendered the hero video.", "at_ms": 1_700_001_010_000,
                            "reply_to_id": 200
                        ],
                        [
                            "id": 203, "kind": "task", "state": "sent",
                            "text": "[Check-in] Routine probe", "at_ms": 1_700_001_020_000,
                            "is_user_message": false
                        ]
                    ],
                    "before": NSNull(),
                    "more": false
                ])
            case "/api/bots":
                return (200, ["bots": [[
                    "id": botID, "name": "RunStage", "agent_name": "runstage-542eaa",
                    "template": "t", "model": "m", "instructions": "", "projects": [],
                    "main": false, "takes_messages": true, "takes_initiative": true,
                    "notifications": true, "revision": 1,
                    "latest_session": ["core": "core-m1", "address": "t7r2", "created_ms": 9000]
                ]]])
            case "/api/history/core-m1/t7r2/9000":
                return (200, [
                    "items": [
                        [
                            "id": 200, "kind": "task", "state": "sent",
                            "text": "[SwarmHub message #200]\nRender mobile hero video",
                            "at_ms": 1_700_001_000_000, "is_user_message": true,
                            "client_message_id": "ios-rs-200"
                        ],
                        [
                            "id": 201, "kind": "artifact", "state": "saved",
                            "text": "", "detail": "hero-preview.mp4", "at_ms": 1_700_001_005_000
                        ],
                        [
                            "id": 202, "kind": "reply", "state": "received",
                            "text": "Rendered the hero video.", "at_ms": 1_700_001_010_000,
                            "reply_to_id": 200
                        ],
                        [
                            "id": 210, "kind": "task", "state": "sent",
                            "text": "Export a 1080p cut too",
                            "at_ms": 1_700_001_030_000, "is_user_message": true,
                            "client_message_id": "ios-rs-210"
                        ],
                        [
                            "id": 211, "kind": "page", "state": "saved",
                            "text": "", "detail": "Export Notes", "page_id": 42, "page_revision": 1,
                            "at_ms": 1_700_001_032_000
                        ],
                        [
                            "id": 212, "kind": "reply", "state": "received",
                            "text": "1080p cut ready.", "at_ms": 1_700_001_035_000,
                            "reply_to_id": 210
                        ]
                    ],
                    "before": NSNull(),
                    "more": false
                ])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "MiniM1", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [runStage]

        // 1. Primary path: GET /api/bots/{id}/journal backfills prompt, reply, and file artifact (skips background task 203).
        let changed1 = await store.reconcileBotJournal(for: runStage, force: true)
        #expect(changed1)
        #expect(runStage.messages.map(\.role) == [.user, .assistant])
        #expect(runStage.messages.map(\.content) == ["Render mobile hero video", "Rendered the hero video."])
        #expect(runStage.messages[1].replyToID == runStage.messages[0].id)
        #expect(runStage.messages[1].publishedResults?.items.map(\.title) == ["hero-preview.mp4"])

        // 2. Repeated reconciliation is strictly idempotent (zero changes, zero duplicates).
        let changed2 = await store.reconcileBotJournal(for: runStage, force: true)
        #expect(!changed2)
        #expect(runStage.messages.count == 2)

        // 3. Legacy server fallback (404 on /api/bots/{id}/journal): resolves via GET /api/bots latest_session + /api/history/...
        _ = legacyMode.swap(true)
        store.botLatestSessions.removeAll()
        let changed3 = await store.reconcileBotJournal(for: runStage, force: true)
        #expect(changed3)
        #expect(runStage.messages.map(\.content) == [
            "Render mobile hero video",
            "Rendered the hero video.",
            "Export a 1080p cut too",
            "1080p cut ready."
        ])
        #expect(runStage.messages[3].publishedResults?.items.map(\.title) == ["Export Notes"])
        #expect(runStage.messages[3].publishedResults?.items.first?.pageID == 42)
    }

    @Test func perBotUnknown404DoesNotDisableBotJournalEndpointForOtherBotsOnSameServer() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let missingBot = Bot(name: "Ghost", backend: .herdr)
        let activeBot = Bot(name: "Ada", backend: .herdr)
        let missingID = missingBot.id.uuidString.lowercased()
        let activeID = activeBot.id.uuidString.lowercased()
        let serverID = HerdrServer.defaultID

        let activeJournalHits = LockedValue<Int>(0)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/bots/\(missingID)/journal":
                // Known-route per-bot 404 (`routes.rs` `unknown()` JSON error).
                return (404, [
                    "error": "No bot with this id is registered on this server.",
                    "kind": "bot_unknown"
                ])
            case "/api/bots/\(activeID)/journal":
                _ = activeJournalHits.swap(activeJournalHits.current + 1)
                return (200, [
                    "session": ["core": "core-1", "address": "a1", "created_ms": 5000],
                    "items": [
                        [
                            "id": 300, "kind": "task", "state": "sent",
                            "text": "Ping from mobile", "at_ms": 1_700_002_000_000,
                            "is_user_message": true
                        ],
                        [
                            "id": 301, "kind": "reply", "state": "received",
                            "text": "Pong from Ada.", "at_ms": 1_700_002_005_000,
                            "reply_to_id": 300
                        ]
                    ],
                    "before": NSNull(),
                    "more": false
                ])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "MiniM1", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [missingBot, activeBot]

        let missingChanged = await store.reconcileBotJournal(for: missingBot, force: true)
        #expect(!missingChanged)
        #expect(!store.botJournalEndpointUnsupported.contains(serverID), "per-bot 404 must not disable /api/bots/{id}/journal server-wide")

        let activeChanged = await store.reconcileBotJournal(for: activeBot, force: true)
        #expect(activeChanged)
        #expect(activeJournalHits.current == 1)
        #expect(activeBot.messages.map(\.content) == ["Ping from mobile", "Pong from Ada."])
    }

    @Test func legacyServerDeletedBotDoesNotWedgeCursorWhileFailedEnsureTeamHoldsAndRefreshedRevisionsWin() async throws {
        // Part 1: Legacy server (no bot_revisions) — failed ensureTeam holds cursor, succeeding ensureTeam advances past deleted bot.
        let legacyDefaults = isolatedDefaults()
        let legacyStore = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: legacyDefaults)
        let knownBot = Bot(name: "Jarvis", backend: .herdr)
        let knownID = knownBot.id.uuidString.lowercased()
        let knownAgentName = knownBot.herdrAgentName
        let deletedID = UUID().uuidString.lowercased()
        let serverID = HerdrServer.defaultID

        let ensureTeamFails = LockedValue<Bool>(true)
        let legacyHTTP = MockHTTPProtocol.serve { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"):
                return (200, ["core": "c1", "agents": [], "templates": []])
            case ("GET", "/api/bots"):
                if ensureTeamFails.current { return (503, ["error": "unavailable"]) }
                // Legacy server omits revisions.
                return (200, ["bots": [[
                    "id": knownID, "name": "Jarvis", "agent_name": knownAgentName,
                    "template": "t", "model": "m", "instructions": "", "projects": [],
                    "main": true, "takes_messages": true, "takes_initiative": true, "notifications": true
                ]]])
            case ("POST", "/api/bots"):
                if ensureTeamFails.current { return (503, ["error": "unavailable"]) }
                return (200, [:])
            case ("GET", "/api/bots/history"):
                let after = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "after" })?.value.flatMap(Int.init) ?? 0
                let entries: [[String: Any]] = [
                    ["id": 10, "bot": deletedID, "kind": "said", "journal": 10, "text": "From deleted bot", "at_ms": 1_700_000_010_000, "unread": false, "notify": false],
                    ["id": 20, "bot": knownID, "kind": "said", "code": "person_reply", "journal": 20, "text": "Legacy known reply", "at_ms": 1_700_000_020_000, "unread": true, "notify": false]
                ]
                return (200, ["items": entries.filter { ($0["id"] as? Int ?? 0) > after }, "more": false, "max_id": 20])
            default:
                return (404, [:])
            }
        }
        let legacyServer = HerdrServer(id: serverID, name: "Legacy", kind: .address, address: "http://\(legacyHTTP.host)")
        legacyStore.saveHerdrServer(legacyServer, token: "fixture")
        legacyStore.herdrClientSetup = { $0.session = legacyHTTP.session }
        legacyStore.bots = [knownBot]
        legacyStore.selectedBot = nil

        await legacyStore.syncTeam(legacyServer)
        #expect(legacyStore.defaults.integer(forKey: "herdrTeamCursor.\(serverID)") == 0, "failed ensureTeam must hold cursor before unknown bot")
        #expect(knownBot.messages.map(\.content) == ["Legacy known reply"])

        _ = ensureTeamFails.swap(false)
        await legacyStore.syncTeam(legacyServer)
        #expect(legacyStore.defaults.integer(forKey: "herdrTeamCursor.\(serverID)") == 20, "clean ensureTeam on legacy server must not wedge cursor on absent bot")

        // Part 2: Modern server — stale page.botRevisions still lists deletedID, but ensureTeam refreshes teamFeedRevisions without it.
        let modernDefaults = isolatedDefaults()
        let modernStore = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: modernDefaults)
        let modernKnown = Bot(name: "Jarvis", backend: .herdr)
        let modernKnownID = modernKnown.id.uuidString.lowercased()
        let modernKnownAgentName = modernKnown.herdrAgentName
        let staleDeletedID = UUID().uuidString.lowercased()

        let modernHTTP = MockHTTPProtocol.serve { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"):
                return (200, ["core": "c1", "agents": [], "templates": []])
            case ("GET", "/api/bots"), ("POST", "/api/bots"):
                // Authoritative directory no longer contains staleDeletedID.
                return (200, ["bots": [[
                    "id": modernKnownID, "name": "Jarvis", "agent_name": modernKnownAgentName,
                    "template": "t", "model": "m", "instructions": "", "projects": [],
                    "main": true, "takes_messages": true, "takes_initiative": true,
                    "notifications": true, "revision": 2
                ]]])
            case ("GET", "/api/bots/history"):
                let after = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "after" })?.value.flatMap(Int.init) ?? 0
                let entries: [[String: Any]] = [
                    ["id": 30, "bot": staleDeletedID, "kind": "said", "journal": 30, "text": "Removed right after history query", "at_ms": 1_700_000_030_000, "unread": false, "notify": false],
                    ["id": 40, "bot": modernKnownID, "kind": "said", "code": "person_reply", "journal": 40, "text": "Modern reply", "at_ms": 1_700_000_040_000, "unread": true, "notify": false]
                ]
                return (200, [
                    "items": entries.filter { ($0["id"] as? Int ?? 0) > after },
                    "more": false,
                    "max_id": 40,
                    "bot_revisions": [modernKnownID: 2, staleDeletedID: 1]
                ])
            default:
                return (404, [:])
            }
        }
        let modernServer = HerdrServer(id: serverID, name: "Modern", kind: .address, address: "http://\(modernHTTP.host)")
        modernStore.saveHerdrServer(modernServer, token: "fixture")
        modernStore.herdrClientSetup = { $0.session = modernHTTP.session }
        modernStore.bots = [modernKnown]
        modernStore.selectedBot = nil

        await modernStore.syncTeam(modernServer)
        #expect(modernStore.defaults.integer(forKey: "herdrTeamCursor.\(serverID)") == 40, "refreshed teamFeedRevisions must override stale page.botRevisions")
        #expect(modernKnown.messages.map(\.content) == ["Modern reply"])
    }

    @Test func mergeJournalTailHandlesSilentArtifactReplyAndPreservesBracketedUserMessages() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Ada", backend: .herdr)
        let server = HerdrServer(id: HerdrServer.defaultID, name: "MiniM1", kind: .address, address: "http://127.0.0.1:8787")
        let session = HerdrClient.BotJournalSession(core: "core-1", address: "a1", createdMs: 1000)

        let rawItems: [[String: Any]] = [
            [
                "id": 1, "kind": "task", "state": "sent",
                "text": "[Goal 1] Ship v2 today", "at_ms": 1_700_003_000_000,
                "is_user_message": true
            ],
            [
                "id": 2, "kind": "artifact", "state": "saved",
                "text": "", "detail": "release-checklist.pdf", "at_ms": 1_700_003_001_000
            ],
            [
                "id": 3, "kind": "reply", "state": "received",
                "text": "[SILENT]", "at_ms": 1_700_003_002_000,
                "reply_to_id": 1
            ],
            [
                "id": 4, "kind": "task", "state": "sent",
                "text": "[Check-in] My manual status update", "at_ms": 1_700_003_010_000,
                "is_user_message": true
            ],
            [
                "id": 5, "kind": "task", "state": "sent",
                "text": "[Mission Alpha] Review deployment", "at_ms": 1_700_003_015_000,
                "is_user_message": true
            ],
            [
                "id": 6, "kind": "reply", "state": "received",
                "text": "[SILENT]", "at_ms": 1_700_003_016_000,
                "reply_to_id": 5
            ],
            [
                "id": 7, "kind": "task", "state": "sent",
                "text": "[Goal 9] Automated background prompt", "at_ms": 1_700_003_020_000,
                "is_user_message": false
            ]
        ]
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let data = try JSONSerialization.data(withJSONObject: rawItems)
        let items = try decoder.decode([HerdrClient.Item].self, from: data)

        let changed = store.mergeJournalTail(items, session: session, reachesStart: true, into: bot, server: server)
        #expect(changed)
        #expect(bot.messages.map(\.role) == [.user, .assistant, .user, .user])
        #expect(bot.messages.map(\.content) == [
            "[Goal 1] Ship v2 today",
            "",
            "[Check-in] My manual status update",
            "[Mission Alpha] Review deployment"
        ])
        #expect(bot.messages[1].publishedResults?.items.map(\.title) == ["release-checklist.pdf"])
    }

    @Test func coldStartJournalReconcileFlagWaitsUntilBotIsScheduled() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = true
        let bot = Bot(name: "Ada", backend: .herdr)
        let botID = bot.id.uuidString.lowercased()
        let botAgentName = bot.herdrAgentName
        let serverID = HerdrServer.defaultID

        let journalHits = LockedValue<Int>(0)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c1", "agents": [], "templates": []])
            case "/api/bots":
                return (200, ["bots": [[
                    "id": botID, "name": "Ada", "agent_name": botAgentName,
                    "template": "t", "model": "m", "instructions": "", "projects": [],
                    "main": true, "takes_messages": true, "takes_initiative": true,
                    "notifications": true, "revision": 1
                ]]])
            case "/api/bots/history":
                return (200, ["items": [], "more": false, "max_id": 0, "bot_revisions": [botID: 1]])
            case "/api/bots/\(botID)/journal":
                _ = journalHits.swap(journalHits.current + 1)
                return (200, [
                    "session": ["core": "c1", "address": "a1", "created_ms": 1000],
                    "items": [],
                    "before": NSNull(),
                    "more": false
                ])
            default:
                return (404, [:])
            }
        }
        let server = HerdrServer(id: serverID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]

        // 1. No selectedBot -> must NOT mark server as cold-start reconciled.
        store.selectedBot = nil
        await store.syncTeam(server)
        #expect(!store.journalReconciledOnStart.contains(serverID))
        #expect(journalHits.current == 0)

        // 2. Selected bot is busy -> scheduleJournalReconcile returns false, flag stays unset.
        store.selectedBot = bot
        store.beginTurn(in: bot, bot: bot, assistant: nil)
        await store.syncTeam(server)
        #expect(!store.journalReconciledOnStart.contains(serverID))
        #expect(journalHits.current == 0)

        // 3. Selected bot becomes idle -> schedules journal reconcile and sets the cold-start flag.
        store.runningTurns.removeAll()
        await store.syncTeam(server)
        #expect(store.journalReconciledOnStart.contains(serverID))
        if let task = store.journalReconcileTasks[bot.id] {
            await task.value
        }
        #expect(journalHits.current == 1)
    }
}
