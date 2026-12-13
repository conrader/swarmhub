import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized) struct VaultSessionVisibilityTests {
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

    @MainActor @Test func summaryPreparationBlocksRecoveryOnlyForItsBot() {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let bot = Bot(name: "Summarizing", backend: .herdr)
        let other = Bot(name: "Idle", backend: .herdr)
        store.bots = [bot, other]
        let box = store.herdrPolling.botBox(for: bot.id)
        box.chatSummary = .preparing
        #expect(store.vaultSessionBusy(bot))
        #expect(!store.vaultSessionBusy(other))
        box.chatSummary = .ready
        #expect(!store.vaultSessionBusy(bot))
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

    @MainActor @Test(arguments: [401, 403, 409, 502])
    func recoveryPostPreservesCarryOverOnRejection(code: Int) async throws {
        let bot = Bot(name: "Fixture", backend: .herdr)
        let name = bot.herdrAgentName
        let fixture = ServerFixture { request in
            if request.httpMethod == "POST" { return (code, [:]) }
            let agent: [String: Any] = ["name": name, "address": "t1", "created_ms": 42,
                "state": "live", "status": ["state": "idle"], "vault_session_stale": true]
            return (200, ["core": "fixture", "agents": [agent]] as [String: Any])
        }
        let store = fixture.store
        var server = fixture.server
        server.address = "https://" + fixture.host
        store.saveHerdrServers([server])
        store.bots = [bot]
        let target = HerdrClient.AgentRef(address: "t1", createdMs: 42)
        let old = HerdrAgentLaunch(server: server.id, core: "previous", address: "t0", createdMs: 1)
        let saved = AppStore.HerdrCarryOver(old: old, failedFor: old, failures: 2,
                                           at: Date(timeIntervalSince1970: 123), summaryEndsAt: "summary")
        for previous in [nil, saved] {
            store.setHerdrCarryOver(previous, for: bot)
            do {
                try await store.recoverVaultSession(for: bot, server: server, core: "fixture", target: target)
                Issue.record("Expected recovery to throw")
            } catch let failure as HerdrClient.Failure {
                #expect(failure == HerdrClient.failure(status: code, body: Data()))
            }
            #expect(!store.herdrPolling.botBox(for: bot.id).recoveringVaultSession)
            if code == 502 {
                // A gateway error cannot establish whether the old launch ended.
                #expect(store.herdrCarryOver(for: bot)?.old?.address == "t1")
            } else {
                #expect(store.herdrCarryOver(for: bot) == previous)
            }
        }
        let attempt = ["/api/workspace", "/api/vault/recover-session"]
        #expect(fixture.paths == attempt + attempt)
    }

    @MainActor private func withVaultPanel(_ view: some View, fixture: ServerFixture, size: NSSize,
                                           check: @MainActor (NSView) async throws -> Void) async throws {
        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let previous = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(previous ?? false, forAttribute: enhanced) }
        let panel = view.defaultAppStorage(fixture.store.defaults).frame(width: size.width, height: size.height)
        try await withMountedBlock(panel, fixture: fixture, size: size, check: check)
    }

    @MainActor private func expectCard(_ expected: VaultSessionStatus, in host: NSView) async throws {
        try await waitUntil(timeout: .seconds(5)) {
            host.layoutSubtreeIfNeeded()
            var visited = Set<ObjectIdentifier>()
            var details: [String] = []
            var enabled: Bool?
            @MainActor func visit(_ node: AnyObject) {
                guard visited.insert(ObjectIdentifier(node)).inserted else { return }
                switch node.accessibilityIdentifier?() {
                case "inspector.vault.status":
                    let value: String? = node.accessibilityValue?()
                    details += [value, node.accessibilityLabel?(), node.accessibilityTitle?()].compactMap { $0 }
                case "inspector.vault.recover":
                    enabled = node.isAccessibilityEnabled?()
                default: break
                }
                for child in node.accessibilityChildren?() ?? [] { visit(child as AnyObject) }
                if let view = node as? NSView { view.subviews.forEach { visit($0) } }
            }
            visit(host)
            return details.contains(expected.detail) && enabled == expected.canRecover
        }
    }

    @MainActor @Test func mountedDuringRecoveryRechecksSameLaunchAndHelpers() async throws {
        let bot = Bot(name: "Fixture", backend: .herdr)
        let name = bot.herdrAgentName
        let stale = AwaitableLog<Bool>()
        let fixture = ServerFixture { request in
            guard request.httpMethod == "GET" else { return (409, [:]) }
            let agent: [String: Any] = ["name": name, "address": "t1", "created_ms": 42,
                "state": "live", "status": ["state": "idle"], "vault_session_stale": stale.all.last ?? false]
            return (200, ["core": "fixture", "agents": [agent]] as [String: Any])
        }
        let store = fixture.store
        var server = fixture.server
        server.address = "https://" + fixture.host
        store.saveHerdrServers([server])
        store.bots = [bot]
        var agent = HerdrClient.Agent(address: "t1", name: name, state: "live", createdMs: 42,
                                      template: nil, status: .init(state: "idle"), vaultSessionStale: false)
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: agent)
        let box = store.herdrPolling.botBox(for: bot.id)
        box.recoveringVaultSession = true
        let section = VaultSessionSection(store: store, bot: bot, server: server)
        try await withVaultPanel(section, fixture: fixture, size: NSSize(width: 360, height: 240)) { host in
            try await expectCard(.recovering, in: host)
            #expect(fixture.paths.isEmpty)
            box.recoveringVaultSession = false
            try await expectCard(.notStale, in: host)
            stale.append(true)
            agent.vaultSessionStale = true
            store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: agent)
            try await expectCard(.stale(core: "fixture", target: agent.ref), in: host)
            stale.append(false)
            box.helpersRevision &+= 1
            try await expectCard(.notStale, in: host)
        }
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
            let expected: VaultSessionStatus = switch scenario {
            case "stale": .stale(core: "fixture", target: .init(address: "t1", createdMs: 42))
            case "current": .notStale
            case "busy": .busy
            case "missing": .unreported
            default: .unavailable
            }
            for tab in [AgentInfoTab.overview, .model] {
                store.infoTab = tab
                let view = InfoPanel(bot: bot)
                let size = NSSize(width: tab == .model ? ChromeMetrics.infoWidth.min : 360, height: 720)
                try await withVaultPanel(view, fixture: fixture, size: size) { host in
                    try await expectCard(expected, in: host)
                    let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                    host.cacheDisplay(in: host.bounds, to: bitmap)
                    let data = try #require(bitmap.representation(using: .png, properties: [:]))
                    try data.write(to: folder.appendingPathComponent("\(scenario)-\(tab.rawValue).png"))
                }
            }
            #expect(fixture.paths.contains("/api/workspace"))
            #expect(!fixture.paths.contains(where: { $0.hasPrefix("/api/vault") }))
        }
    }
}
