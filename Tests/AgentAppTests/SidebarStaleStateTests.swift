import Foundation
import Testing
@testable import AgentApp

/// The sidebar kept a bot's helpers as "Working" hours after they answered (reported 4 Dec: apex-wave2 and apex-wave3
/// under Apex). While a turn's event stream reports a bot's helpers, polling leaves that bot's helper list alone. A
/// stream whose end never reached the store (the turn hung, or its last note was dropped) kept that hold for good, so
/// nothing read the helpers again. A stream that has said nothing about them for a while no longer holds them.
@MainActor @Suite struct SidebarStaleStateTests {
    private let parent = HerdrClient.AgentRef(address: "parent", createdMs: 1)

    @Test func helpersHeldByAStreamThatWentQuietAreReadAgainByPolling() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Apex", backend: .herdr)
        store.bots = [bot]
        let serverID = store.herdrServer(for: bot).id
        let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "fixture", "templates": [], "helper_results": true,
                              "bridge": ["version": "0.2.61", "api": 3, "api_min": 1],
                              "helper_session_parents": [["address": "parent", "created_ms": 1]], "archived_helper_parents": [],
                              "agents": [["address": "parent", "created_ms": 1, "name": name, "state": "live"],
                                         ["address": "child", "created_ms": 2, "name": "apex-wave2", "state": "live",
                                          "parent": ["address": "parent", "created_ms": 1], "status": ["state": "done"]]]])
            case "/api/agents/parent/1/helpers":
                return (200, ["core": "fixture", "parent": ["address": "parent", "created_ms": 1], "helpers": [
                    ["address": "child", "created_ms": 2, "name": "apex-wave2", "state": "live", "status": ["state": "done"],
                     "answered": true, "reply": ["id": 9, "text": "Wave 2 done."]]
                ]])
            default: return (404, [:])
            }
        }
        store.saveHerdrServer(HerdrServer(id: serverID, name: "Test", kind: .address, address: "http://\(http.host)"), token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        let start = Date(timeIntervalSince1970: 1_800_000_000)
        store.now = { start }

        // A turn's stream reported the helper working, and its end never came.
        let working = HerdrClient.Helper(address: "child", createdMs: 2, name: "apex-wave2", state: "live", status: .init(state: "working"))
        store.herdrLive(.following(true), botID: bot.id)
        store.herdrLive(.helpers(.init(core: "fixture", parent: parent, helpers: [working])), botID: bot.id)
        await store.refreshHerdrHelpers(on: serverID)
        #expect(store.herdrHelpers[bot.id]?.helpers.first?.isWorking == true, "a live stream still owns the list")

        store.now = { start.addingTimeInterval(AppStore.streamedHelpersLifetime + 1) }
        await store.refreshHerdrHelpers(on: serverID)
        let shown = try #require(store.herdrHelpers[bot.id]?.helpers.first)
        #expect(!shown.isWorking && shown.statusLine == "Answered", "the quiet stream no longer hides what the server says")
        #expect(!store.hasActiveCodingAgent(bot))
    }

    /// The end of a stream releases only the hold its own server took: a stream that ended on the bot's old server
    /// does not release the hold of a turn now streaming on its new one.
    @Test func aStreamEndReleasesOnlyItsOwnServersHold() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Apex", backend: .herdr)
        store.bots = [bot]
        let parent = HerdrHelperParent(botID: bot.id)
        store.herdrLive(.following(true), botID: bot.id, server: "new")
        store.herdrLive(.following(false), botID: bot.id, server: "old")
        #expect(store.herdrStreamingParents.contains(parent), "the old server's end leaves the new turn's hold")
        store.herdrLive(.following(false), botID: bot.id, server: "new")
        #expect(!store.herdrStreamingParents.contains(parent))
    }
}
