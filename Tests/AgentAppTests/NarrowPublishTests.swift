import Combine
import Foundation
import Testing
@testable import AgentApp

/// Performance audit 2026-12-04, items #2 and #4: a stream event publishes on the chat it changed, never store-wide,
/// and the attention snapshot rebuilds only when one of its inputs changed.
@Suite(.serialized) @MainActor struct NarrowPublishTests {
    private func streamingStore() -> (AppStore, Bot, Bot, ChatMessage) {
        let (store, writer) = steerStore(ScriptedTurnBackend())
        let bystander = Bot(name: "Bystander", backend: .herdr)
        bystander.messages = [ChatMessage(role: .user, content: "Hi"), ChatMessage(role: .assistant, content: "Hello")]
        bystander.unreadCount = 1
        store.bots = [writer, bystander]
        let row = ChatMessage(role: .assistant, content: "", isStreaming: true)
        writer.messages = [ChatMessage(role: .user, content: "Go"), row]
        return (store, writer, bystander, row)
    }

    @Test func toolAndStatusEventsPublishOnTheirBotOnly() async throws {
        let (store, writer, bystander, row) = streamingStore()
        let cache = store.attentionCache
        _ = cache.snapshot([:])
        let builds = cache.builds
        var storeUpdates = 0, writerUpdates = 0, bystanderUpdates = 0, cacheUpdates = 0
        let observations = [store.objectWillChange.sink { storeUpdates += 1 }, writer.objectWillChange.sink { writerUpdates += 1 },
                            bystander.objectWillChange.sink { bystanderUpdates += 1 }, cache.objectWillChange.sink { cacheUpdates += 1 }]
        defer { observations.forEach { $0.cancel() } }
        let pair = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        pair.continuation.yield(.status(HerdrTurnStatus.working(program: "claude").code))
        pair.continuation.yield(step(.started))
        pair.continuation.yield(step(.progress))
        pair.continuation.yield(step(.completed))
        pair.continuation.yield(.status(TurnErrorCopy.reconnecting))
        pair.continuation.yield(step(.started, "read", id: "c2"))
        pair.continuation.yield(step(.completed, "read", id: "c2"))
        pair.continuation.finish()
        _ = try await store.consumeTurn(pair.stream, assistant: row, bot: writer)
        try await Task.sleep(for: .milliseconds(20))
        #expect(row.activity?.total == 2)
        #expect(storeUpdates == 0, "A tool or status event redraws its own chat, not every view of the store")
        #expect(writerUpdates >= 7 && bystanderUpdates == 0)
        _ = cache.snapshot([:])
        #expect(cache.builds == builds && cacheUpdates == 0, "Tool progress is no input of the attention snapshot")
    }

    @Test func groupToolEventsPublishOnTheGroupAndTheMember() async throws {
        let (store, writer, bystander, _) = streamingStore()
        let group = GroupChat(name: "Team", memberIDs: [writer.id, bystander.id])
        let row = ChatMessage(role: .assistant, content: "", isStreaming: true, authorID: writer.id)
        group.messages = [ChatMessage(role: .user, content: "Go"), row]
        store.groups = [group]
        var storeUpdates = 0, groupUpdates = 0, writerUpdates = 0, bystanderUpdates = 0
        let observations = [store.objectWillChange.sink { storeUpdates += 1 }, group.objectWillChange.sink { groupUpdates += 1 },
                            writer.objectWillChange.sink { writerUpdates += 1 }, bystander.objectWillChange.sink { bystanderUpdates += 1 }]
        defer { observations.forEach { $0.cancel() } }
        let pair = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        pair.continuation.yield(step(.started))
        pair.continuation.yield(step(.completed))
        pair.continuation.finish()
        _ = try await store.consumeTurn(pair.stream, assistant: row, bot: writer, group: group)
        #expect(storeUpdates == 0)
        #expect(groupUpdates >= 2 && writerUpdates >= 2 && bystanderUpdates == 0)
    }

    @Test func attentionCacheKeepsItsSubscriptionsAndNeverPublishesStoreWide() async throws {
        let (store, writer, bystander, row) = streamingStore()
        let cache = store.attentionCache
        _ = cache.snapshot([:])
        let builds = cache.builds, subscribed = cache.subscribed
        var storeUpdates = 0, cacheUpdates = 0
        let observations = [store.objectWillChange.sink { storeUpdates += 1 }, cache.objectWillChange.sink { cacheUpdates += 1 }]
        defer { observations.forEach { $0.cancel() } }

        // An input changes: the cache publishes on itself, once, and the rebuild subscribes to nothing again.
        bystander.name = "Renamed"
        try await waitUntil(timeout: .seconds(2)) { cacheUpdates == 1 }
        #expect(storeUpdates == 0)
        #expect(cache.snapshot([:]).activity.contains { $0.chat.displayName == "Renamed" })
        #expect(cache.builds == builds + 1 && cache.subscribed == subscribed)

        // The live first-tool status of a streaming reply is no input either.
        row.metadata["status"] = "terminal"
        row.metadata[TurnKey.agent] = HerdrTurnStatus.working(program: nil).code
        try await Task.sleep(for: .milliseconds(20))
        _ = cache.snapshot([:])
        #expect(cache.builds == builds + 1 && cacheUpdates == 1)

        // A new reply: only that reply is watched in addition.
        writer.messages.append(ChatMessage(role: .assistant, content: "Done"))
        try await waitUntil(timeout: .seconds(2)) { cacheUpdates == 2 }
        _ = cache.snapshot([:])
        let perReply = cache.subscribed - subscribed
        #expect(perReply > 0 && perReply <= 5)
        #expect(storeUpdates == 0)
    }

    @Test func aWatchedReplyThatEndsStillRebuilds() async throws {
        let (store, _, _, row) = streamingStore()
        let cache = store.attentionCache
        _ = cache.snapshot([:])
        let builds = cache.builds
        row.isStreaming = false
        row.turnState = .incomplete
        #expect(cache.snapshot([:]).attention.contains { $0.detail == "Reply is incomplete" })
        #expect(cache.builds == builds + 1)
    }
}
