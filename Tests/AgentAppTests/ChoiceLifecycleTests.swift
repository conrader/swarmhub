import Foundation
import Testing
@testable import AgentApp

/// Only current choices matter: a card closes once it was answered (by a click or in chat), asked again, out of
/// date, withdrawn or its bot's session ended. The server decides (`card_life.rs`); the app shows the result and,
/// on a server that does not say, reads the same rules from the chat.
@Suite(.serialized) @MainActor struct ChoiceLifecycleTests {
    private static let noon = Date(timeIntervalSince1970: 1_800_000_000)

    private static func card(_ question: String) -> String {
        "Before I continue:\n\n```choices\n\(question)\n- Keep it\n- Replace it\n```"
    }

    private func fixture(now: Date = noon) -> (ServerFixture, Bot) {
        let fixture = ServerFixture { _ in (503, [:]) }
        let bot = Bot(name: "Jarvis", backend: .herdr)
        fixture.store.bots = [bot]
        fixture.store.now = { now }
        return (fixture, bot)
    }

    private func closure(_ store: AppStore, _ bot: Bot, _ row: ChatMessage, key: String = "picked.1") -> ChoiceClosure? {
        store.choiceClosure(row, target: .bot(botID: bot.id), key: key)
    }

    private func attention(_ store: AppStore) -> Int { store.attentionCache.snapshot([:]).count }

    @Test func aCardIsOpenUntilSomethingClosesIt() {
        let (fixture, bot) = fixture()
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [ChatMessage(role: .user, content: "Check the lease", createdAt: Self.noon), question]
        #expect(closure(fixture.store, bot, question) == nil)
        #expect(fixture.store.choiceStatus(question, target: .bot(botID: bot.id), key: "picked.1", binary: false).enabled)
        #expect(attention(fixture.store) == 1)
    }

    @Test func aClickAnswersIt() {
        let (fixture, bot) = fixture()
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [question, ChatMessage(role: .user, content: "Keep it", createdAt: Self.noon,
                                              metadata: [ChoiceReply.cardKey: "picked.1"], replyToID: question.id)]
        #expect(closure(fixture.store, bot, question) == .answered)
        #expect(ChoiceClosure.answered.reason(now: Self.noon) == "Answered")
    }

    @Test func aWrittenMessageClosesItImmediatelyAsAnsweredInChat() {
        let (fixture, bot) = fixture()
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [question, ChatMessage(role: .user, content: "Let's look at the van first.", createdAt: Self.noon)]
        // Deactivates immediately, before the bot replies.
        #expect(closure(fixture.store, bot, question) == .answeredInChat)
        #expect(ChoiceClosure.answeredInChat.reason(now: Self.noon) == "Answered in chat")
        #expect(!fixture.store.choiceStatus(question, target: .bot(botID: bot.id), key: "picked.1", binary: false).enabled)
        #expect(attention(fixture.store) == 0)
        // Stays deactivated while the bot streams and after its reply lands.
        let reply = ChatMessage(role: .assistant, content: "", createdAt: Self.noon, isStreaming: true, turnState: .incomplete)
        bot.messages.append(reply)
        #expect(closure(fixture.store, bot, question) == .answeredInChat)
        reply.content = "The van is booked for 9."
        reply.isStreaming = false
        reply.turnState = .finished
        #expect(closure(fixture.store, bot, question) == .answeredInChat)
        #expect(!fixture.store.choiceStatus(question, target: .bot(botID: bot.id), key: "picked.1", binary: false).enabled)
    }

    @Test func aQueuedOrPendingTypedMessageDeactivatesEvenWhenServerReportsOpen() {
        let (fixture, bot) = fixture()
        let store = fixture.store
        let serverOpen = [ChoiceLifecycle.serverKey("picked.1"): ChoiceLifecycle.encode(state: "open", askedMs: 1_800_000_000_000, note: nil, reason: "Open", seen: Self.noon)]
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon, metadata: serverOpen)
        bot.messages = [question, ChatMessage(role: .system, content: "Reconnecting…", createdAt: Self.noon)]
        // A system row alone never closes the card.
        #expect(closure(store, bot, question) == nil)
        #expect(store.choiceStatus(question, target: .bot(botID: bot.id), key: "picked.1", binary: false).enabled)

