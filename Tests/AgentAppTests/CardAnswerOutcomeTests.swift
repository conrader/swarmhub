import Foundation
import Testing
@testable import AgentApp

/// A click on a choice card ends in a clear state, never in an alert (reported 3 Dec 04:52: a decision click showed
/// an error and did nothing). The bot waits at its terminal: the answer is queued as the next message. The card moved
/// in a reply that changed: the same card is answered where it is now. The card is gone: the chat says it was replaced.
/// The card was already answered: nothing more is sent.
@MainActor @Suite struct CardAnswerOutcomeTests {
    private let card = "```choices\nShip it tonight?\n- Yes\n- No\n```"

    private func store(reply text: String) -> (AppStore, Bot, ChatMessage) {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in TestBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Swarm Efficiency", backend: .herdr)
        store.bots = [bot]; store.selectedBot = bot
        let reply = ChatMessage(role: .assistant, content: text, turnState: .finished)
        bot.messages = [ChatMessage(role: .user, content: "Can we release?"), reply]
        return (store, bot, reply)
    }

    private func cardIndex(_ text: String) throws -> (Int, ChatBlock) {
        let blocks = ChatCardParser.parseVisibleReply(text)
        let index = try #require(blocks.firstIndex { if case .choices = $0 { true } else { false } })
        return (index, blocks[index])
    }

    @Test func anAnswerToABotWaitingAtItsTerminalIsQueuedNotRefused() throws {
        let (store, bot, reply) = store(reply: "Build is green.\n\n" + card)
        let (index, block) = try cardIndex(reply.content)
        store.herdrReadiness[bot.id] = .blocked(program: "Codex")

        #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                        choice: .option("Yes"), shownContent: reply.content))
        #expect(store.errorMessage == nil && store.modalErrorMessage == nil, "no alert")
        let answer = try #require(bot.messages.first { $0.role == .user && $0.replyToID == reply.id })
        #expect(answer.content == "Yes" && answer.metadata[TurnWaitCopy.key] == "waiting")
        #expect(answer.metadata[TurnWaitCopy.promptServer] == store.herdrServer(for: bot).id, "it goes once the terminal is ready")
        #expect(bot.messages.contains { $0.role == .system && $0.content == TurnWaitCopy.atPrompt })
        #expect(reply.metadata["picked.\(index)"] == "Yes", "the card shows the answer")
        #expect(store.hasWaitingTurn(in: bot))
    }

    @Test func aCardThatMovedInAChangedReplyIsAnsweredWhereItIsNow() throws {
        let first = "Build is green.\n\n" + card
        let (store, bot, reply) = store(reply: first)
        let (index, block) = try cardIndex(first)
        // The saved reply came in with more prose and a code block before the same card and its lead-in.
        reply.content = "Checked the logs.\n\n```sh\nswift test\n```\n\nBuild is green.\n\n" + card
        let (moved, _) = try cardIndex(reply.content)
        #expect(moved != index)

        #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                        choice: .option("No"), shownContent: first))
        #expect(store.errorMessage == nil && store.modalErrorMessage == nil)
        #expect(reply.metadata["picked.\(moved)"] == "No")
        #expect(bot.messages.contains { $0.role == .user && $0.content == "No" && $0.replyToID == reply.id })
    }

    @Test func aCardThatIsGoneSaysItWasReplaced() throws {
        let first = "Build is green.\n\n" + card
        let (store, bot, reply) = store(reply: first)
        let (index, block) = try cardIndex(first)
        reply.content = "Build is green.\n\n```choices\nShip it on Monday instead?\n- Yes\n- No\n```"

        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                         choice: .option("Yes"), shownContent: first))
        #expect(store.errorMessage == nil && store.modalErrorMessage == nil, "no alert")
        #expect(bot.messages.contains { $0.role == .system && $0.content == CardAnswerCopy.replaced })
        #expect(!bot.messages.contains { $0.role == .user && $0.replyToID == reply.id }, "nothing is sent")
    }

    @Test func aCardAlreadyAnsweredSendsNothingMore() throws {
        let (store, bot, reply) = store(reply: "Build is green.\n\n" + card)
        let (index, block) = try cardIndex(reply.content)
        #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                        choice: .option("Yes"), shownContent: reply.content))
        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                         choice: .option("No"), shownContent: reply.content))
        #expect(store.errorMessage == nil && store.modalErrorMessage == nil)
        #expect(bot.messages.filter { $0.role == .user && $0.replyToID == reply.id }.map(\.content) == ["Yes"])
        #expect(reply.metadata["picked.\(index)"] == "Yes", "the card keeps showing the first answer")
    }

    /// A card without its own question (a marker card) is only what the prose before it says. A Yes/No click on
    /// "Delete the prod DB?" must never land on a new "Keep the prod DB?" Yes/No card.
    @Test func aMarkerCardWhoseQuestionChangedIsNotAnsweredElsewhere() throws {
        let marker = "```choices\n- Yes\n- No\n```"
        let first = "Delete the prod DB?\n\n" + marker
        let (store, bot, reply) = store(reply: first)
        let (index, block) = try cardIndex(first)
        reply.content = "Done with the checks.\n\n```sh\nls\n```\n\nKeep the prod DB?\n\n" + marker

        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                         choice: .option("Yes"), shownContent: first))
        #expect(!bot.messages.contains { $0.role == .user && $0.replyToID == reply.id }, "nothing is sent")
        #expect(bot.messages.contains { $0.role == .system && $0.content == CardAnswerCopy.replaced })
        #expect(store.errorMessage == nil && store.modalErrorMessage == nil)
    }

    /// The same card whose own question stayed but whose lead-in changed is not answered either.
    @Test func aCardWhoseLeadInChangedIsNotAnsweredElsewhere() throws {
        let first = "Build is green.\n\n" + card
        let (store, bot, reply) = store(reply: first)
        let (index, block) = try cardIndex(first)
        reply.content = "Checked the logs.\n\n```sh\nswift test\n```\n\nBuild is red: two tests fail.\n\n" + card

        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: block,
                                         choice: .option("Yes"), shownContent: first))
        #expect(!bot.messages.contains { $0.role == .user && $0.replyToID == reply.id })
        #expect(bot.messages.contains { $0.role == .system && $0.content == CardAnswerCopy.replaced })
    }

    /// A draft approval ("Send it") at a terminal that waits is refused as before, never queued: delivered later it
    /// could go against another draft.
    @Test func aDraftApprovalAtAWaitingTerminalIsRefusedNotQueued() throws {
        let text = "Here is the reply.\n\n```draft\nchannel: Email\nto: maya@example.com\nsubject: Launch\n\nHi Maya, we are ready.\n```"
        let (store, bot, reply) = store(reply: text)
        let blocks = ChatCardParser.parseVisibleReply(text)
        let index = try #require(blocks.firstIndex { if case .draft = $0 { true } else { false } })
        store.herdrReadiness[bot.id] = .blocked(program: "Codex")

        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: reply.id, index: index, expected: blocks[index],
                                         shownContent: text))
        #expect(!bot.messages.contains { $0.role == .user && $0.replyToID == reply.id }, "nothing is queued")
        #expect(!store.hasWaitingTurn(in: bot))
        #expect(reply.metadata["draftSent.\(index)"] == nil)
        #expect(store.errorMessage != nil, "the terminal alert still says what to do")
    }
}
