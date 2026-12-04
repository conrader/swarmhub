import Foundation
import Testing
@testable import AgentApp

/// Konrad, 5 Dec: clicking a choice button scrolled the chat to "a different place". Every path that sends on the
/// person's behalf marks the chat as sent by the person: it returns to the newest and follows, as the composer does.
@MainActor @Suite struct SendReturnsToBottomTests {
    private let card = "```choices\nShip it tonight?\n- Yes\n- No\n```"

    private func store() -> AppStore {
        AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in TestBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    }

    /// The person scrolled up to read before answering.
    private func scrolledUp(_ store: AppStore, _ id: UUID, top: UUID) {
        store.chatScroll.personScrolled(id, delta: 4)
        store.chatScroll.saw(id, top: top, atBottom: false)
        store.chatScroll.arrived(id, count: 1)
        #expect(!store.chatScroll.follows(id) && store.chatScroll.jumpLabel(id) != nil)
    }

    private func expectPinned(_ store: AppStore, _ id: UUID, sourceLocation: SourceLocation = #_sourceLocation) {
        #expect(store.chatScroll.follows(id) && store.chatScroll.jumpLabel(id) == nil, sourceLocation: sourceLocation)
        #expect(store.chatScroll.returnsToNewest(id), "the view is told to go to the newest", sourceLocation: sourceLocation)
    }

    private func botWithCard(_ store: AppStore, content: String) -> (Bot, ChatMessage) {
        let bot = Bot(name: "Writer", backend: .herdr)
        let reply = ChatMessage(role: .assistant, content: content, turnState: .finished)
        bot.messages = [ChatMessage(role: .user, content: "Can we release?"), reply]
        store.bots = [bot]; store.selectedBot = bot
        return (bot, reply)
    }

    @Test func aChoiceCardButton() throws {
        let store = store(), (bot, reply) = botWithCard(store, content: "Build is green.\n\n" + card)
        let blocks = ChatCardParser.parseVisibleReply(reply.content)
        let index = try #require(blocks.firstIndex { if case .choices = $0 { true } else { false } })
        scrolledUp(store, bot.id, top: bot.messages[0].id)
        #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: blocks[index],
                                        choice: .option("Yes"), shownContent: reply.content))
        expectPinned(store, bot.id)
    }

    @Test func anInferredChoice() {
        let store = store(), (bot, reply) = botWithCard(store, content: "Should I start?")
        scrolledUp(store, bot.id, top: bot.messages[0].id)
        #expect(store.answerInferredChoice(target: .bot(botID: bot.id), source: reply, shownContent: reply.content, answer: .option("Yes")))
        expectPinned(store, bot.id)
    }

    @Test func aChoiceCardInAGroup() throws {
        let store = store()
        let author = Bot(name: "Author")
        let reply = ChatMessage(role: .assistant, content: card, authorID: author.id, turnState: .finished)
        let group = GroupChat(name: "Team", memberIDs: [author.id], messages: [ChatMessage(role: .user, content: "Release?"), reply])
        store.bots = [author]; store.groups = [group]
        scrolledUp(store, group.id, top: group.messages[0].id)
        #expect(store.performCardAction(target: .group(groupID: group.id, botID: author.id), sourceID: reply.id, index: 0,
                                        expected: try #require(ChatCardParser.parse(reply.content).first), choice: .option("No")))
        expectPinned(store, group.id)
    }

    @Test func askingAnOutOfDateCardAgain() {
        let store = store(), (bot, reply) = botWithCard(store, content: card)
        scrolledUp(store, bot.id, top: bot.messages[0].id)
        #expect(store.askChoiceAgain(target: .bot(botID: bot.id), source: reply, key: "picked.0", question: "Ship it tonight?"))
        expectPinned(store, bot.id)
    }

    @Test func retry() {
        let store = store(), bot = Bot(name: "Writer", backend: .herdr)
        let row = ChatMessage(role: .assistant, content: "", metadata: ["why": "offline"], turnState: .notSent)
        bot.messages = [ChatMessage(role: .user, content: "please answer"), row]
        store.bots = [bot]; store.selectedBot = bot
        scrolledUp(store, bot.id, top: bot.messages[0].id)
        store.retry(row)
        #expect(store.anyTurnRunning)
        expectPinned(store, bot.id)
    }

    @Test func aRefusedAnswerLeavesThePersonWhereTheyAre() throws {
        let store = store(), (bot, reply) = botWithCard(store, content: card)
        reply.metadata["picked.0"] = "Yes"
        scrolledUp(store, bot.id, top: bot.messages[0].id)
        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: 0,
                                         expected: try #require(ChatCardParser.parse(reply.content).first), choice: .option("No")))
        #expect(!store.chatScroll.returnsToNewest(bot.id) && !store.chatScroll.follows(bot.id))
    }
}
