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
