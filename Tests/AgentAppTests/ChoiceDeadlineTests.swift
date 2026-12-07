import Foundation
import Testing
@testable import AgentApp

/// Legacy `choices` card default/deadline stripping, disabled automatic defaults,
/// and backward-compatible rendering of historical `Chosen automatically after ...` transcript rows.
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

    @Test func legacyDefaultAndDeadlineLinesAreStrippedWhileKeepingRecommended() {
        let blocks = ChatCardParser.parseVisibleReply(Self.card)
        #expect(blocks.last == .choices(prompt: "Push the image, or release without the Browser Box?",
                                        options: ["Push the image from the Mac (needs your OK)", "Revert #382"],
                                        fallback: Self.fallback))
        let withRecommended = """
        ```choices
        Merge #50 now?
        - Merge #50
        - don't merge #50
        recommended: Merge #50
        default: don't merge #50
        deadline: 45m
        ```
        """
        #expect(ChatCardParser.parse(withRecommended) == [
            .choices(prompt: "Merge #50 now?",
                     options: ["Merge #50", "don't merge #50"],
                     fallback: ChoiceFallback(option: "don't merge #50", minutes: 45),
                     recommended: "Merge #50")
        ])
        // By number, any case, and other ways to write the time.
        let numbered = "```choices\nGo?\n- Yes\n- No\nDefault: 2\nDeadline: 1h30m\n```"
        #expect(ChatCardParser.parse(numbered) == [.choices(prompt: "Go?", options: ["Yes", "No"], fallback: ChoiceFallback(option: "No", minutes: 90))])
        #expect(ChoiceFallback.duration("45") == 45 && ChoiceFallback.duration("2 hours") == 120 && ChoiceFallback.duration("45 min") == 45)
        #expect(ChoiceFallback.duration("soon") == nil && ChoiceFallback.duration("5x") == nil)
        #expect(ChoiceFallback.duration("99999999999999999h") == nil && ChoiceFallback.duration("99999999999999999999") == nil
                && ChoiceFallback.duration("9999999m") == nil && ChoiceFallback.duration("10081m") == nil)
        // A default that names no option, a missing deadline or an unfinished fence is no default; the lines stay visible.
        let unknown = "```choices\nGo?\n- Yes\n- No\ndefault: Maybe\ndeadline: 5m\n```"
        #expect(ChatCardParser.parse(unknown) == [.choices(prompt: "Go? default: Maybe deadline: 5m", options: ["Yes", "No"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- Yes\n- No\ndefault: No\n```") == [.choices(prompt: "Go? default: No", options: ["Yes", "No"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- Yes\n- No\ndefault: No\ndeadline: 5m") == [.choices(prompt: "Go? default: No deadline: 5m", options: ["Yes", "No"])])
    }

    @Test func notificationsAndChoiceCardsNeverShowAutoAnswerPromiseOrCountdown() {
        let blockingLine = AppStore.blockingCardLine(Self.card)
        #expect(blockingLine == "Push the image, or release without the Browser Box?")
        #expect(!blockingLine.contains("Without an answer"))
        #expect(!blockingLine.contains("45 min"))

        let decisionLine = NotificationClassifier.decisionBody(from: Self.card)
        #expect(decisionLine == "Push the image, or release without the Browser Box?")
        #expect(!decisionLine.contains("Without an answer"))
        #expect(!decisionLine.contains("45 min"))

        // ChoiceFallback.posted still counts from the reply's end for 24h card lifecycle expiry.
        let reply = ChatMessage(role: .assistant, content: Self.card, createdAt: Self.posted)
        reply.runSummary = RunSummary(model: nil, seconds: 20 * 60, tools: 0)
        #expect(ChoiceFallback.posted(reply) == Self.posted.addingTimeInterval(20 * 60))

        // ChoicesCard constructs cleanly with recommended option and no automatic-default footer.
        let view = ChoicesCard(
            prompt: "Merge #50 now?",
            options: [ChatChoiceOption(label: "Merge #50", reply: "Merge #50"),
                      ChatChoiceOption(label: "Hold", reply: "Hold")],
            picked: nil,
            enabled: true,
            recommended: "Merge #50"
        ) { _ in }
        #expect(view.recommended == "Merge #50" && view.enabled)
    }

    private func herdrStore() -> (AppStore, Bot, ChatMessage, HerdrServer) {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in GroupBackend(name: "SwarmHub") },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
        let source = ChatMessage(role: .assistant, content: Self.card, createdAt: Self.posted, metadata: ["herdrJournal": "one:77"])
        let bot = Bot(name: "SwarmHub")
        bot.backend = .herdr
        bot.messages = [source]
        store.bots = [bot]
        return (store, bot, source, server)
    }

    private func line(_ id: Int, journal: Int? = 77, text: String = "Chosen automatically after 45 min: Revert #382") -> HerdrClient.TeamPage.Entry {
        HerdrClient.TeamPage.Entry(id: id, bot: "x", kind: "notice", text: text, atMs: 1_800_002_700_000, unread: true, notify: false,
                                   code: ChoiceReply.serverDefaultCode, journal: journal, message: nil)
    }

    @Test func historicalServerDefaultsStillRenderCleanlyForBackwardCompatibility() throws {
        let (clicked, clickedBot, clickedSource, _) = herdrStore()
        let blocks = ChatCardParser.parseVisibleReply(clickedSource.content)
        #expect(clicked.performCardAction(target: .bot(botID: clickedBot.id), sourceID: clickedSource.id, index: blocks.count - 1,
                                          expected: try #require(blocks.last), choice: .option("Revert #382"), shownContent: clickedSource.content))
        let byHand = try #require(clickedBot.messages.first { $0.replyToID == clickedSource.id })

        let (store, bot, source, server) = herdrStore()
        #expect(store.applyServerChoiceDefault(line(5), entry: "one:5", to: bot, server: server, waiting: false))
        let automatic = try #require(bot.messages.first { $0.replyToID == source.id })
        #expect(automatic.content == byHand.content && automatic.content == "Revert #382")
        #expect(automatic.metadata[ChoiceReply.cardKey] == byHand.metadata[ChoiceReply.cardKey])
        #expect(automatic.metadata[ChoiceReply.quoteKey] == byHand.metadata[ChoiceReply.quoteKey])
        #expect(source.metadata[automatic.metadata[ChoiceReply.cardKey] ?? ""] == "Revert #382")
        #expect(ChoiceReply.automaticCaption(byHand) == nil)
        #expect(ChoiceReply.automaticCaption(automatic) == "Chosen automatically after 45 min")
        // The same history line again (another page, a relaunch) adds nothing; the app sends nothing itself.
        #expect(!store.applyServerChoiceDefault(line(5), entry: "one:5", to: bot, server: server, waiting: false))
        #expect(bot.messages.filter { $0.replyToID == source.id }.count == 1)
        #expect(!store.anyTurnRunning)
    }

    @Test func historicalDefaultWhoseCardIsNotHereYetWaitsWhileHistoryIsHeldBack() {
        let (store, bot, _, server) = herdrStore()
        bot.messages = []
        #expect(!store.applyServerChoiceDefault(line(6), entry: "one:6", to: bot, server: server, waiting: true))
        #expect(bot.messages.isEmpty)
        // Not held back: shown on its own, still marked.
        #expect(store.applyServerChoiceDefault(line(6), entry: "one:6", to: bot, server: server, waiting: false))
        #expect(bot.messages.map(\.content) == ["Revert #382"] && ChoiceReply.automaticCaption(bot.messages[0]) != nil)
        #expect(ChoiceReply.serverDefault("Chosen automatically after 1 h 30 min: Hold")! == (90, "Hold"))
        #expect(ChoiceReply.serverDefault("Chosen automatically after 45 min: don't merge #50")! == (45, "don't merge #50"))
        #expect(ChoiceReply.serverDefault("Something else") == nil)
    }

    @Test func serverAnswersChoiceDefaultsAlwaysReturnsFalseEvenOnLevel5Server() {
        let (store, bot, _, _) = herdrStore()
        let server = store.herdrServer(for: bot)
        var state = HerdrServerUpdate()
        state.take(.answered(bridge: HerdrBridgeInfo(version: "0.2.72", api: 5, apiMin: 1, target: nil, updates: nil), core: nil))
        let updates = SoftwareUpdateModel(servers: [server.id: state])
        #expect(!store.serverAnswersChoiceDefaults(.bot(botID: bot.id), updates: updates))
        #expect(!store.serverAnswersChoiceDefaults(.bot(botID: bot.id)))
    }

    @Test func releaseNoteRemindsPreflightAndNeverInstructsAutoDefaults() {
        for flag in [true, false] {
            let note = HerdrBackend.releaseNote(defaults: flag)
            #expect(note.contains("before merging into main, run `scripts/release-preflight.sh` on the PR branch"))
            #expect(note.contains("if it fails, do not merge: report the failing line and offer to fix it"))
            #expect(note.contains("`recommended: OPTION`"))
            #expect(note.contains("SwarmHub never clicks or sends a default for them"))
            #expect(note.contains("re-raise an unanswered blocking card with one line, \"Still waiting: …\", not a new card"))
            #expect(!note.contains("default: OPTION"))
            #expect(!note.contains("deadline: 45m"))
            #expect(!note.contains("SwarmHub sends that default"))
        }
        for asked in ["merge it", "merge all", "after that release new version", "release!", "ok, release", "release 0.8.151",
                      "merge the PR and release v0.8.151", "zmerguj to", "wydaj nową wersję", "Merge #412 into main"] {
            #expect(ManagementIntent.mergesOrReleases(asked), "\(asked)")
        }
        for other in ["what time is it", "fix the link bug", "add a test", "update the release notes", "what is the ship date?",
                      "kiedy wydanie?", "don't merge yet", "nie merguj", "we have merge conflicts", "what is in this release?",
                      "the release went fine", "ship it"] {
            #expect(!ManagementIntent.mergesOrReleases(other), "\(other)")
        }
        let backend = HerdrBackend(client: HerdrClient(baseURL: URL(string: "http://127.0.0.1:1")!, token: "t"), botName: "SwarmHub", botID: UUID(), template: nil)
        let reminder = backend.managementReminder(for: "merge it")
        #expect(reminder?.contains(HerdrBackend.releaseNote(defaults: false)) == true)
        #expect(reminder?.contains("deadline: 45m") == false)
        #expect(backend.managementReminder(for: "how are you") == nil)
    }
}
