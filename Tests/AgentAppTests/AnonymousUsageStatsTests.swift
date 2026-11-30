import Foundation
import Testing
@testable import AgentApp

@Suite("AnonymousUsageStatsTests")
struct AnonymousUsageStatsTests {
    private actor Recorder {
        var calls = 0
        var bodies: [Data] = []
        func record(_ body: Data?) {
            calls += 1
            if let body { bodies.append(body) }
        }
    }

    @MainActor
    private func makeStore() -> AppStore {
        let dir = FileManager.default.temporaryDirectory.appending(path: "usage-stats-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let suite = dir.appending(path: "prefs").path
        let defaults = UserDefaults(suiteName: suite)!
        return AppStore(
            demoMode: false,
            storeURL: dir.appending(path: "store.json"),
            autoStart: false,
            backendFactory: { _ in MockBackend() },
            keyStore: MemoryKeyStore(),
            defaults: defaults
        )
    }

    @MainActor @Test func disabledByDefaultAndSendsNothingWhenOff() async {
        let store = makeStore()
        #expect(store.defaults.bool(forKey: AnonymousUsageStats.enabledKey) == false)
        let rec = Recorder()
        let sent = await AnonymousUsageStats.sendIfNeeded(
            store: store,
            environment: [:],
            arguments: ["AgentApp"],
            transport: { req in await rec.record(req.httpBody); return 204 }
        )
        #expect(sent == false)
        #expect(await rec.calls == 0)
    }

    @MainActor @Test func optedInSendsOncePerUtcDayAndStripsAllPii() async throws {
        let store = makeStore()
        let bot = Bot(name: "SecretBotName-42", backend: .herdr)
        bot.botDescription = "Top secret /Users/alice/private-repo"
        bot.persona = "Never leak this prompt"
        store.bots.append(bot)
        store.setHerdrTemplate("codex", for: bot)
        store.defaults.set(true, forKey: AnonymousUsageStats.enabledKey)

        let rec = Recorder()
        let day1 = Date(timeIntervalSince1970: 1_796_000_000)
        let first = await AnonymousUsageStats.sendIfNeeded(
            store: store,
            now: day1,
            environment: [:],
            arguments: ["AgentApp"],
            transport: { req in await rec.record(req.httpBody); return 204 }
        )
        #expect(first == true)
        #expect(await rec.bodies.count == 1)

        // Same UTC day does not send a second ping.
        let second = await AnonymousUsageStats.sendIfNeeded(
            store: store,
            now: day1.addingTimeInterval(3600),
            environment: [:],
            arguments: ["AgentApp"],
            transport: { req in await rec.record(req.httpBody); return 204 }
        )
        #expect(second == false)
        #expect(await rec.bodies.count == 1)

        // Next UTC day sends again.
        let third = await AnonymousUsageStats.sendIfNeeded(
            store: store,
            now: day1.addingTimeInterval(86_400),
            environment: [:],
            arguments: ["AgentApp"],
            transport: { req in await rec.record(req.httpBody); return 204 }
        )
        #expect(third == true)
        let bodies = await rec.bodies
        #expect(bodies.count == 2)

        // Verify zero PII in serialized JSON payload.
        let text = String(decoding: bodies[0], as: UTF8.self)
        #expect(!text.contains("SecretBotName"))
        #expect(!text.contains("alice"))
        #expect(!text.contains("private-repo"))
        #expect(!text.contains("Never leak"))
        let decoded = try JSONDecoder().decode(AnonymousUsageStats.Payload.self, from: bodies[0])
        #expect(decoded.schema == 1)
        #expect(decoded.botCount == 1)
        #expect(decoded.providers == ["codex"])
    }
}
