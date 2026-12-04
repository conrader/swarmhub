import Foundation
import Testing
@testable import AgentApp

// The server list and each bot's server are read from the settings once and kept until a setting changes
// (performance audit 2026-12-04, #7).

@MainActor @Suite(.serialized) struct ServerLookupCacheTests {
    private let box = HerdrServer(id: "box", name: "Box", kind: .address, address: HerdrServer.loopback(port: 8788))
    private let studio = HerdrServer(id: "studio", name: "Studio", kind: .address, address: HerdrServer.loopback(port: 8789))

    @Test func serverListIsKeptUntilItIsSaved() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let local = store.herdrServers
        let builds = store.lookupCaches.serverListBuilds
        for _ in 0..<5 { #expect(store.herdrServers == local) }
        #expect(store.lookupCaches.serverListBuilds == builds, "an unchanged list is not parsed again")

        store.saveHerdrServers(local + [box])
        #expect(store.herdrServers.map(\.id) == [local[0].id, "box"])
        // Written past the store (a setup transaction restoring its snapshot does this): still seen.
        store.defaults.set(HerdrServerList.json(local + [studio]), forKey: HerdrServer.listKey)
        #expect(store.herdrServers.map(\.id) == [local[0].id, "studio"])
        store.defaults.removeObject(forKey: HerdrServer.listKey)
        #expect(store.herdrServers == local)
    }

    @Test func botServerIsKeptUntilItIsChanged() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Runner", backend: .herdr)
        store.bots = [bot]
        store.saveHerdrServers(store.herdrServers + [box, studio])
        #expect(store.herdrServer(for: bot).id == HerdrServer.defaultID)
        let reads = store.lookupCaches.botServerReads
        for _ in 0..<5 { #expect(store.herdrServer(for: bot).id == HerdrServer.defaultID) }
        #expect(store.lookupCaches.botServerReads == reads, "an unchanged binding is not read again")

        store.setHerdrServer("box", for: bot)
        #expect(store.herdrServer(for: bot).id == "box" && store.herdrBots(on: box) == [bot])
        store.defaults.set("studio", forKey: HerdrServer.botKey(bot.id))
        #expect(store.herdrServer(for: bot).id == "studio")
        store.defaults.removeObject(forKey: HerdrServer.botKey(bot.id))
        #expect(store.herdrServer(for: bot).id == HerdrServer.defaultID)
        // A server that is gone sends its bots to the first one.
        store.setHerdrServer("studio", for: bot)
        store.saveHerdrServers(store.herdrServers.filter { $0.id != "studio" })
        #expect(store.herdrServer(for: bot).id == HerdrServer.defaultID)
    }
}
