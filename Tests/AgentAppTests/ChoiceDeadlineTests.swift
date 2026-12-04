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
        #expect(ChoiceFallback.duration("99999999999999999h") == nil && ChoiceFallback.duration("99999999999999999999") == nil
                && ChoiceFallback.duration("9999999m") == nil && ChoiceFallback.duration("10081m") == nil)
        // A default that names no option, a missing deadline or an unfinished fence is no default; the lines stay visible.
        let unknown = "```choices\nGo?\n- Yes\n- No\ndefault: Maybe\ndeadline: 5m\n```"
        #expect(ChatCardParser.parse(unknown) == [.choices(prompt: "Go? default: Maybe deadline: 5m", options: ["Yes", "No"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- Yes\n- No\ndefault: No\n```") == [.choices(prompt: "Go? default: No", options: ["Yes", "No"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- Yes\n- No\ndefault: No\ndeadline: 5m") == [.choices(prompt: "Go? default: No deadline: 5m", options: ["Yes", "No"])])
        #expect(ChoiceFallback.blocksWork(Self.card) && !ChoiceFallback.blocksWork("```choices\nGo?\n- Yes\n- No\n```"))
    }

    @Test func theCardShowsTheDefaultAndTheTimeLeftCountedFromTheReplysEnd() {
        #expect(Self.fallback.notice(posted: Self.posted, now: Self.posted) == "If you don't answer, Revert #382 in 45 min")
        #expect(Self.fallback.notice(posted: Self.posted, now: Self.posted.addingTimeInterval(44 * 60 + 1)) == "If you don't answer, Revert #382 in 1 min")
        #expect(ChoiceFallback(option: "Hold", minutes: 150).notice(posted: Self.posted, now: Self.posted) == "If you don't answer, Hold in 2 h 30 min")
        #expect(Self.fallback.notice(posted: Self.posted, now: Self.posted.addingTimeInterval(46 * 60)) == "If you don't answer, Revert #382 is sent for you now")
        #expect(Self.fallback.unappliedNotice == "Suggested default: Revert #382 (this workspace server does not send it by itself)")
        #expect(AppStore.blockingCardLine(Self.card) == "Push the image, or release without the Browser Box? Without an answer: Revert #382 after 45 min.")
        // A reply that took 20 minutes: the server counts from its end, and so does the card.
        let reply = ChatMessage(role: .assistant, content: Self.card, createdAt: Self.posted)
        reply.runSummary = RunSummary(model: nil, seconds: 20 * 60, tools: 0)
        #expect(ChoiceFallback.posted(reply) == Self.posted.addingTimeInterval(20 * 60))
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

    @Test func theServersDefaultShowsAsTheSameAnswerAClickMakes() throws {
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

    @Test func aDefaultWhoseCardIsNotHereYetWaitsWhileHistoryIsHeldBack() {
        let (store, bot, _, server) = herdrStore()
        bot.messages = []
        #expect(!store.applyServerChoiceDefault(line(6), entry: "one:6", to: bot, server: server, waiting: true))
        #expect(bot.messages.isEmpty)
        // Not held back: shown on its own, still marked.
        #expect(store.applyServerChoiceDefault(line(6), entry: "one:6", to: bot, server: server, waiting: false))
        #expect(bot.messages.map(\.content) == ["Revert #382"] && ChoiceReply.automaticCaption(bot.messages[0]) != nil)
        #expect(ChoiceReply.serverDefault("Chosen automatically after 1 h 30 min: Hold")! == (90, "Hold"))
        #expect(ChoiceReply.serverDefault("Something else") == nil)
    }

    @Test func onlyAServerThatSendsDefaultsGetsTheCountdown() {
        let (store, bot, _, _) = herdrStore()
        // The server's level is not known in a test: no countdown is promised.
        #expect(!store.serverAnswersChoiceDefaults(.bot(botID: bot.id)))
        #expect(ChoiceFallback.serverLevel == 4 && HerdrCompatibility.level >= ChoiceFallback.serverLevel)
    }

    @Test func onlyAnExactSafeDefaultGetsACountdown() {
        for option in ["Revert #382", "Hold", "Hold v0.8.153", "Don't merge", "Do not deploy #412", "Wstrzymaj", "Nie wydawaj", "Not now",
                       "Cofnij v0.8.150", "Don't merge .", "Nie wydawaj .", "Nic nie rób"] {
            #expect(!ChoiceFallback(option: option, minutes: 5).needsConsent, "\(option)")
        }
        for option in ["Don't stop the deploy", "Nie wstrzymuj", "Keep going", "Skip review", "Cancel the hold", "Stop waiting",
                       "Hold — merge", "Hold. Merge", "Hold\nmerge", "Hold (then merge)", "Hold or merge", "Skip tests/merge",
                       "Hold +merge", "Revert #382 and redeploy", "Yes", "Tak", "Go ahead", "", "Hold..",
                       "Cancel", "Skip it", "Revert", "Anuluj", "Nic nie ro\u{301}b", "Don't merge  #"] {
            #expect(ChoiceFallback(option: option, minutes: 5).needsConsent, "\(option)")
        }
    }

    /// The server's file, where this checkout has it (a prebuilt bundle does not).
    nonisolated static let serverSource = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
        .deletingLastPathComponent().appendingPathComponent("HerdrWorkspace/src/bots/card_defaults.rs")

    @Test(.enabled(if: FileManager.default.fileExists(atPath: serverSource.path),
                   "HerdrWorkspace/src/bots/card_defaults.rs is not in this checkout, so the lists cannot be compared"))
    func theSafeDefaultListsMatchTheServers() throws {
        let source = try String(contentsOf: Self.serverSource, encoding: .utf8)
        func list(_ name: String) throws -> [String] {
            let start = try #require(source.range(of: "const \(name): "), "\(name) is not in card_defaults.rs")
            let rest = source[start.upperBound...]
            let end = try #require(rest.range(of: ";\n"))
            let value = rest[..<end.lowerBound]
            let body = value.contains("[") ? value[(value.range(of: "= [")?.upperBound ?? value.startIndex)...] : value
            return body.split(separator: "\"", omittingEmptySubsequences: false).enumerated().filter { $0.offset % 2 == 1 }.map { String($0.element) }
        }
        #expect(try list("SAFE") == ChoiceFallback.safe)
        #expect(try list("UNDO") == ChoiceFallback.undo)
        #expect(try list("NEGATIONS") == ChoiceFallback.negations)
        #expect(try list("ACTIONS") == ChoiceFallback.actions)
        #expect(try list("PL_NEGATION") == [ChoiceFallback.plNegation])
        #expect(try list("PL_ACTIONS") == ChoiceFallback.plActions)
    }

    @Test func aMessageAskingToMergeOrReleaseRemindsTheBotOfThePreflightAndDefaults() {
        let note = HerdrBackend.releaseNote(defaults: true)
        let older = HerdrBackend.releaseNote(defaults: false)
        #expect(!older.contains("SwarmHub sends") && older.contains("plan a check-in") && older.contains("release-preflight.sh"))
        #expect(note.contains("it is not their consent"))
        #expect(note.contains("before merging into main, run `scripts/release-preflight.sh` on the PR branch"))
        #expect(note.contains("if it fails, do not merge: report the failing line and offer to fix it"))
        #expect(note.contains("safe option that needs no consent (hold, revert, skip) as its default, with a deadline"))
        #expect(note.contains("`default: OPTION` and `deadline: 45m`") && note.contains("SwarmHub sends that default for the person"))
        #expect(note.contains("re-raise an unanswered blocking card with one line, \"Still waiting: …\", not a new card"))
        for asked in ["merge it", "merge all", "after that release new version", "release!", "ok, release", "release 0.8.151",
                      "merge the PR and release v0.8.151", "zmerguj to", "wydaj nową wersję", "Merge #412 into main"] {
            #expect(ManagementIntent.mergesOrReleases(asked), "\(asked)")
        }
        for other in ["what time is it", "fix the link bug", "add a test", "update the release notes", "what is the ship date?",
                      "kiedy wydanie?", "don't merge yet", "nie merguj", "we have merge conflicts", "what is in this release?",
                      "the release went fine", "ship it"] {
            #expect(!ManagementIntent.mergesOrReleases(other), "\(other)")
        }
        var backend = HerdrBackend(client: HerdrClient(baseURL: URL(string: "http://127.0.0.1:1")!, token: "t"), botName: "SwarmHub", botID: UUID(), template: nil)
        #expect(backend.managementReminder(for: "merge it")?.contains(older) == true)
        backend.serverSendsChoiceDefaults = true
        #expect(backend.managementReminder(for: "merge it")?.contains(note) == true)
        #expect(backend.managementReminder(for: "how are you") == nil)
    }
}
