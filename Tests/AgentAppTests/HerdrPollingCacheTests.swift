import Combine
import Foundation
import Testing
@testable import AgentApp

@Suite(.serialized)
struct HerdrPollingCacheTests {

    @MainActor
    @Test func archivedHelperParentWithNonEmptyHelpersHitsCacheWhenRevisionUnchanged() async throws {
        let bot = Bot(name: "Ada", backend: .herdr)
        let agentName = bot.herdrAgentName
        let state = LockedValue((revision: Int64(42), helperFetches: 0))

        let http = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            if path == "/api/workspace" {
                let rev = state.with { $0.revision }
                return (200, [
                    "core": "c1",
                    "agents": [],
                    "templates": [],
                    "helper_session_parents": [],
                    "archived_helper_parents": [
                        [
                            "core": "c1",
                            "session": ["address": "old-1", "created_ms": 1000],
                            "agent": agentName,
                            "revision": rev
                        ]
                    ]
                ])
            }
            if path == "/api/agents/old-1/1000/helpers" {
                state.with { $0.helperFetches += 1 }
                return (200, [
                    "core": "c1",
                    "parent": ["address": "old-1", "created_ms": 1000],
                    "helpers": [
                        [
                            "address": "h-1",
                            "created_ms": 2000,
                            "name": "worker-1",
                            "state": "ended",
                            "answered": true,
                            "task": "Refactor cache"
                        ]
                    ]
                ])
            }
            return (404, ["error": "unexpected path \(path)"])
        }

        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "srv-archive", name: "Archive", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "tok")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)

        // First poll discovers the archived parent and fetches its non-empty helper list.
        await store.refreshHerdrHelpers(on: server.id)
        let archiveParent = HerdrHelperParent(
            botID: bot.id,
            groupRuntime: nil,
            archive: HerdrHelperSource(core: "c1", session: .init(address: "old-1", createdMs: 1000))
        )
        #expect(state.with { $0.helperFetches } == 1)
        #expect(store.herdrHelpers[archiveParent]?.helpers.count == 1)
        #expect(store.archivedHelperRevisions[archiveParent] == 42)

        // Second poll with identical revision & no live children must hit the cache (0 extra helper fetches).
        await store.refreshHerdrHelpers(on: server.id)
        #expect(state.with { $0.helperFetches } == 1, "Archived parent with non-empty finished helpers must hit cache when revision is unchanged")
        #expect(store.herdrHelpers[archiveParent]?.helpers.count == 1)

        // Bumping the archive revision invalidates the cache and triggers one fresh fetch.
        state.with { $0.revision = 43 }
        await store.refreshHerdrHelpers(on: server.id)
        #expect(state.with { $0.helperFetches } == 2, "Bumped archive revision must re-fetch helpers")
        #expect(store.archivedHelperRevisions[archiveParent] == 43)
    }

    @MainActor
    @Test func agentReadingAndWorkspaceDeduplicateInFlightAndReuseFreshTTL() async throws {
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        let botAName = botA.herdrAgentName
        let botBName = botB.herdrAgentName
        let counts = LockedValue((workspace: 0, profiles: 0))

        let http = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            switch path {
            case "/api/workspace":
                counts.with { $0.workspace += 1 }
                return (200, [
                    "core": "c1",
                    "templates": [
                        [
                            "name": "claude",
                            "runtime": ["harness": "claude", "display_name": "Claude"],
                            "model_agent": "Claude",
                            "models": [["id": "claude-sonnet", "label": "Sonnet"]]
                        ]
                    ],
                    "agents": [
                        [
                            "address": "a-1",
                            "created_ms": 100,
                            "name": botAName,
                            "state": "live",
                            "template": "claude"
                        ],
                        [
                            "address": "b-1",
                            "created_ms": 200,
                            "name": botBName,
                            "state": "live",
                            "template": "claude"
                        ]
                    ],
                    "helper_session_parents": [],
                    "archived_helper_parents": []
                ])
            case "/api/profiles":
                counts.with { $0.profiles += 1 }
                return (200, [
                    [
                        "id": 1,
                        "runtime_name": "default",
                        "sessions": [
                            [
                                "core": "c1",
                                "address": "a-1",
                                "created_ms": 100,
                                "runtime": ["harness": "claude", "display_name": "Claude", "model_id": "claude-sonnet", "model": "Sonnet"]
                            ],
                            [
                                "core": "c1",
                                "address": "b-1",
                                "created_ms": 200,
                                "runtime": ["harness": "claude", "display_name": "Claude", "model_id": "claude-sonnet", "model": "Sonnet"]
                            ]
                        ]
                    ]
                ])
            default:
                return (404, ["error": "unexpected path \(path)"])
            }
        }

        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "srv-cache", name: "Cache", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "tok")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [botA, botB]
        store.setHerdrServer(server.id, for: botA)
        store.setHerdrServer(server.id, for: botB)

        // 1. Three concurrent refreshes for Bot A (e.g. ChatView + PooledChatActiveObserver + Overview) coalesce into one read.
        let t1 = Task { @MainActor in await store.refreshHerdrAgentReading(for: botA) }
        let t2 = Task { @MainActor in await store.refreshHerdrAgentReading(for: botA) }
        let t3 = Task { @MainActor in await store.refreshHerdrAgentReading(for: botA) }
        let results = await [t1.value, t2.value, t3.value]
        #expect(results.allSatisfy { $0?.short == "Sonnet" })
        #expect(counts.with { $0.workspace } == 1, "Concurrent agentReading calls must coalesce GET /api/workspace")
        #expect(counts.with { $0.profiles } == 1, "Concurrent agentReading calls must coalesce GET /api/profiles")

        // 2. Immediate repeat refresh for Bot A hits the per-bot <3s TTL cache (0 HTTP requests).
        let cachedA = await store.refreshHerdrAgentReading(for: botA)
        #expect(cachedA?.short == "Sonnet")
        #expect(counts.with { $0.workspace } == 1)
        #expect(counts.with { $0.profiles } == 1)

        // 3. Switching to Bot B on the same server within 3s reuses the cached workspace + profiles snapshots.
        let readingB = await store.refreshHerdrAgentReading(for: botB)
        #expect(readingB?.short == "Sonnet")
        #expect(counts.with { $0.workspace } == 1, "Bot B switch within 3s should reuse server workspace cache")
        #expect(counts.with { $0.profiles } == 1, "Bot B switch within 3s should reuse server profiles cache")

        // 4. Explicit requireFresh: true bypasses both per-bot and per-server caches.
        let freshA = await store.refreshHerdrAgentReading(for: botA, requireFresh: true)
        #expect(freshA?.short == "Sonnet")
        #expect(counts.with { $0.workspace } == 2, "requireFresh must fetch fresh workspace")
        #expect(counts.with { $0.profiles } == 2, "requireFresh must fetch fresh profiles")

        // 5. Polling workspaceWithHelperParents seeds readCache so opt-in cached reads reuse it while default workspace() stays fresh.
        let client = try store.herdrClient(for: server)
        await client.readCache?.invalidate()
        let beforePoll = counts.with { $0.workspace }
        _ = try await client.workspaceWithHelperParents(preferLegacy: false)
        #expect(counts.with { $0.workspace } == beforePoll + 1)
        _ = try await client.workspace(useCache: true)
        #expect(counts.with { $0.workspace } == beforePoll + 1, "workspace(useCache: true) immediately after helper poll must reuse seeded snapshot")
        _ = try await client.workspace()
        #expect(counts.with { $0.workspace } == beforePoll + 2, "workspace() default must stay authoritative and read fresh")
    }

    @MainActor
    @Test func attachJournalPublicationsNegativeCachePreventsRepeatedQueries() async throws {
        let bot = Bot(name: "PubBot", backend: .herdr)
        let agentName = bot.herdrAgentName
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, [
                    "core": "c1",
                    "agents": [["name": agentName, "address": "t1", "created_ms": 10, "state": "live", "template": "claude"]],
                    "templates": []
                ])
            case "/api/history/c1/t1/10":
                return (200, ["items": [["id": 500, "kind": "reply", "text": "Newer reply"]]])
            default:
                return (404, ["error": "not found"])
            }
        }

        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "srv-pub", name: "Pub", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "tok")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)

        let msg = ChatMessage(
            role: .assistant,
            content: "See [report.md](file:///tmp/report.md)",
            metadata: ["herdrJournal": "srv-pub:108"]
        )
        bot.messages = [msg]

        // First call queries workspace + history, finds no publications, and records negative cache.
        await store.attachJournalPublications(to: msg, in: bot)
        let requestsAfterFirst = MockHTTPProtocol.recorded(http.host).count
        #expect(requestsAfterFirst > 0)
        #expect(msg.publishedResults == nil)
        #expect(store.checkedPublicationMessageIDs.contains(msg.id))

        // Second call (simulating scrolling past the message again) hits negative cache with 0 network calls.
        await store.attachJournalPublications(to: msg, in: bot)
        #expect(MockHTTPProtocol.recorded(http.host).count == requestsAfterFirst, "Negative cache must prevent repeated Herdr queries for checked message IDs")
    }

    @MainActor
    @Test func scopedPollingUpdatesDoNotFireAppStoreObjectWillChangeAndIsolatePerBotBoxes() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "srv-poll", name: "Poll", kind: .address, address: "http://127.0.0.1:18787")
        store.saveHerdrServer(server, token: "tok")

        let botA = Bot(name: "Bot A", backend: .herdr)
        let botB = Bot(name: "Bot B", backend: .herdr)
        store.bots = [botA, botB]
        store.setHerdrServer(server.id, for: botA)
        store.setHerdrServer(server.id, for: botB)

        // Prime initial snapshot & per-bot boxes before counting objectWillChange.
        _ = store.attentionCache.snapshot([:])
        let boxA = store.herdrPolling.botBox(for: botA.id)
        let boxB = store.herdrPolling.botBox(for: botB.id)
        let aPresenceBefore = boxA.presenceRevision
        let aHelpersBefore = boxA.helpersRevision

        var storeBroadcasts = 0
        let cancellable = store.objectWillChange.sink { _ in storeBroadcasts += 1 }
        defer { cancellable.cancel() }

        // Mutate every high-churn polling property for Bot B and the server.
        let agentB = HerdrClient.Agent(
            address: "t-b",
            name: botB.herdrAgentName,
            state: "live",
            createdMs: 9001,
            template: "claude",
            status: .init(state: "working")
        )
        store.herdrAgentPresence[botB.id] = HerdrAgentPresence(server: server, agent: agentB, program: "Claude")
        store.herdrReadiness[botB.id] = .ready
        let parentB = HerdrHelperParent(botID: botB.id)
        store.herdrHelpers[parentB] = HerdrClient.Helpers(
            core: "c1",
            parent: agentB.ref,
            helpers: [
                HerdrClient.Helper(address: "h-b", createdMs: 9002, name: "helper-b", state: "live")
            ]
        )
        store.herdrHelperReads[parentB] = .polled
        store.helperGroupNames[parentB] = "Team"
        store.herdrAgentReadings[botB.id] = HerdrAgentReading(
            templates: [],
            ownTemplate: nil,
            sharedTemplate: nil,
            ownModel: nil,
            offered: [],
            agent: agentB,
            profiles: [],
            core: "c1"
        )
        store.herdrAIQuotas[server.id] = AIQuota.rows(
            [AIQuota(provider: "Claude", primary: .init(usedPercent: 20, windowMins: 300), updatedMs: 9003)],
            server: server,
            core: "c1"
        )
        store.helperRosters[server.id] = .available(unattributed: 0)
        store.sshLoginRequests[server.id] = server

        // 1. Monolithic AppStore.objectWillChange must NOT fire for any of these polling mutations.
        #expect(storeBroadcasts == 0, "High-churn polling mutations must not broadcast AppStore.objectWillChange (fired \(storeBroadcasts) times)")

        // 2. Bot A's scoped box must remain completely untouched.
        #expect(boxA.presenceRevision == aPresenceBefore)
        #expect(boxA.helpersRevision == aHelpersBefore)
        #expect(boxA.readiness == nil)
        #expect(boxA.reading == nil)
        #expect(!boxA.hasSidebarHelperSessions)

        // 3. Bot B's scoped box & server boxes must reflect all updates.
        #expect(boxB.presenceRevision > 0)
        #expect(boxB.helpersRevision > 0)
        #expect(boxB.readiness == .ready)
        #expect(boxB.reading?.session == agentB.ref)
        #expect(boxB.hasSidebarHelperSessions)
        #expect(store.herdrPolling.quotas.quotasByServer[server.id]?.count == 1)
        #expect(store.herdrPolling.rosters.rostersByServer[server.id] == .available(unattributed: 0))
        #expect(store.herdrPolling.sshLogins.requestsByServer[server.id] == server)

        // 4. WorkspaceAttentionCache must notice the polling change on next snapshot without having broadcast prematurely.
        let snapshot = store.attentionCache.snapshot([:])
        #expect(snapshot.activity.contains { $0.id == botB.id && $0.section == .working })
    }
}

private final class LockedValue<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T
    init(_ value: T) { self.value = value }
    func with<R>(_ body: (inout T) -> R) -> R {
        lock.withLock { body(&value) }
    }
}
