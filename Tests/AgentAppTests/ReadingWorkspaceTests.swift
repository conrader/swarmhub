import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor @Suite(.serialized) struct ReadingWorkspaceTests {
    @Test func emptyReadingColumnHasNoSize() {
        _ = NSApplication.shared
        let host = NSHostingView(rootView: ReadingColumn { EmptyView() })
        host.frame = CGRect(x: 0, y: 0, width: 350, height: 40)
        host.layoutSubtreeIfNeeded()
        #expect(host.fittingSize == .zero)
    }

    @Test func onlyLastCompletedBurstCarriesTheRunSummary() {
        let message = ChatMessage(role: .assistant, content: "Done")
        var activity = ToolActivity()
        for id in ["one", "two"] {
            activity.steps.append(ToolStep(name: "Read", preview: nil, startedAt: .now, finishedAt: .now, callID: id, textOffset: 0))
        }
        activity.total = 2
        message.activity = activity
        message.turnState = .finished
        #expect(ActivityRow(message: message).showsRunSummary)
        #expect(!ActivityRow(message: message, range: 0..<1).showsRunSummary)
        #expect(ActivityRow(message: message, range: 1..<2).showsRunSummary)
        message.turnState = .stopped
        #expect(!ActivityRow(message: message).showsRunSummary)
    }

    @Test func pooledInspectorStartsRefreshingWhenRevealed() async throws {
        let fixture = ServerFixture { _ in (200, ["generated_ms": 42]) }
        let bot = Bot(name: "Offline", backend: .herdr)
        fixture.store.bots = [bot]
        let box = PooledHostActiveBox(isActive: false)
        let panel = BotTodosPanel(bot: bot).environment(\.pooledHostActiveBox, box)
        try await withMountedBlock(panel, fixture: fixture) { host in
            _ = try await mountedText(host)
            #expect(!fixture.paths.contains("/api/fleet/todos"))
            box.isActive = true
            try await waitUntil(timeout: .seconds(5)) {
                fixture.store.fleetTodosByServer[fixture.server.id]?.generatedMs == 42
            }
        }
    }

    @Observable final class Selection {
        var bot: Bot
        init(_ bot: Bot) { self.bot = bot }
    }

    private struct SwitchingChat: View {
        let selection: Selection
        var body: some View { ChatView(bot: selection.bot) }
    }

    @Test func usageActionsFollowSelectedBotAndLiveUpdates() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        let first = Bot(name: "First", backend: .herdr)
        let second = Bot(name: "Second", backend: .herdr)
        store.bots = [first, second]
        store.selectedBot = first
        let selection = Selection(first)
        let entry = store.usageEntry(for: first)
        try await withAccessibleBlock(SwitchingChat(selection: selection), fixture: fixture) { host in
            @MainActor func contextActions() -> [String] {
                host.layoutSubtreeIfNeeded()
                let menu = element("chat.actions", in: host)
                return (menu?.accessibilityCustomActions?() ?? []).map(\.name).filter { $0.hasPrefix("Context") }
            }
            let agent = HerdrClient.Agent(address: "first", name: "First", state: "running", createdMs: 1,
                template: "codex", status: .init(state: "idle"),
                sessionUsage: .init(contextTokens: 42, windowTokens: 100, totalTokens: 100, opencodeCostUsd: nil))
            store.herdrAgentPresence[first.id] = .init(server: store.herdrServer(for: first), agent: agent)
            entry.usage = nil // Presence is available before the observed entry has usage.
            try await waitUntil(timeout: .seconds(4)) { contextActions() == ["Context window usage · 42%"] }
            entry.usage = .init(contextTokens: 25, windowTokens: 100, totalTokens: 100, opencodeCostUsd: nil)
            try await waitUntil(timeout: .seconds(4)) { contextActions() == ["Context window usage · 25%"] }
            entry.usage = .init(contextTokens: 90, windowTokens: 100, totalTokens: 100, opencodeCostUsd: nil)
            try await waitUntil(timeout: .seconds(4)) { contextActions() == ["Context window usage · 90%"] }
            store.herdrAgentPresence[first.id] = nil
            store.selectedBot = second
            selection.bot = second
            try await waitUntil(timeout: .seconds(4)) { element("chat.actions", in: host) != nil && contextActions().isEmpty }
            store.usageEntry(for: second).usage = .init(contextTokens: 7, windowTokens: 100, totalTokens: 100, opencodeCostUsd: nil)
            try await waitUntil(timeout: .seconds(4)) { contextActions() == ["Context window usage · 7%"] }
            entry.usage = nil
            #expect(contextActions() == ["Context window usage · 7%"])
        }
        try await withAccessibleBlock(ComposerContextUsage(store: store, bot: first, usageEntry: entry), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Context usage unavailable"))
        }
    }
}
