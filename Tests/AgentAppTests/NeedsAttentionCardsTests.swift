import Foundation
import Testing
@testable import AgentApp

/// Needs Attention lists every card that waits for the person on every bot: choices, actionable non-email draft
/// messages to send (WhatsApp, Slack, …; email uses server-backed `propose-email` drafts), Page drafts and inferred
/// questions, as well as approvals read from each bot's server.
@Suite(.serialized) @MainActor struct NeedsAttentionCardsTests {
    private static let whatsApp = """
    I drafted the reply.

    ```draft
    channel: WhatsApp
    to: Anna

    Hi Anna, the van comes at 9 tomorrow.
    ```
    """

    private static func choice(_ question: String) -> String {
        "Before I continue:\n\n```choices\n\(question)\n- Keep it\n- Replace it\n```"
    }

    private func fixture() -> (ServerFixture, HerdrServer) {
        let fixture = ServerFixture { _ in (503, [:]) }
        let other = HerdrServer(id: UUID().uuidString, name: "Other", kind: .address, address: "http://other.invalid")
        fixture.store.defaults.set(HerdrServerList.json([fixture.server, other]), forKey: HerdrServer.listKey)
        return (fixture, other)
    }

    private func cards(_ store: AppStore) -> [String: [OpenCard]] {
        Dictionary(uniqueKeysWithValues: store.attentionCache.snapshot([:]).attention.map { ($0.chat.displayName, $0.cards) })
    }

    @Test func choicesOnEveryBotAreListedAndAnsweredOnesAreNot() throws {
        let (fixture, other) = fixture()
        let store = fixture.store
        let sleeper = Bot(name: "Sleeper", backend: .herdr), remote = Bot(name: "Remote", backend: .herdr)
        let old = Bot(name: "Old", backend: .herdr), answered = Bot(name: "Answered", backend: .herdr)
        store.bots = [sleeper, remote, old, answered]
        store.setHerdrServer(other.id, for: remote)
        store.applySleepingBots([sleeper.id.uuidString.lowercased()], on: fixture.server)
        #expect(store.isSleeping(sleeper) && store.herdrServer(for: remote) == other)

        sleeper.messages = [ChatMessage(role: .user, content: "Check the lease"), ChatMessage(role: .assistant, content: Self.choice("Which clause?"))]
        remote.messages = [ChatMessage(role: .assistant, content: Self.choice("Which tenant?"))]
        // Older than every recent window (`suffix(60)`, the newest reply): 2,000 later rows, none from the person.
        let question = ChatMessage(role: .assistant, content: Self.choice("Which landlord?"))
        old.messages = [ChatMessage(role: .user, content: "Find a flat")] + [question]
            + (0..<2_000).map { ChatMessage(role: .assistant, content: "Progress \($0).") }
        let picked = ChatMessage(role: .assistant, content: Self.choice("Which van?"))
        picked.metadata["picked.1"] = "Keep it"
        answered.messages = [picked]

        let listed = cards(store)
        #expect(listed["Sleeper"]?.map(\.title) == ["Which clause?"])
        #expect(listed["Remote"]?.map(\.title) == ["Which tenant?"])
        #expect(listed["Old"]?.map(\.messageID) == [question.id])
        #expect(listed["Answered"] == nil)
        #expect(store.attentionCache.snapshot([:]).count == 3)
        #expect(store.needsAttention(old) && !store.needsAttention(answered))

        // Answering through the card's reply removes it.
        old.messages.append(ChatMessage(role: .user, content: "Keep it", metadata: [ChoiceReply.cardKey: "picked.1"], replyToID: question.id))
        #expect(cards(store)["Old"] == nil)

        // The row opens the chat at the card's message.
        let card = try #require(listed["Remote"]?.first)
        store.open(card, in: .bot(remote))
        #expect(store.selectedBot === remote && store.scrollTarget == ChatMessageLocation(conversation: remote.id, message: card.messageID))
    }