        // A queued outgoing user message deactivates immediately, even while the server still says "open".
        let queued = ChatMessage(role: .user, content: "Keep it for now.", createdAt: Self.noon, metadata: [TurnWaitCopy.key: "waiting"])
        bot.messages = [question, queued, ChatMessage(role: .system, content: TurnWaitCopy.busy, createdAt: Self.noon, metadata: [TurnWaitCopy.key: "line"])]
        #expect(closure(store, bot, question) == .answeredInChat)
        #expect(!store.choiceStatus(question, target: .bot(botID: bot.id), key: "picked.1", binary: false).enabled)
        #expect(attention(store) == 0)

        // A burst-held outgoing user message also deactivates immediately.
        let held = ChatMessage(role: .user, content: "Keep it.", createdAt: Self.noon, metadata: [QuickAckKey.held: UUID().uuidString])
        bot.messages = [question, held]
        #expect(closure(store, bot, question) == .answeredInChat)

        // A pending steer message also deactivates immediately.
        let steer = ChatMessage(role: .user, content: "Actually replace it.", createdAt: Self.noon, metadata: [SteerKey.steer: "sent"])
        bot.messages = [question, steer]
        #expect(closure(store, bot, question) == .answeredInChat)

        // In a group chat, a queued message addressed to the card's bot deactivates it immediately.
        let other = Bot(name: "Infra", backend: .herdr)
        store.bots = [bot, other]
        let group = GroupChat(name: "Team", memberIDs: [bot.id, other.id])
        store.groups = [group]
        let groupCard = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon, metadata: serverOpen, authorID: bot.id)
        group.messages = [groupCard, ChatMessage(role: .user, content: "Infra, check CI.", createdAt: Self.noon,
                                                 metadata: [TurnWaitCopy.recipients: other.id.uuidString, TurnWaitCopy.key: "waiting"])]
        #expect(store.choiceClosure(groupCard, target: .group(groupID: group.id, botID: bot.id), key: "picked.1") == nil)
        group.messages.append(ChatMessage(role: .user, content: "Keep the lease.", createdAt: Self.noon,
                                          metadata: [TurnWaitCopy.recipients: bot.id.uuidString, TurnWaitCopy.key: "waiting"]))
        #expect(store.choiceClosure(groupCard, target: .group(groupID: group.id, botID: bot.id), key: "picked.1") == .answeredInChat)
    }

    @Test func onlyAWrittenMessageRightAfterTheCardsReplySettlesIt() {
        let (fixture, bot) = fixture()
        let store = fixture.store
        // A click on one card never settles its sibling.
        let two = ChatMessage(role: .assistant, content: "Two things.\n\n```choices\nWhich van?\n- Big\n- Small\n```\n\n" + Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [two, ChatMessage(role: .user, content: "Big", createdAt: Self.noon, metadata: [ChoiceReply.cardKey: "picked.1"], replyToID: two.id),
                        ChatMessage(role: .assistant, content: "Booked the big van.", createdAt: Self.noon)]
        #expect(closure(store, bot, two) == .answered)
        #expect(closure(store, bot, two, key: "picked.3") == nil)
        // A card in an earlier reply is not settled by a message written after a later reply.
        let earlier = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [earlier, ChatMessage(role: .assistant, content: "The tests passed.", createdAt: Self.noon),
                        ChatMessage(role: .user, content: "Book the van.", createdAt: Self.noon),
                        ChatMessage(role: .assistant, content: "Booked.", createdAt: Self.noon)]
        #expect(closure(store, bot, earlier) == nil)
        // "Ask again" and rows the app sends for the person are not the person writing.
        let asked = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [asked, ChatMessage(role: .user, content: ChoiceLifecycle.askAgainText("Keep the old lease?"), createdAt: Self.noon,
                                           metadata: [ChoiceLifecycle.askAgainKey: "picked.1"], replyToID: asked.id),
                        ChatMessage(role: .user, content: "Goal step 2", createdAt: Self.noon, metadata: [GoalKey.attempt: UUID().uuidString]),
                        ChatMessage(role: .assistant, content: "Still relevant.", createdAt: Self.noon)]
        #expect(closure(store, bot, asked) == nil)
    }

    @Test func inAGroupOnlyAMessageToTheCardsBotSettlesIt() {
        let (fixture, bot) = fixture()
        let store = fixture.store
        let other = Bot(name: "Infra", backend: .herdr)
        store.bots = [bot, other]
        let group = GroupChat(name: "Team", memberIDs: [bot.id, other.id])
        store.groups = [group]
        let card = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon, authorID: bot.id)
        group.messages = [card, ChatMessage(role: .user, content: "Infra, check the build.", createdAt: Self.noon,
                                            metadata: [TurnWaitCopy.recipients: other.id.uuidString]),
                          ChatMessage(role: .assistant, content: "Green.", createdAt: Self.noon, authorID: other.id),
                          ChatMessage(role: .assistant, content: "Still waiting on the lease.", createdAt: Self.noon, authorID: bot.id)]
        #expect(store.choiceClosure(card, target: .group(groupID: group.id, botID: bot.id), key: "picked.1") == nil)
    }

    @Test func aCardTheServerReportsOpenIsNeverOutOfDate() {
        // Asked four days ago and kept open: the feed said so an hour ago.
        let now = Self.noon.addingTimeInterval(4 * 24 * 3600)
        let (fixture, bot) = fixture(now: now)
        let kept = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                               metadata: [ChoiceLifecycle.serverKey("picked.1"): ChoiceLifecycle.encode(state: "open", askedMs: 1_800_000_000_000, note: nil, reason: "Open",
                                                                                                    seen: now.addingTimeInterval(-3600))])
        bot.messages = [kept]
        #expect(closure(fixture.store, bot, kept) == nil)
        // Not heard of for days: the chat's rules decide again, but never call a card the server kept open out of date.
        kept.metadata[ChoiceLifecycle.serverKey("picked.1")] = ChoiceLifecycle.encode(state: "open", askedMs: 1_800_000_000_000, note: nil, reason: "Open",
                                                                                      seen: Self.noon)
        #expect(closure(fixture.store, bot, kept) == nil)
        bot.messages += [ChatMessage(role: .user, content: "Forget the lease.", createdAt: now), ChatMessage(role: .assistant, content: "OK.", createdAt: now)]
        #expect(closure(fixture.store, bot, kept) == .answeredInChat)
    }

    @Test func aCardTheLatestReplyAsksAgainStaysOpenAndTheOlderOneIsReplaced() {
        let (fixture, bot) = fixture()
        let first = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        let again = ChatMessage(role: .assistant, content: "I'd keep it.\n\n" + Self.card("keep the  old lease"), createdAt: Self.noon)
        let otherOptions = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?").replacingOccurrences(of: "- Replace it", with: "- Sell it"), createdAt: Self.noon)
        bot.messages = [first, otherOptions]
        #expect(closure(fixture.store, bot, first) == nil, "other options make another question")
        bot.messages = [first, ChatMessage(role: .user, content: "What do you think?", createdAt: Self.noon), again]
        #expect(closure(fixture.store, bot, first) == .replaced)
        #expect(ChoiceClosure.replaced.reason(now: Self.noon) == "Replaced by a newer question")
        #expect(closure(fixture.store, bot, again) == nil)
        // In the latest reply, after the person's message: open.
        let (other, latest) = self.fixture()
        let card = ChatMessage(role: .assistant, content: Self.card("Which van?"), createdAt: Self.noon)
        latest.messages = [ChatMessage(role: .user, content: "Book a van", createdAt: Self.noon), card]
        #expect(closure(other.store, latest, card) == nil)
        #expect(attention(fixture.store) == 1 && attention(other.store) == 1)
    }

    @Test func aCardOlderThanADayIsOutOfDateAndOffersToAskAgain() {
        let (fixture, bot) = fixture(now: Self.noon.addingTimeInterval(26 * 3600))
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [question]
        let closed = closure(fixture.store, bot, question)
        #expect(closed == .outOfDate(asked: Self.noon))
        #expect(closed?.reason(now: Self.noon.addingTimeInterval(26 * 3600)) == "Out of date (asked 26 h ago)")
        #expect(closed?.reason(now: Self.noon.addingTimeInterval(72 * 3600)) == "Out of date (asked 3 days ago)")
        #expect(closed?.asksAgain == true && ChoiceClosure.replaced.asksAgain == false)
        #expect(ChoiceLifecycle.askAgainText("Keep the old lease?") == "Is this still relevant? Keep the old lease?")
        #expect(attention(fixture.store) == 0)
    }

    @Test func sleepNeverClosesOrGreysACard() {
        let (fixture, bot) = fixture()
        let question = ChatMessage(role: .assistant, content: Self.card("Which clause?"), createdAt: Self.noon)
        bot.messages = [question]
        fixture.store.applySleepingBots([bot.id.uuidString.lowercased()], on: fixture.server)
        #expect(fixture.store.isSleeping(bot))
        // Asleep is not ended: the card still waits, and still counts.
        #expect(closure(fixture.store, bot, question) == nil)
        #expect(attention(fixture.store) == 1)
        // Only the server says a session ended (its bot was removed).
        #expect(ChoiceClosure.sessionEnded.reason(now: Self.noon) == "The bot's session ended")
    }

    @Test func theServerDecidesWhereItSaysWithdrawnOrKeptOpen() throws {
        let (fixture, bot) = fixture(now: Self.noon.addingTimeInterval(30 * 3600))
        let store = fixture.store
        let withdrawn = ChatMessage(role: .assistant, content: Self.card("Release 0.8.153?"), createdAt: Self.noon,
                                    metadata: ["herdrJournal": "\(fixture.server.id):41"])
        let kept = ChatMessage(role: .assistant, content: "Two things.\n\n```choices\nA?\n- Yes\n- No\n```\n\n" + Self.card("Keep the old lease?"),
                               createdAt: Self.noon, metadata: ["herdrJournal": "\(fixture.server.id):40 \(fixture.server.id):42"])
        bot.messages = [withdrawn, kept]
        store.setHerdrServer(fixture.server.id, for: bot)
        let json = """
        {"items":[],"more":false,"cards":[
          {"id":7,"bot":"\(bot.id.uuidString.lowercased())","journal":41,"card":0,"state":"withdrawn","reason":"Withdrawn by the bot: 0.8.154 shipped","note":"0.8.154 shipped","asked_ms":1800000000000,"kept":false},
          {"id":8,"bot":"\(bot.id.uuidString.lowercased())","journal":42,"card":1,"state":"open","reason":"Open","note":null,"asked_ms":1800000000000,"kept":true,
           "question":"Keep the old lease?","options":["Keep it","Replace it"]}]}
        """
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let page = try decoder.decode(HerdrClient.TeamPage.self, from: Data(json.utf8))
        #expect(store.applyServerCards(page.cards, on: fixture.server))
        #expect(!store.applyServerCards(page.cards, on: fixture.server), "nothing changes the second time")
        #expect(closure(store, bot, withdrawn) == .withdrawn("0.8.154 shipped"))
        #expect(ChoiceClosure.withdrawn("0.8.154 shipped").reason(now: Self.noon) == "Withdrawn by the bot: 0.8.154 shipped")
        // The second card of the reply (block 3) was kept open past a day; the first, unknown to the server, is out of date.
        #expect(closure(store, bot, kept, key: "picked.3") == nil)
        #expect(closure(store, bot, kept, key: "picked.1") == .outOfDate(asked: Self.noon))
        #expect(attention(store) == 1)
        // A click still answers at once, before the server hears of it.
        kept.metadata["picked.3"] = "Keep it"
        #expect(closure(store, bot, kept, key: "picked.3") == .answered)
    }

    @Test func anOlderServerWithoutCardsFallsBackToTheChatsRules() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let page = try decoder.decode(HerdrClient.TeamPage.self, from: Data(#"{"items":[],"more":false}"#.utf8))
        #expect(page.cards == nil)
        let (fixture, bot) = fixture()
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [question, ChatMessage(role: .user, content: "Never mind, book the van.", createdAt: Self.noon),
                        ChatMessage(role: .assistant, content: "Booked.", createdAt: Self.noon)]
        #expect(!fixture.store.applyServerCards(page.cards, on: fixture.server))
        #expect(closure(fixture.store, bot, question) == .answeredInChat)
        // A saved "open" the feed has not repeated for days: the chat's rules decide again, never "out of date".
        let (later, old) = self.fixture(now: Self.noon.addingTimeInterval(4 * 24 * 3600))
        let stale = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                                metadata: [ChoiceLifecycle.serverKey("picked.1"): ChoiceLifecycle.encode(state: "open", askedMs: 1_800_000_000_000, note: nil, reason: "Open")])
        old.messages = [stale]
        #expect(closure(later.store, old, stale) == nil)
    }

    @Test func closedCardsNeverCountTowardNeedsAttentionOrTheBadge() {
        let (fixture, bot) = fixture(now: Self.noon.addingTimeInterval(3600))
        let store = fixture.store
        let replaced = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        let open = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [replaced, open]
        #expect(store.attentionCache.openCards(in: .bot(bot)).map(\.messageID) == [open.id])
        #expect(attention(store) == 1 && store.needsAttention(bot))
        // Withdrawn by the bot: nothing left to count, here or on the sidebar's badge.
        open.metadata[ChoiceLifecycle.serverKey("picked.1")] = ChoiceLifecycle.encode(state: "withdrawn", askedMs: 1_800_000_000_000, note: "done elsewhere", reason: "")
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        #expect(attention(store) == 0 && !store.needsAttention(bot))
    }

    @Test func onlyATypedMessageIsThePersonWritingNeverACardOrActionClick() throws {
        let (fixture, bot) = fixture()
        // An email draft and a choice in one reply: the person clicks Send, the bot says it sent; the choice waits.
        let reply = ChatMessage(role: .assistant, content: "Here is the email.\n\n```draft\nTo: ana@example.com\nSubject: Lease\n\nHi Ana, the lease is ready.\n```\n\n```choices\nAlso archive the thread?\n- Yes\n- No\n```", createdAt: Self.noon)
        let key = try #require(ChoiceLifecycle.cards(in: reply.content).keys.first)
        for action in ["draftSent.1", "pageReview.1", ChatChoiceInference.answerKey, "picked.9"] {
            let click = ChatMessage(role: .user, content: "Send it", createdAt: Self.noon, metadata: [ChoiceReply.cardKey: action], replyToID: reply.id)
            bot.messages = [reply, click, ChatMessage(role: .assistant, content: "Sent.", createdAt: Self.noon)]
            #expect(closure(fixture.store, bot, reply, key: key) == nil, "\(action)")
            #expect(!ChoiceLifecycle.personTyped(click), "\(action)")
        }
        let asked = ChatMessage(role: .user, content: "Is this still relevant? X", createdAt: Self.noon, metadata: [ChoiceLifecycle.askAgainKey: key], replyToID: reply.id)
        #expect(!ChoiceLifecycle.personTyped(asked))
        #expect(!ChoiceLifecycle.personTyped(ChatMessage(role: .user, content: "Is this still relevant? X", createdAt: Self.noon)))
        #expect(!ChoiceLifecycle.personTyped(ChatMessage(role: .user, content: "Hold", createdAt: Self.noon, metadata: [ChoiceReply.automaticKey: "45"])))
        #expect(!ChoiceLifecycle.personTyped(ChatMessage(role: .user, content: " ", createdAt: Self.noon)))
        let typed = ChatMessage(role: .user, content: "Archive it too.", createdAt: Self.noon, replyToID: reply.id)
        #expect(ChoiceLifecycle.personTyped(typed))
        bot.messages = [reply, typed]
        #expect(closure(fixture.store, bot, reply, key: key) == .answeredInChat)
        bot.messages.append(ChatMessage(role: .assistant, content: "Done.", createdAt: Self.noon))
        #expect(closure(fixture.store, bot, reply, key: key) == .answeredInChat)
    }

    @Test func aTurnOfSeveralRepliesGetsEachCardsOwnServerState() throws {
        let (fixture, bot) = fixture()
        let store = fixture.store
        store.setHerdrServer(fixture.server.id, for: bot)
        // Two journal replies in one row: each one's card 0 is its own card.
        let row = ChatMessage(role: .assistant, content: "```choices\nWhich van?\n- Big\n- Small\n```\n\n" + Self.card("Keep the old lease?"),
                              createdAt: Self.noon, metadata: ["herdrJournal": "\(fixture.server.id):50 \(fixture.server.id):51"])
        bot.messages = [row]
        let id = bot.id.uuidString.lowercased()
        let cards = [
            HerdrServerCard(id: 1, bot: id, journal: 50, card: 0, state: "replaced", reason: "Replaced by a newer question", askedMs: 1_800_000_000_000,
                            question: "Which van?", options: ["Big", "Small"]),
            HerdrServerCard(id: 2, bot: id, journal: 51, card: 0, state: "withdrawn", reason: "Withdrawn by the bot: done", note: "done", askedMs: 1_800_000_000_000,
                            question: "Keep the old lease?", options: ["Keep it", "Replace it"]),
        ]
        #expect(store.applyServerCards(cards, on: fixture.server))
        #expect(closure(store, bot, row, key: "picked.0") == .replaced)
        #expect(closure(store, bot, row, key: "picked.2") == .withdrawn("done"))
        // Polling again changes nothing and saves nothing.
        #expect(!store.applyServerCards(cards, on: fixture.server))
        #expect(!store.applyServerCards(cards.reversed(), on: fixture.server))
        // A card that does not match what the row shows there is left to the chat's own rules.
        let other = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                                metadata: ["herdrJournal": "\(fixture.server.id):60 \(fixture.server.id):61"])
        bot.messages = [other]
        let wrong = HerdrServerCard(id: 3, bot: id, journal: 61, card: 0, state: "withdrawn", reason: "", note: "x", askedMs: 1_800_000_000_000,
                                    question: "Which van?", options: ["Big", "Small"])
        #expect(!store.applyServerCards([wrong], on: fixture.server))
        #expect(closure(store, bot, other) == nil)
    }

    @Test func aGroupChatsCardsGetTheServersStateToo() {
        let (fixture, bot) = fixture()
        let store = fixture.store
        store.setHerdrServer(fixture.server.id, for: bot)
        let group = GroupChat(name: "Team", memberIDs: [bot.id])
        store.groups = [group]
        let card = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                               metadata: ["herdrJournal": "\(fixture.server.id):70"], authorID: bot.id)
        group.messages = [card]
        let state = HerdrServerCard(id: 4, bot: bot.id.uuidString.lowercased(), journal: 70, card: 0, state: "withdrawn", reason: "", note: "moot",
                                    askedMs: 1_800_000_000_000, question: "Keep the old lease?", options: ["Keep it", "Replace it"])
        #expect(store.applyServerCards([state], on: fixture.server))
        #expect(store.choiceClosure(card, target: .group(groupID: group.id, botID: bot.id), key: "picked.1") == .withdrawn("moot"))
    }

    @MainActor private final class Delivered { var payloads: [BotNotificationPayload] = [] }

    /// The server's main bot decides some cards before the person sees them.
    @Test func aCardWithTheMainBotIsClosedAndSilentUntilItIsThePersons() async throws {
        let (fixture, bot) = fixture()
        let store = fixture.store
        store.setHerdrServer(fixture.server.id, for: bot)
        store.selectedBot = nil
        store.notificationBook.serversDecidingFirst = [fixture.server.id]
        store.notificationBook.cardStateWait = (.milliseconds(300), .milliseconds(20))
        let delivered = Delivered()
        store.notificationBook.deliver = { delivered.payloads.append($0) }
        let id = bot.id.uuidString.lowercased()
        func state(_ state: String, _ reason: String, journal: Int) -> HerdrServerCard {
            HerdrServerCard(id: journal, bot: id, journal: journal, card: 0, state: state, reason: reason, askedMs: 1_800_000_000_000,
                            question: "Keep the old lease?", options: ["Keep it", "Replace it"])
        }
        func reply(journal: Int) -> ChatMessage {
            ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                        metadata: ["herdrJournal": "\(fixture.server.id):\(journal)"])
        }

        let gated = reply(journal: 80)
        bot.messages = [gated]
        #expect(ChoiceLifecycle.nothingToDecide(gated) == nil, "the server has not said yet")
        let hidden = state("with_main_bot", "Jarvis is deciding (until 12:07)", journal: 80)
        #expect(store.applyServerCards([hidden], on: fixture.server))
        #expect(closure(store, bot, gated) == .other("Jarvis is deciding (until 12:07)"))
        #expect(attention(store) == 0)
        #expect(ChoiceLifecycle.nothingToDecide([hidden], bot: id, journal: 80))
        #expect(!ChoiceLifecycle.nothingToDecide([hidden, state("open", "Open", journal: 80)], bot: id, journal: 80))
        store.directReplyArrived(gated, from: bot)
        try await Task.sleep(for: .milliseconds(100))
        #expect(delivered.payloads.isEmpty)

        // Its time with the main bot is up: the person can answer it, and the server's line alerts them.
        #expect(store.applyServerCards([state("open", "Open", journal: 80)], on: fixture.server))
        #expect(closure(store, bot, gated) == nil)
        #expect(store.choiceStatus(gated, target: .bot(botID: bot.id), key: "picked.1", binary: false).enabled)
        #expect(attention(store) == 1)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "notice", code: "card_fallback", text: "Card #80 needs your decision",
                                                               notify: true, isWarningTone: false) == .decision)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "notice", code: "card_fallback", text: "Jarvis decided card #81 for you",
                                                               notify: false, isWarningTone: false) == nil)

        // A server that does not say in time (this one answers 503) never costs the person an alert.
        let unknown = reply(journal: 81)
        bot.messages = [unknown]
        store.directReplyArrived(unknown, from: bot)
        #expect(delivered.payloads.isEmpty, "it waits for the card's state first")
        for _ in 0..<100 where delivered.payloads.isEmpty { try await Task.sleep(for: .milliseconds(50)) }
        #expect(delivered.payloads.map(\.kind) == [.decision])

        // Without the feature the alert goes out at once.
        store.notificationBook.serversDecidingFirst = []
        store.directReplyArrived(unknown, from: bot)
        #expect(delivered.payloads.count == 2)
    }

    /// The main bot may answer before this Mac first hears of the card: nothing is left for the person to decide.
    @Test func aCardThatClosedAlreadyRaisesNoAlert() async throws {
        let (fixture, bot) = fixture()
        let store = fixture.store
        store.setHerdrServer(fixture.server.id, for: bot)
        store.selectedBot = nil
        store.notificationBook.serversDecidingFirst = [fixture.server.id]
        store.notificationBook.cardStateWait = (.milliseconds(300), .milliseconds(20))
        let delivered = Delivered()
        store.notificationBook.deliver = { delivered.payloads.append($0) }
        let id = bot.id.uuidString.lowercased()
        func card(_ state: String, journal: Int, card: Int = 0) -> HerdrServerCard {
            HerdrServerCard(id: journal * 10 + card, bot: id, journal: journal, card: card, state: state, reason: state, askedMs: 1_800_000_000_000,
                            question: "Keep the old lease?", options: ["Keep it", "Replace it"])
        }
        for (journal, state) in [(90, "withdrawn"), (91, "answered"), (92, "answered_in_chat")] {
            let reply = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                                    metadata: ["herdrJournal": "\(fixture.server.id):\(journal)"])
            bot.messages = [reply]
            #expect(store.applyServerCards([card(state, journal: journal)], on: fixture.server))
            #expect(ChoiceLifecycle.nothingToDecide(reply) == true, "\(state)")
            #expect(ChoiceLifecycle.nothingToDecide([card(state, journal: journal)], bot: id, journal: journal), "\(state)")
            store.directReplyArrived(reply, from: bot)
        }
        try await Task.sleep(for: .milliseconds(500))
        #expect(delivered.payloads.isEmpty)
        // One card still open, or in a state only a newer app knows, is the person's.
        for state in ["open", "something_new"] {
            #expect(!ChoiceLifecycle.nothingToDecide([card("withdrawn", journal: 93), card(state, journal: 93, card: 1)], bot: id, journal: 93), "\(state)")
        }
    }

    /// The feed brings the reply and its card's end together.
    @Test(arguments: [("withdrawn", 0), ("open", 1)])
    func theHistoryImportAlertsOnlyForAnOpenCard(state: String, alerts: Int) async throws {
        let bot = Bot(name: "Infra", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let text = Self.card("Keep the old lease?")
        let fixture = ServerFixture { request in
            switch request.url?.path {
            case "/api/workspace": return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots": return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let item: [String: Any] = ["id": 11, "bot": id, "kind": "said", "journal": 41, "text": text,
                                           "at_ms": 1_800_000_000_000, "unread": true, "notify": false]
                let card: [String: Any] = ["id": 1, "bot": id, "journal": 41, "card": 0, "state": state, "reason": state,
                                           "asked_ms": 1_800_000_000_000, "question": "Keep the old lease?",
                                           "options": ["Keep it", "Replace it"]]
                let first = request.url?.query?.contains("after=0") == true
                return (200, ["items": first ? [item] : [], "more": false, "cards": [card], "card_jarvis_first": true] as [String: Any])
            default: return (404, [:])
            }
        }
        let store = fixture.store
        store.bots = [bot]
        store.selectedBot = nil
        store.setHerdrServer(fixture.server.id, for: bot)
        let delivered = Delivered()
        store.notificationBook.deliver = { delivered.payloads.append($0) }
        await store.syncTeam(fixture.server)
        #expect(bot.messages.map(\.content) == [text])
        #expect(delivered.payloads.filter { $0.kind == .decision }.count == alerts)
    }

    /// Another card that changes with every answer must not make the wait ask without a pause.
    @Test func waitingForACardsStatePausesBetweenRequests() async throws {
        let bot = Bot(name: "Infra", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let fixture = ServerFixture { request in
            guard request.url?.path == "/api/bots/history" else { return (404, [:]) }
            let card: [String: Any] = ["id": 1, "bot": id, "journal": 50, "card": 0, "state": "open", "reason": UUID().uuidString,
                                       "asked_ms": 1_800_000_000_000, "question": "Keep the old lease?",
                                       "options": ["Keep it", "Replace it"]]
            return (200, ["items": [], "more": false, "cards": [card]] as [String: Any])
        }
        let store = fixture.store
        store.bots = [bot]
        store.selectedBot = nil
        store.setHerdrServer(fixture.server.id, for: bot)
        store.notificationBook.serversDecidingFirst = [fixture.server.id]
        store.notificationBook.cardStateWait = (.milliseconds(400), .milliseconds(100))
        let delivered = Delivered()
        store.notificationBook.deliver = { delivered.payloads.append($0) }
        func reply(journal: Int) -> ChatMessage {
            ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon,
                        metadata: ["herdrJournal": "\(fixture.server.id):\(journal)"])
        }
        let new = reply(journal: 51)
        bot.messages = [reply(journal: 50), new]
        store.directReplyArrived(new, from: bot)
        for _ in 0..<100 where delivered.payloads.isEmpty { try await Task.sleep(for: .milliseconds(50)) }
        #expect(delivered.payloads.map(\.kind) == [.decision])
        let asked = fixture.paths.filter { $0 == "/api/bots/history" }.count
        #expect((1...5).contains(asked), "\(asked) requests")
    }

    @Test func askAgainIsOfferedOnce() {
        let (fixture, bot) = fixture(now: Self.noon.addingTimeInterval(26 * 3600))
        let store = fixture.store
        let question = ChatMessage(role: .assistant, content: Self.card("Keep the old lease?"), createdAt: Self.noon)
        bot.messages = [question]
        let target = ConversationActionTarget.bot(botID: bot.id)
        #expect(!store.askedChoiceAgain(question, target: target, key: "picked.1"))
        bot.messages.append(ChatMessage(role: .user, content: ChoiceLifecycle.askAgainText("Keep the old lease?"), createdAt: Self.noon,
                                        metadata: [ChoiceLifecycle.askAgainKey: "picked.1"], replyToID: question.id))
        #expect(store.askedChoiceAgain(question, target: target, key: "picked.1"))
        #expect(!store.askChoiceAgain(target: target, source: question, key: "picked.1", question: "Keep the old lease?"))
        #expect(bot.messages.count == 2)
    }

    @Test func tabAnnotatedDraftFenceAlignsAndSingleJournalVerifiesFields() throws {
        let (fixture, bot) = fixture()
        let store = fixture.store
        store.setHerdrServer(fixture.server.id, for: bot)
        let row = ChatMessage(
            role: .assistant,
            content: "```draft\tmeta\nchannel: WhatsApp\nto: Anna\n\nTab draft.\n```\n\n```draft\nchannel: Slack\nto: #ops\n\nSecond draft.\n```",
            createdAt: Self.noon,
            metadata: ["herdrJournal": "\(fixture.server.id):90"]
        )
        bot.messages = [row]
        let blocks = ChatCardParser.parseVisibleReply(row.content)
        #expect(blocks.count == 2)
        #expect(ChoiceLifecycle.key(ofDraft: 0, in: row.content) == "draftSent.0")
        #expect(ChoiceLifecycle.key(ofDraft: 1, in: row.content) == "draftSent.1")

        let id = bot.id.uuidString.lowercased()
        let matchingOptions = try #require(DraftCard(to: "Anna", body: "Tab draft.", channel: "WhatsApp").approvedFields)
            .split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.joined()
        let matching = HerdrServerCard(
            id: 20, bot: id, journal: 90, card: 0, state: "withdrawn",
            reason: "Withdrawn by the bot: Done", note: "Done",
            askedMs: 1_800_000_000_000, question: "WhatsApp to Anna: Tab draft.",
            options: [matchingOptions], kind: "draft"
        )
        let mismatched = HerdrServerCard(
            id: 21, bot: id, journal: 90, card: 0, state: "withdrawn",
            reason: "Withdrawn by the bot: Mismatch", note: "Mismatch",
            askedMs: 1_800_000_000_000, question: "Slack to #ops: Second draft.",
            options: nil, kind: "draft"
        )
        #expect(!store.applyServerCards([mismatched], on: fixture.server))
        #expect(ChoiceLifecycle.draftClosure(for: row, key: "draftSent.0") == nil)
        #expect(store.applyServerCards([matching], on: fixture.server))
        #expect(ChoiceLifecycle.draftClosure(for: row, key: "draftSent.0") == .withdrawn("Done"))
    }
}
