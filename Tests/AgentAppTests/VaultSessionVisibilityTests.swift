import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite struct VaultSessionVisibilityTests {
    @Test func bridgeMetadataAndIdleChecks() throws {
        let id = UUID()
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = """
        {"core":"fixture","agents":[{"address":"t1","created_ms":42,"name":"fixture-123456",
        "bot":"\(id.uuidString.lowercased())","state":"live","status":{"state":"idle"},"vault_session_stale":true}]}
        """
        let roster = try decoder.decode(VaultSessionRoster.self, from: Data(json.utf8))
        var agent = try #require(roster.agents.first)
        func status(_ agents: [HerdrClient.Agent], core: String? = "fixture", busy: Bool = false,
                    secure: Bool = true, owner: UUID? = nil) -> VaultSessionStatus {
            VaultSessionRoster(core: core, agents: agents).status(bot: owner ?? id, name: "fixture-123456", busy: busy, secure: secure)
        }
        let stale = VaultSessionStatus.stale(core: "fixture", target: .init(address: "t1", createdMs: 42))
        #expect(status([agent]) == stale)
        #expect(stale.canRecover)
        #expect(status([]) == .noSession)
        #expect(status([agent], core: nil) == .missingCore)
        #expect(status([agent], core: "other") != stale)
        #expect(status([agent], owner: UUID()) == .unidentified)
        #expect(status([agent, agent]) == .unidentified)
        #expect(status([agent], busy: true) == .busy)
        #expect(status([agent], secure: false) == .insecure)
        var child = agent
        child.parent = agent.ref
        #expect(status([child]) == .noSession)
        #expect(status([agent, child]) == .busy)
        agent.firstMessage = .init(sent: false)
        #expect(status([agent]) == .busy)
        agent.firstMessage = nil
        agent.vaultSessionStale = nil
        #expect(status([agent]) == .unreported)
        agent.vaultSessionStale = false
        #expect(status([agent]) == .notStale)
        #expect(!status([agent]).canRecover)
        let warm = HerdrClient.Agent(address: "t2", name: agent.name, state: "live", createdMs: 43,
                                     template: nil, status: nil, vaultSessionStale: true, warm: true)
        #expect(warm.isIdleForRollover)
        #expect(status([warm]) == .idleUnknown)
        let working = HerdrClient.Agent(address: "t3", name: agent.name, state: "live", createdMs: 44,
                                        template: nil, status: .init(state: "working"), vaultSessionStale: true)
        #expect(status([working]) == .busy)
    }

    @MainActor @Test func reconnectAndRecheckCannotRecoverAnotherLaunch() async throws {
        let bot = Bot(name: "Fixture", backend: .herdr)
        let name = bot.herdrAgentName
        let fixture = ServerFixture { request in
            let count = MockHTTPProtocol.recorded(request.url!.host!).count
            guard count > 1 else { return (503, [:]) }
            let agent: [String: Any] = ["name": name, "address": "t1", "created_ms": count,
                "state": "live", "status": ["state": "idle"], "vault_session_stale": true]
            return (200, ["core": "fixture", "agents": [agent]] as [String: Any])
        }
        let store = fixture.store
        var server = fixture.server
        server.address = "https://" + fixture.host
        store.saveHerdrServers([server])
        store.bots = [bot]
        let failed = await store.vaultSessionStatus(for: bot, server: server)
        #expect(failed == .unavailable)
        let reconnected = await store.vaultSessionStatus(for: bot, server: server)
        let target = HerdrClient.AgentRef(address: "t1", createdMs: 2)
        #expect(reconnected == .stale(core: "fixture", target: target))
        do {
            try await store.recoverVaultSession(for: bot, server: server, core: "fixture", target: target)
            Issue.record("The original session was replaced")
        } catch HerdrMoveError.undoBusy {}
        #expect(fixture.paths == Array(repeating: "/api/workspace", count: 3))
        #expect(store.herdrCarryOver(for: bot) == nil)
        #expect(!store.herdrPolling.botBox(for: bot.id).recoveringVaultSession)
        #expect(!Bot(name: "Local").showsVaultSession)
        #expect(!Bot(name: "Demo", backend: .herdr, isDemo: true).showsVaultSession)
        bot.archivedMembers = []
        #expect(!bot.showsVaultSession)
    }

    /// Offscreen only. All requests stay inside MockHTTPProtocol and only GETs may succeed.
    @MainActor @Test func syntheticDetailsScreenshots() async throws {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent("AgentAppSnapshots-vault-session")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        for scenario in ["missing", "stale", "current", "busy", "offline"] {
            let bot = Bot(name: "Fixture", backend: .herdr)
            let name = bot.herdrAgentName
            let fixture = ServerFixture { request in
                guard request.httpMethod == "GET", request.url?.path == "/api/workspace", scenario != "offline"
                else { return (503, [:]) }
                var agent: [String: Any] = ["name": name, "address": "t1", "created_ms": 42, "state": "live",
                                            "status": ["state": scenario == "busy" ? "working" : "idle"]]
                if scenario != "missing" { agent["vault_session_stale"] = scenario != "current" }
                return (200, ["core": "fixture", "agents": [agent], "templates": []] as [String: Any])
            }
            let store = fixture.store
            var server = fixture.server
            server.address = "https://" + fixture.host
            store.saveHerdrServers([server])
            store.bots = [bot]
            store.selectedBot = bot
            let status = await store.vaultSessionStatus(for: bot, server: server)
            let expected: VaultSessionStatus = switch scenario {
            case "stale": .stale(core: "fixture", target: .init(address: "t1", createdMs: 42))
            case "current": .notStale
            case "busy": .busy
            case "missing": .unreported
            default: .unavailable
            }
            #expect(status == expected)
            for tab in [AgentInfoTab.overview, .model] {
                store.infoTab = tab
                let view = InfoPanel(bot: bot).environmentObject(store).defaultAppStorage(store.defaults)
                let size = NSSize(width: tab == .model ? ChromeMetrics.infoWidth.min : 360, height: 720)
                let data = try #require(await SnapshotRenderer.png(view, size: size))
                try data.write(to: folder.appendingPathComponent("\(scenario)-\(tab.rawValue).png"))
            }
            #expect(fixture.paths.contains("/api/workspace"))
            #expect(!fixture.paths.contains(where: { $0.hasPrefix("/api/vault") }))
        }
    }
}