    @Test func everyCardKindIsListed() throws {
        let (fixture, _) = fixture()
        let store = fixture.store
        let bot = Bot(name: "Kinds", backend: .herdr)
        store.bots = [bot]
        let marker = ChatMessage(role: .assistant, content: "Which one should I order?\n\n<!-- choices -->\n1. Oak\n2. Pine")
        let multiple = ChatMessage(role: .assistant, content: "```choices-multiple\nWhich rooms?\n- Kitchen\n- Hall\n- Attic\n```")
        let message = ChatMessage(role: .assistant, content: Self.whatsApp)
        let slack = ChatMessage(role: .assistant, content: "```draft\nchannel: Slack\nto: #launch\n\nHi team.\n```")
        let email = ChatMessage(role: .assistant, content: "```email\nto: maya@example.com\nsubject: Launch\n\nHi Maya.\n```")
        let page = ChatMessage(role: .assistant, content: "```page-draft\n{\"title\":\"Move-in guide\",\"markdown\":\"Keys are at the desk.\"}\n```")
        let inferred = ChatMessage(role: .assistant, content: "The quote is ready. Should I accept it?")
        bot.messages = [marker, multiple, message, slack, email, page, inferred]
        let listed = try #require(cards(store)["Kinds"])
        #expect(listed.map(\.kind) == [.inferredChoice, .pageDraft, .message, .message, .multipleChoice, .choice])
        #expect(listed.map(\.messageID) == [inferred, page, slack, message, multiple, marker].map(\.id))
        #expect(listed[3].title == "WhatsApp to Anna: Hi Anna, the van comes at 9 tomorrow.")
        #expect(listed[2].title == "Slack to #launch: Hi team.")
        #expect(!listed.contains { $0.messageID == email.id })
        #expect(listed[5].title == "Which one should I order?" && listed[1].title == "Move-in guide")

        // A sent message and an approved Page draft clear their cards. Once the person writes, every choice is stale;
        // the unsent actionable draft still waits while preview-only email fences stay excluded.
        message.metadata["draftSent.1"] = "1"
        page.metadata["pageReview.0"] = "approve"
        bot.messages.append(ChatMessage(role: .user, content: "Yes", replyToID: inferred.id))
        #expect(try #require(cards(store)["Kinds"]).map(\.messageID) == [slack.id])
    }

    /// Only recent choices: a choice counts until the person next writes in that chat; a draft waits until it is sent.
    @Test func choicesLeaveOnceThePersonWritesAgainButDraftsStay() {
        let (fixture, _) = fixture()
        let store = fixture.store
        let bot = Bot(name: "Prose", backend: .herdr)
        store.bots = [bot]
        let draft = ChatMessage(role: .assistant, content: Self.whatsApp)
        bot.messages = [ChatMessage(role: .assistant, content: "Should I book it?"),
                        ChatMessage(role: .assistant, content: Self.choice("Which date?")),
                        ChatMessage(role: .assistant, content: "```choices-multiple\nWhich rooms?\n- Kitchen\n- Hall\n```"),
                        draft]
        #expect(cards(store)["Prose"]?.map(\.kind) == [.message, .multipleChoice, .choice, .inferredChoice])
        bot.messages.append(ChatMessage(role: .user, content: "Later."))
        #expect(cards(store)["Prose"]?.map(\.messageID) == [draft.id])
        // A new choice after the person's message counts again.
        bot.messages.append(ChatMessage(role: .assistant, content: Self.choice("Which time?")))
        #expect(cards(store)["Prose"]?.map(\.kind) == [.choice, .message])
    }

    /// Rows the app sends for the person don't count as the person writing.
    @Test func automaticRowsDontMakeAChoiceStale() {
        let (fixture, _) = fixture()
        let store = fixture.store
        let bot = Bot(name: "Goal", backend: .herdr)
        store.bots = [bot]
        let question = ChatMessage(role: .assistant, content: Self.choice("Which supplier?"))
        bot.messages = [question,
                        ChatMessage(role: .user, content: "Goal step 2 · Order parts", metadata: [GoalKey.request: "Order parts", GoalKey.attempt: UUID().uuidString]),
                        ChatMessage(role: .user, content: "Hello", metadata: [HerdrIntro.Key.kind: HerdrIntro.first]),
                        ChatMessage(role: .user, content: "[Request from the bot Scout]", metadata: [HerdrBotRelay.Key.kind: HerdrBotRelay.request]),
                        ChatMessage(role: .assistant, content: "Step done.")]
        #expect(cards(store)["Goal"]?.map(\.messageID) == [question.id])
        bot.messages.append(ChatMessage(role: .user, content: "Use the cheaper one."))
        #expect(cards(store)["Goal"] == nil)
    }

    @Test func streamingAndUnfinishedRepliesWait() {
        let (fixture, _) = fixture()
        let store = fixture.store
        let bot = Bot(name: "Stream", backend: .herdr)
        store.bots = [bot]
        let reply = ChatMessage(role: .assistant, content: Self.whatsApp)
        reply.isStreaming = true
        bot.messages = [reply]
        #expect(cards(store)["Stream"] == nil)
        reply.isStreaming = false
        reply.turnState = .incomplete
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        reply.turnState = .finished
        #expect(store.attentionCache.openCards(in: .bot(bot)).map(\.kind) == [.message])
    }

