import Foundation
import Testing
@testable import AgentApp

// Memos and caches that keep chat bodies and sidebar rows cheap (performance audit 2026-12-04): each is checked for
// reuse while nothing changed and for invalidation when what it reads changes.

private func block(_ json: String) -> String { "```swarmhub\n\(json)\n```" }

@MainActor private func mainBotStore() -> (store: AppStore, main: Bot) {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let main = Bot(name: "Jarvis", backend: .herdr)
    store.bots = [main]
    store.setCanManageBots(main, true)
    return (store, main)
}

@MainActor @Suite(.serialized) struct QuickWinCacheTests {
    @Test func pendingBotRequestsAreMemoizedUntilTheirInputsChange() throws {
        let (store, main) = mainBotStore()
        main.messages = [ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Legal"}"#))]
        let first = store.pendingHerdrBots(for: main)
        #expect(first.map(\.request.name) == ["Legal"])
        let builds = store.lookupCaches.pendingBotBuilds
        #expect(store.pendingHerdrBots(for: main).map(\.id) == first.map(\.id))
        #expect(store.lookupCaches.pendingBotBuilds == builds, "an unchanged chat reuses the answer")

        // A new reply replaces the older one's offer.
        main.messages.append(ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Payments"}"#)))
        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Payments"])

        // A reply still streaming offers nothing until it finishes.
        let streaming = ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Scout"}"#), isStreaming: true)
        main.messages.append(streaming)
        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Payments"])
        streaming.isStreaming = false
        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Scout"])

        // Handled through the store, or written to the settings directly: gone either way.
        let scout = try #require(store.pendingHerdrBots(for: main).first)
        store.markHerdrRequestHandled(scout.id)
        #expect(store.pendingHerdrBots(for: main).isEmpty)
        store.defaults.removeObject(forKey: AppStore.herdrHandledRequestsKey)
        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Scout"])

        // A bot with that name appears on the server: the request says its name is taken.
        let other = Bot(name: "Scout", backend: .herdr)
        store.bots.append(other)
        #expect(store.pendingHerdrBots(for: main).first?.taken == true)
        other.name = "Ranger"
        #expect(store.pendingHerdrBots(for: main).first?.taken == false)

        // Settling hides it while it lasts.
        store.herdrSettling.insert(scout.id)
        #expect(store.pendingHerdrBots(for: main).isEmpty)
        store.herdrSettling.remove(scout.id)
        #expect(store.pendingHerdrBots(for: main).count == 1)

        // A role kept for review stays offered on its own.
        let kept = HerdrCreationProposal(id: "kept#legal", request: HerdrBotRequest(name: "Keeper"), taken: false)
        main.pendingRoleReviews = [kept]
        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Keeper", "Scout"])
        main.pendingRoleReviews[0].taken = true
        #expect(store.pendingHerdrBots(for: main).first?.taken == false, "a kept role's name is checked again")
        main.pendingRoleReviews[0] = HerdrCreationProposal(id: "kept#legal", request: HerdrBotRequest(name: "Keeper", instructions: "New"), taken: false)
        #expect(store.pendingHerdrBots(for: main).first?.request.instructions == "New")
        // A same-length edit of the newest reply is seen too.
        let newest = try #require(main.messages.last)
        newest.content = newest.content.replacingOccurrences(of: "Scout", with: "Scoot")
        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Keeper", "Scoot"])
        main.canManageBots = false
        #expect(store.pendingHerdrBots(for: main).isEmpty)
    }

    @Test func revisingMultipartPartOutsideNewest60RowsInvalidatesPendingBotsCache() {
        let (store, main) = mainBotStore()
        let origin = UUID().uuidString
        let part1 = ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Legal"}"#),
                                metadata: [TurnKey.part: "1", TurnReplyText.origin: origin])
        let filler = (0..<65).map { ChatMessage(role: .user, content: "filler \($0)") }
        let part2 = ChatMessage(role: .assistant, content: "Following up.",
                                metadata: [TurnKey.part: "2", TurnReplyText.origin: origin, TurnReplyText.separator: "\n\n"])
        main.messages = [part1] + filler + [part2]

        #expect(store.pendingHerdrBots(for: main).map(\.request.name) == ["Legal"])
        // Revise part 1 in place (outside suffix(60)) without bumping historyRevision.
        part1.content = "No bot needed after all."
        #expect(store.pendingHerdrBots(for: main).isEmpty)
    }
}
