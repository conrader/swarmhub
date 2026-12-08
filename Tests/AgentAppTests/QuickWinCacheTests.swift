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

    @Test func sidebarFragmentCacheUpdatesOnSameLengthAndHiddenTrailingRowEdits() {
        let cache = ChatTranscriptCache()
        let assistant = ChatMessage(role: .assistant, content: "Alpha build")
        let notice = ChatMessage(role: .system, content: "System notice")
        let rows = [assistant, notice]

        #expect(cache.sidebarFragment(messages: rows, revision: 1, draft: nil, isWorking: false, archiveNewest: nil) == "Alpha build")

        // Same-length in-place edit on the assistant row behind a trailing system notice, without bumping revision.
        assistant.content = "Bravo build"
        #expect(cache.sidebarFragment(messages: rows, revision: 1, draft: nil, isWorking: false, archiveNewest: nil) == "Bravo build")

        // Same-length in-place edit on a single trailing message.
        let single = [assistant]
        #expect(cache.sidebarFragment(messages: single, revision: 2, draft: nil, isWorking: false, archiveNewest: nil) == "Bravo build")
        assistant.content = "Charl build"
        #expect(cache.sidebarFragment(messages: single, revision: 2, draft: nil, isWorking: false, archiveNewest: nil) == "Charl build")
    }

    @Test func menuBarSummaryInvalidatesOnAttentionCacheInvalidationAndDismissal() {
        let (store, main) = mainBotStore()
        let choiceRow = ChatMessage(
            role: .assistant,
            content: """
            ```choices
            Pick one?
            - Option A
            - Option B
            ```
            """
        )
        main.messages = [ChatMessage(role: .user, content: "Choose"), choiceRow]
        _ = store.attentionCache.snapshot([:])

        let initial = MenuBarSummary.build(from: store)
        #expect(initial.openChoiceCardsCount == 1)
        #expect(initial.attentionCount == 1)

        // Answering/replacing the choice row triggers WorkspaceAttentionCache.invalidate() -> invalidationGeneration advances.
        let genBefore = store.attentionCache.invalidationGeneration
        choiceRow.content = "Resolved."
        #expect(store.attentionCache.invalidationGeneration > genBefore)

        let afterEdit = MenuBarSummary.build(from: store)
        #expect(afterEdit.openChoiceCardsCount == 0)
        #expect(afterEdit.attentionCount == 0)

        // Dismissing an open choice also updates MenuBarSummary immediately.
        let choiceRow2 = ChatMessage(
            role: .assistant,
            content: """
            ```choices
            Pick again?
            - Yes
            - No
            ```
            """
        )
        main.messages.append(choiceRow2)
        _ = store.attentionCache.snapshot([:])
        let beforeDismiss = MenuBarSummary.build(from: store)
        #expect(beforeDismiss.openChoiceCardsCount == 1)

        if let card = store.attentionCache.openCards(in: .bot(main)).first {
            store.dismiss(.card(card, in: .bot(main)))
        }
        let afterDismiss = MenuBarSummary.build(from: store)
        #expect(afterDismiss.openChoiceCardsCount == 0)
    }

    @Test func workspaceAttentionCacheInvalidatesWhenTurnTransitionsToStopping() {
        let (store, main) = mainBotStore()
        let row = ChatMessage(role: .assistant, content: "Working...", isStreaming: true)
        main.messages = [ChatMessage(role: .user, content: "Go"), row]
        let turn = store.beginTurn(in: main, bot: main, assistant: row)

        let first = store.attentionCache.snapshot([:])
        #expect(first.activity.contains { $0.chat.id == main.id && $0.section == .working })
        let buildsBefore = store.attentionCache.builds

        turn.stopping = true
        store.objectWillChange.send()
        let second = store.attentionCache.snapshot([:])
        #expect(store.attentionCache.builds == buildsBefore + 1)
        #expect(second.activity.isEmpty)

        // herdrStoppingBots transitions also invalidate the snapshot.
        let buildsBeforeHerdr = store.attentionCache.builds
        store.herdrStoppingBots.insert(main.id)
        _ = store.attentionCache.snapshot([:])
        #expect(store.attentionCache.builds == buildsBeforeHerdr + 1)
    }

    @Test func openCardsCacheInvalidatesOnInPlaceDraftSentAndNewNonChoiceCard() throws {
        let (store, main) = mainBotStore()
        let draftRow = ChatMessage(
            role: .assistant,
            content: """
            I drafted the reply.

            ```draft
            channel: WhatsApp
            to: Anna

            Hi Anna, see you at 9.
            ```
            """
        )
        draftRow.turnState = .incomplete
        main.messages = [ChatMessage(role: .user, content: "Draft a message"), draftRow]

        // 1. Newly-added non-choice card (finishing in-place without changing historyRevision) appears immediately.
        #expect(store.attentionCache.openCards(in: .bot(main)).isEmpty)
        draftRow.turnState = .finished
        let opened = store.attentionCache.openCards(in: .bot(main))
        #expect(opened.map(\.kind) == [.message])
        let card = try #require(opened.first)

        // 2. Marking the draft sent via in-place metadata edit invalidates the cache immediately.
        draftRow.metadata[card.key] = "sent"
        #expect(store.attentionCache.openCards(in: .bot(main)).isEmpty)
    }

    @Test func openCardsAndSnapshotInvalidateWhenServerWithdrawsDraftOnNonNewestRow() throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "s1", name: "Local", kind: .local, address: "http://127.0.0.1:8787")
        store.saveHerdrServers([server])
        let bot = Bot(name: "Comms", backend: .herdr)
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)

        let draftRow = ChatMessage(
            role: .assistant,
            content: "```draft\nchannel: WhatsApp\nto: Anna\n\nHi Anna.\n```",
            metadata: ["herdrJournal": "\(server.id):55"],
            turnState: .finished
        )
        let newerRow = ChatMessage(role: .assistant, content: "Cancelled that draft.", turnState: .finished)
        bot.messages = [draftRow, newerRow]

        #expect(store.attentionCache.snapshot([:]).count == 1)
        #expect(store.attentionCache.openCards(in: .bot(bot)).map(\.key) == ["draftSent.0"])

        let withdrawn = HerdrServerCard(
            id: 1, bot: bot.id.uuidString.lowercased(), journal: 55, card: 0, state: "withdrawn",
            reason: "Withdrawn by the bot: Cancelled", note: "Cancelled",
            askedMs: 1_800_000_000_000, kind: "draft"
        )
        #expect(store.applyServerCards([withdrawn], on: server))
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        #expect(store.attentionCache.snapshot([:]).count == 0)
    }
}
