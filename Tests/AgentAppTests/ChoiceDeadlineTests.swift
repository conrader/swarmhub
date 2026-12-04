import Foundation
import Testing
@testable import AgentApp

/// A `choices` card with a default and a deadline (the 0.8.150 release question that waited 7 hours overnight).
@MainActor struct ChoiceDeadlineTests {
    static let card = """
    The release is blocked: the Browser Box image is not on GHCR yet.

    ```choices
    Push the image, or release without the Browser Box?
    - Push the image from the Mac (needs your OK)
    - Revert #382
    default: Revert #382
    deadline: 45m
    ```
    """
    static let fallback = ChoiceFallback(option: "Revert #382", minutes: 45)
    static let posted = Date(timeIntervalSince1970: 1_800_000_000)

    @Test func theDefaultAndDeadlineAreParsedAndHiddenFromTheQuestion() {
        let blocks = ChatCardParser.parseVisibleReply(Self.card)
        #expect(blocks.last == .choices(prompt: "Push the image, or release without the Browser Box?",
                                        options: ["Push the image from the Mac (needs your OK)", "Revert #382"],
                                        fallback: Self.fallback))
        // By number, any case, and other ways to write the time.
        let numbered = "```choices\nGo?\n- Yes\n- No\nDefault: 2\nDeadline: 1h30m\n```"
        #expect(ChatCardParser.parse(numbered) == [.choices(prompt: "Go?", options: ["Yes", "No"], fallback: ChoiceFallback(option: "No", minutes: 90))])
        #expect(ChoiceFallback.duration("45") == 45 && ChoiceFallback.duration("2 hours") == 120 && ChoiceFallback.duration("45 min") == 45)
        #expect(ChoiceFallback.duration("soon") == nil && ChoiceFallback.duration("5x") == nil)
        // A default that names no option, a missing deadline or an unfinished fence is no default; the lines stay visible.
        let unknown = "```choices\nGo?\n- Yes\n- No\ndefault: Maybe\ndeadline: 5m\n```"
        #expect(ChatCardParser.parse(unknown) == [.choices(prompt: "Go? default: Maybe deadline: 5m", options: ["Yes", "No"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- Yes\n- No\ndefault: No\n```") == [.choices(prompt: "Go? default: No", options: ["Yes", "No"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- Yes\n- No\ndefault: No\ndeadline: 5m") == [.choices(prompt: "Go? default: No deadline: 5m", options: ["Yes", "No"])])
        #expect(ChoiceFallback.blocksWork(Self.card) && !ChoiceFallback.blocksWork("```choices\nGo?\n- Yes\n- No\n```"))
    }

    @Test func theCardShowsTheDefaultAndTheTimeLeft() {
        #expect(Self.fallback.notice(posted: Self.posted, now: Self.posted) == "If you don't answer, Revert #382 in 45 min")
        #expect(Self.fallback.notice(posted: Self.posted, now: Self.posted.addingTimeInterval(44 * 60 + 1)) == "If you don't answer, Revert #382 in 1 min")
        #expect(ChoiceFallback(option: "Hold", minutes: 150).notice(posted: Self.posted, now: Self.posted) == "If you don't answer, Hold in 2 h 30 min")
        #expect(Self.fallback.notice(posted: Self.posted, now: Self.posted.addingTimeInterval(46 * 60)) == "If you don't answer, Revert #382 is chosen now")
        #expect(AppStore.blockingCardLine(Self.card) == "Push the image, or release without the Browser Box? Without an answer: Revert #382 after 45 min.")
    }

    private func store(at minutes: Double) -> (AppStore, Bot, ChatMessage, GroupBackend) {
        let backend = GroupBackend(name: "SwarmHub")
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let source = ChatMessage(role: .assistant, content: Self.card, createdAt: Self.posted)
        let bot = Bot(name: "SwarmHub")
        bot.messages = [source]
        store.bots = [bot]
        store.now = { Self.posted.addingTimeInterval(minutes * 60) }
        return (store, bot, source, backend)
    }

    private func click(_ store: AppStore, _ bot: Bot, _ source: ChatMessage, _ option: String) throws -> Bool {
        let blocks = ChatCardParser.parseVisibleReply(source.content)
        let block = try #require(blocks.last)
        return store.performCardAction(target: .bot(botID: bot.id), sourceID: source.id, index: blocks.count - 1,
                                       expected: block, choice: .option(option), shownContent: source.content)
    }

    @Test func afterTheDeadlineTheDefaultIsSentAsTheSameAnswerAClickSends() async throws {
        let (clicked, clickedBot, clickedSource, _) = store(at: 10)
        #expect(try click(clicked, clickedBot, clickedSource, "Revert #382"))
        let byHand = try #require(clickedBot.messages.first { $0.replyToID == clickedSource.id })

        let (store, bot, source, backend) = store(at: 10)
        #expect(store.answerOverdueChoices() == 0)
        #expect(bot.messages.count == 1)
        store.now = { Self.posted.addingTimeInterval(45 * 60) }
        #expect(store.answerOverdueChoices() == 1)
        let automatic = try #require(bot.messages.first { $0.replyToID == source.id })
        #expect(automatic.content == byHand.content && automatic.content == "Revert #382")
        #expect(automatic.metadata[ChoiceReply.cardKey] == byHand.metadata[ChoiceReply.cardKey])
        #expect(automatic.metadata[ChoiceReply.quoteKey] == byHand.metadata[ChoiceReply.quoteKey])
        #expect(source.metadata[automatic.metadata[ChoiceReply.cardKey] ?? ""] == clickedSource.metadata[byHand.metadata[ChoiceReply.cardKey] ?? ""])
        // Only the automatic one is marked, in the transcript and for the bot.
        #expect(ChoiceReply.automaticCaption(byHand) == nil)
        #expect(ChoiceReply.automaticCaption(automatic) == "Chosen automatically after 45 min")
        #expect(automatic.modelText.hasSuffix("Revert #382\n(Chosen automatically after 45 min: the person did not answer the card in time, so SwarmHub sent its default.)"))
        try await waitUntil { !store.anyTurnRunning }
        #expect(backend.sent.all.map(\.text).last?.contains("Chosen automatically after 45 min") == true)
        // Answered once only.
        #expect(store.answerOverdueChoices() == 0)
        #expect(bot.messages.filter { $0.replyToID == source.id }.count == 1)
    }

    @Test func thePersonAnsweringFirstCancelsTheDefault() async throws {
        let (store, bot, source, _) = store(at: 20)
        #expect(try click(store, bot, source, "Push the image from the Mac (needs your OK)"))
        try await waitUntil { !store.anyTurnRunning }
        store.now = { Self.posted.addingTimeInterval(60 * 60) }
        #expect(store.answerOverdueChoices() == 0)
        let replies = bot.messages.filter { $0.replyToID == source.id }
        #expect(replies.map(\.content) == ["Push the image from the Mac (needs your OK)"])
        #expect(replies.allSatisfy { ChoiceReply.automaticCaption($0) == nil })
    }

    @Test func aCardFoundLongAfterItsDeadlineIsLeftForThePerson() {
        let (store, bot, _, _) = store(at: 45 + 13 * 60)
        #expect(store.answerOverdueChoices() == 0)
        #expect(bot.messages.count == 1)
    }

    @Test func aMessageAskingToMergeOrReleaseRemindsTheBotOfThePreflightAndDefaults() {
        let note = HerdrBackend.releaseNote
        #expect(note.contains("before merging into main, run `scripts/release-preflight.sh` on the PR branch"))
        #expect(note.contains("if it fails, do not merge: report the failing line and offer to fix it"))
        #expect(note.contains("safe option that needs no consent (hold, revert, skip) as its default, with a deadline"))
        #expect(note.contains("`default: OPTION` and `deadline: 45m`") && note.contains("plan a check-in for that time"))
        #expect(note.contains("re-raise an unanswered blocking card with one line, \"Still waiting: …\", not a new card"))
        for asked in ["merge it", "merge all", "after that release new version", "release!", "go with 150 asap, ship it", "zmerguj to"] {
            #expect(ManagementIntent.mergesOrReleases(asked), "\(asked)")
        }
        for other in ["what time is it", "fix the link bug", "add a test"] {
            #expect(!ManagementIntent.mergesOrReleases(other), "\(other)")
        }
        let backend = HerdrBackend(client: HerdrClient(baseURL: URL(string: "http://127.0.0.1:1")!, token: "t"), botName: "SwarmHub", botID: UUID(), template: nil)
        #expect(backend.managementReminder(for: "merge it")?.contains(note) == true)
        #expect(backend.managementReminder(for: "how are you") == nil)
    }
}
