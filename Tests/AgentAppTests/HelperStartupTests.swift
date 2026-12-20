import Foundation
import Testing
@testable import AgentApp

@MainActor
@Test(arguments: [true, false]) func coldStartShowsLiveHelpersBeforeArchivedSessionsReturn(periodic: Bool) async throws {
    let bot = Bot(name: "Runstage", backend: .herdr)
    let name = bot.herdrAgentName
    let previousName = "prior-launch-" + HerdrClient.suffix(of: name)
    let botID = bot.id.uuidString.lowercased()
    // Reduced, anonymized 0.2.152 responses. The parent predates a bot rename and
    // has both live children and saved results. An old listing never answers.
    let liveCount = LockedValue(8)
    let http = MockHTTPProtocol.serve { request in
        let parent: [String: Any] = ["address": "p", "created_ms": 100]
        switch request.url?.path {
        case "/api/workspace":
            let owner: [String: Any] = [
                "address": "p", "created_ms": 100, "name": previousName, "state": "live",
                "bot": botID, "template": "codex", "status": ["state": "working"],
                "vault_session_stale": false, "auto_restart_pending": false, "parent": NSNull()
            ]
            let children: [[String: Any]] = (1...liveCount.current).map { index in
                ["address": "h\(index)", "created_ms": 100 + index, "name": "worker\(index)-p",
                 "state": "live", "status": ["state": "working"], "parent": parent]
            }
            return (200, [
                "core": "c", "bridge": ["version": "0.2.152", "api": 3, "api_min": 1],
                "templates": [["name": "codex", "model_agent": "Codex", "discover_models": true]],
                "bot_reasoning_efforts": [botID: "high"], "agents": [owner] + children,
                "helper_parents_query": true, "helper_session_parents": [parent],
                "archived_helper_parents": [["agent": name, "core": "c", "revision": 42,
                    "session": ["address": "old", "created_ms": 1], "delegated_by": NSNull()]]
            ] as [String: Any])
        case "/api/agents/p/100/helpers":
            let helpers: [[String: Any]] = (1...liveCount.current).map { index in
                ["address": "h\(index)", "created_ms": 100 + index, "name": "worker\(index)",
                 "template": "codex", "model": "model", "difficulty": "hard", "task": "Check docs",
                 "state": "live", "status": ["state": "working"], "answered": false,
                 "open_task": true, "sidebar_summary": "Reading", "reply": NSNull()]
            }
            return (200, ["core": "c", "parent": parent, "limit": 8, "stop_after_seconds": 60,
                          "helpers": helpers, "recent_sessions": [
                            ["address": "earlier", "created_ms": 99, "name": "Earlier", "state": "finished"]
                          ]] as [String: Any])
        case "/api/agents/old/1/helpers":
            return (200, MockHTTPProtocol.PendingResponse())
        default: return (404, [:])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Test", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    let box = store.herdrPolling.botBox(for: bot.id)
    let loader = periodic ? AppStore.HelperArchiveLoader() : nil
    let refresh = Task { await store.refreshHerdrHelpers(on: server.id, archives: loader) }
    defer { refresh.cancel(); loader?.task?.cancel() }
    try await MockHTTPProtocol.log(http.host).wait { $0.contains { $0.url?.path == "/api/agents/old/1/helpers" } }
    #expect(box.codexEffort?.level == "high")
    #expect(box.hasSidebarHelperSessions && box.helpersRevision > 0)
    #expect(store.herdrHelpers[bot.id]?.inChat.count == 8)
    #expect(store.herdrHelperOverview.rows.count == 8)
    let groups = store.sidebarSessionGroups(for: bot, roots: store.sidebarRoots(for: bot))
    #expect(groups.flatMap(\.rows).filter(\.isWorking).count == 8)
    guard let loader else {
        refresh.cancel()
        await refresh.value
        return
    }
    await refresh.value
    // The next live poll must run independently, without starting a second history fetch.
    _ = liveCount.swap(7)
    await store.refreshHerdrHelpers(on: server.id, archives: loader)
    #expect(store.herdrHelpers[bot.id]?.inChat.count == 7)
    #expect(MockHTTPProtocol.recorded(http.host).filter { $0.url?.path == "/api/agents/old/1/helpers" }.count == 1)
    let history = try #require(loader.task)
    history.cancel()
    await history.value
    #expect(store.herdrHelpers[bot.id]?.inChat.count == 7)
}

@MainActor
private struct ArchiveFixture {
    let bot = Bot(name: "Ada", backend: .herdr)
    let loader = AppStore.HelperArchiveLoader()
    let hasArchive = LockedValue(true)
    let server: HerdrServer
    let http: (host: String, session: URLSession)

    init(stallFirstRequest: Bool) {
        let name = bot.herdrAgentName, hasArchive = hasArchive
        let stall = LockedValue(stallFirstRequest)
        http = MockHTTPProtocol.serve { request in
            let parent: [String: Any] = ["address": "old", "created_ms": 1]
            switch request.url?.path {
            case "/api/workspace":
                let archive: [String: Any] = ["agent": name, "core": "c", "session": parent, "revision": 42]
                return (200, ["core": "c", "agents": [], "templates": [], "helper_session_parents": [],
                              "archived_helper_parents": hasArchive.current ? [archive] : []] as [String: Any])
            case "/api/agents/old/1/helpers":
                if stall.swap(false) { return (200, MockHTTPProtocol.PendingResponse()) }
                let body: [String: Any] = ["core": "c", "parent": parent, "helpers": [
                    ["address": "h", "created_ms": 2, "name": "worker", "state": "finished", "answered": true]
                ]]
                return (200, MockHTTPProtocol.Later(until: ["/release"], status: 200, body: body))
            case "/release": return (200, [:])
            default: return (404, [:])
            }
        }
        server = HerdrServer(id: "archive", name: "Archive", kind: .address, address: "http://\(http.host)")
    }

    func makeStore() -> AppStore {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { [session = http.session] in $0.session = session }
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)
        return store
    }

    func waitForRequest(_ count: Int) async throws {
        try await MockHTTPProtocol.log(http.host).wait { requests in
            requests.filter { $0.url?.path == "/api/agents/old/1/helpers" }.count == count
        }
    }

    func release() async throws {
        _ = try await http.session.data(from: URL(string: server.address + "/release")!)
    }
}

enum ArchiveChange: CaseIterable { case reconfigure, discard, empty }

@MainActor
@Test(arguments: ArchiveChange.allCases)
func staleArchiveLoadCannotClearItsReplacement(change: ArchiveChange) async throws {
    let fixture = ArchiveFixture(stallFirstRequest: true)
    let store = fixture.makeStore(), loader = fixture.loader, server = fixture.server
    defer { loader.cancel() }
    await store.refreshHerdrHelpers(on: server.id, archives: loader)
    let old = try #require(loader.task)
    try await fixture.waitForRequest(1)

    switch change {
    case .reconfigure:
        var moved = server
        moved.address += ":8081"
        store.saveHerdrServer(moved, token: "fixture")
    case .discard:
        store.setHerdrToken("", for: server)
    case .empty:
        _ = fixture.hasArchive.swap(false)
    }
    await store.refreshHerdrHelpers(on: server.id, archives: loader)
    try #require(old.isCancelled)
    if change != .reconfigure {
        #expect(loader.task == nil)
        #expect(loader.targets.isEmpty)
        store.setHerdrToken("fixture", for: server)
        _ = fixture.hasArchive.swap(true)
        await store.refreshHerdrHelpers(on: server.id, archives: loader)
    }

    // The old task must finish its defer while the replacement still owns the same parent.
    let replacement = try #require(loader.task)
    await old.value
    try await fixture.waitForRequest(2)
    #expect(loader.task == replacement)
    let parent = try #require(loader.targets.keys.first)
    #expect(store.herdrHelperReads[parent] == nil)
    try await fixture.release()
    await replacement.value
    #expect(store.herdrHelpers[parent]?.helpers.first?.name == "worker")
    #expect(store.archivedHelperRevisions[parent] == 42)
    #expect(loader.task == nil)
}

@MainActor
@Test func pendingArchiveLoadReleasesStoreBeforeResponse() async throws {
    let fixture = ArchiveFixture(stallFirstRequest: false)
    var store: AppStore? = fixture.makeStore()
    weak var owner = store
    await store?.refreshHerdrHelpers(on: fixture.server.id, archives: fixture.loader)
    let task = try #require(fixture.loader.task)
    defer { task.cancel() }
    try await fixture.waitForRequest(1)
    store = nil
    #expect(owner == nil)
    try await fixture.release()
    await task.value
    #expect(fixture.loader.task == nil)
}
