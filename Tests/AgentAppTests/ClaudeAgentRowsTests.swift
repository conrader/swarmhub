import Foundation
import Testing
@testable import AgentApp

/// Rows for a bot's Claude sub-agents: a real duration or none, and only sessions that still need the person in
/// Needs Attention.
@MainActor @Suite struct ClaudeAgentRowsTests {
    private func thread(_ id: String, parent: String = "main", state: String, created: Int64, completed: Int64? = nil,
                        reply: String = "") -> HerdrClient.NativeThread {
        .init(id: id, parent: parent, runtime: .claude, name: id, model: nil, createdMs: created, completedMs: completed,
              state: state, task: "", reply: reply)
    }

    @Test func durationRunsFromStartToCompletionAndIsAbsentWhenUnknown() {
        #expect(thread("real", state: "answered", created: 1_000, completed: 6_000).elapsedMs(nowMs: 9_000) == 5_000)
        #expect(thread("busy", state: "working", created: 1_000).elapsedMs(nowMs: 4_000) == 3_000)
        // A row whose start was never seen carries its end as its start: no fake 0s.
        #expect(thread("aside", state: "answered", created: 6_000, completed: 6_000).elapsedMs(nowMs: 9_000) == nil)
        #expect(thread("open", state: "answered", created: 1_000).elapsedMs(nowMs: 9_000) == nil)
        #expect(thread("old", state: "answered", created: 0, completed: 6_000).elapsedMs(nowMs: 9_000) == nil)
        #expect(thread("busy", state: "working", created: 1_000).elapsedMs(nowMs: nil) == nil)
    }

    @Test func needsAttentionLeavesOutFinishedSessionsAndTheirCount() throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Reactor", backend: .herdr)
        store.bots = [bot]
        store.setAutoHideFinishedHelpers(false)
        let root = HerdrHelperParent(botID: bot.id)
        let owner = HerdrClient.AgentRef(address: "reactor", createdMs: 1)
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        let answered = thread("answered", state: "answered", created: now - 9_000, completed: now - 4_000, reply: "Done")
        let stopped = thread("stopped", state: "stopped", created: now - 9_000, completed: now - 4_000)
        let review = thread("review", state: "finished", created: now - 9_000, completed: now - 4_000)
        let check = thread("check", parent: "review", state: "working", created: now - 3_000)
        store.herdrHelpers[root] = .init(core: "core", parent: owner, helpers: [], claudeThreads: [answered, stopped, review, check])
        let before = store.attentionCache.snapshot([:]).count

        func shown() -> [String] { store.sidebarSessionGroups(for: bot, roots: [root]).flatMap(\.rows).map(\.selection.helperID) }
        #expect(shown() == ["answered", "stopped", "review", "check"])
        store.showOnlyAttention = true
        // The working child keeps the path to it; finished sessions stay in the normal sidebar only.
        #expect(shown() == ["review", "check"])
        #expect(store.attentionCache.snapshot([:]).count == before)
        #expect(!store.needsAttention(bot))
        store.herdrHelpers[root]?.claudeThreads = [answered, stopped]
        #expect(shown().isEmpty)
        store.showOnlyAttention = false
        #expect(shown() == ["answered", "stopped"])
    }
}