    @Test func groupCardsNameTheMember() throws {
        let (fixture, _) = fixture()
        let store = fixture.store
        let writer = Bot(name: "Writer", backend: .herdr), gone = Bot(name: "Gone", backend: .herdr)
        store.bots = [writer, gone]
        let group = GroupChat(name: "House", memberIDs: [writer.id])
        store.groups = [group]
        let card = ChatMessage(role: .assistant, content: Self.whatsApp)
        card.authorID = writer.id
        let stale = ChatMessage(role: .assistant, content: Self.choice("Which room?"))
        stale.authorID = gone.id
        group.messages = [card, stale]
        let listed = try #require(cards(store)["House"])
        #expect(listed.map(\.kind) == [.message] && listed.first?.authorID == writer.id)
    }

    @Test func approvalsFromEachServerAreListed() throws {
        let (fixture, other) = fixture()
        let store = fixture.store
        let local = Bot(name: "Local", backend: .herdr), remote = Bot(name: "Remote", backend: .herdr)
        store.bots = [local, remote]
        store.setHerdrServer(other.id, for: remote)
        func approval(_ id: Int, _ agent: String) throws -> HerdrClient.Approval {
            let json = #"{"id":\#(id),"agent":"\#(agent)","provider":"codex","tool":"send_whatsapp","cwd":"/","arguments":"{}"}"#
            return try JSONDecoder().decode(HerdrClient.Approval.self, from: Data(json.utf8))
        }
        let inboxes = [
            fixture.server.id: WorkspaceApprovalInbox(server: fixture.server, requests: [local.herdrAgentName: [try approval(1, local.herdrAgentName)]], unavailable: false),
            other.id: WorkspaceApprovalInbox(server: other, requests: [remote.herdrAgentName: [try approval(2, remote.herdrAgentName)]], unavailable: false)
        ]
        let attention = store.attentionCache.snapshot(inboxes).attention
        #expect(Set(attention.flatMap(\.reviews).map(\.request.id)) == [1, 2])
        #expect(store.attentionCache.snapshot(inboxes).count == 2)
    }

    /// 30 bots × 2,000 rows: each row is parsed once; a new reply parses one row; nothing changed parses none.
    @Test func indexBoundsTheWork() throws {
        let (fixture, _) = fixture()
        let store = fixture.store
        let bots = (0..<30).map { index in
            let bot = Bot(name: "Bot \(index)", backend: .herdr)
            bot.messages = (0..<1_000).flatMap { row in
                [ChatMessage(role: .user, content: "Question \(row)"),
                 ChatMessage(role: .assistant, content: row == 10 ? Self.whatsApp : "Answer \(row) with `code` and **bold**.")]
            }
            return bot
        }
        store.bots = bots
        let cache = store.attentionCache
        let clock = ContinuousClock()
        var first: WorkspaceAttentionSnapshot?
        let elapsed = clock.measure { first = cache.snapshot([:]) }
        #expect(first?.count == 30)
        #expect(cache.parsedRows == 30 * 1_000)
        #expect(elapsed < .seconds(10))

        // An unrelated store notification keeps the cached snapshot without rebuilding or parsing.
        store.objectWillChange.send()
        let unchanged = clock.measure { _ = cache.snapshot([:]) }
        #expect(cache.parsedRows == 30 * 1_000 && cache.builds == 1)
        #expect(unchanged < .milliseconds(500))

        // A store-level attention change elsewhere rebuilds the snapshot without parsing any row again.
        store.herdrStoppingBots.insert(UUID())
        let rebuild = clock.measure { _ = cache.snapshot([:]) }
        #expect(cache.parsedRows == 30 * 1_000 && cache.builds == 2)
        #expect(rebuild < .milliseconds(500))
        for _ in 0..<100 { _ = store.needsAttention(bots[0]) }
        #expect(cache.parsedRows == 30 * 1_000)

        // One new reply parses one row; a streamed token on it parses it once more.
        let reply = ChatMessage(role: .assistant, content: Self.whatsApp)
        bots[3].messages.append(reply)
        #expect(cache.snapshot([:]).count == 31 && cache.parsedRows == 30 * 1_000 + 1)
        reply.content += "\nThanks."
        store.objectWillChange.send()
        _ = cache.snapshot([:])
        #expect(cache.parsedRows == 30 * 1_000 + 2)
    }
}
